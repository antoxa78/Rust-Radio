//! GStreamer playback (main thread only).
//!
//! One `playbin` per station. Events are reported to a single callback:
//! buffering progress, the moment audio actually starts, stream tags, real
//! spectrum magnitudes (via the `spectrum` element), and failure/end.

use gstreamer as gst;
use gstreamer::prelude::*;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Linear frequency bands requested from the `spectrum` element; they are
/// grouped into log-spaced bars by the UI.
pub const SPECTRUM_BANDS: u32 = 512;
/// Magnitudes below this (dB) are treated as silence.
pub const SPECTRUM_THRESHOLD_DB: i32 = -80;

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    Buffering(u32),
    /// Audio is actually playing (first transition to PLAYING).
    Started,
    Tags {
        title: Option<String>,
        bitrate_bps: Option<u32>,
        codec: Option<String>,
    },
    /// dB magnitude per linear band, `SPECTRUM_BANDS` entries.
    Spectrum(Vec<f32>),
    Failed(String),
    /// Bit-perfect output could not accept the stream's format; playback
    /// continues through the normal audio output (with conversion/resampling).
    BitPerfectFallback {
        device: String,
    },
    Ended,
}

#[derive(Clone)]
pub struct PlayOptions {
    pub sink: String,
    /// Bypass conversion, software volume and the analyzer, and output
    /// directly to `alsa_device` (a direct ALSA `hw:` device).
    pub bit_perfect: bool,
    pub alsa_device: String,
    pub disable_video: bool,
    /// Pre-buffer before starting (adaptive to the bitrate) instead of
    /// starting as soon as possible.
    pub prebuffer: bool,
    pub bitrate_kbps: Option<u32>,
    pub volume: f64,
    /// Attach the `spectrum` element used by the visualizer.
    pub spectrum: bool,
}

type EventCallback = Rc<dyn Fn(PlayerEvent)>;

#[derive(Default)]
struct Inner {
    pipeline: Option<gst::Element>,
    bus_guard: Option<gst::bus::BusWatchGuard>,
    safety_timeout: Option<glib::SourceId>,
    bit_perfect: bool,
    /// Original bit-perfect stream request, kept so an unsupported format
    /// can be retried through the normal audio output.
    fallback: Option<(String, PlayOptions)>,
}

/// True when a GStreamer error reports a caps/format negotiation failure,
/// e.g. when a direct ALSA device cannot accept the stream's sample rate.
fn is_negotiation_failure(message: &str, debug: &str) -> bool {
    let combined = format!("{} {}", message, debug).to_ascii_lowercase();
    combined.contains("not-negotiated")
        || combined.contains("not negotiated")
        || combined.contains("negotiation")
        || combined.contains("could not negotiate")
        || combined.contains("failed to negotiate")
}

/// Validate an ALSA device for bit-perfect playback. Only direct hardware
/// devices (`hw:...`) are accepted; `default`/`plughw`/sound-server routes can
/// resample or mix.
pub fn validate_alsa_device(device: &str) -> Result<&str, String> {
    let device = device.trim();
    if device.is_empty() {
        return Err("bit-perfect output needs an ALSA device (e.g. hw:0,0)".to_string());
    }
    if !device.starts_with("hw:") {
        return Err(format!(
            "bit-perfect output requires a direct ALSA hardware device (hw:...), not \"{}\"",
            device
        ));
    }
    Ok(device)
}

fn make_spectrum() -> Option<gst::Element> {
    gst::ElementFactory::make("spectrum")
        .property("bands", SPECTRUM_BANDS)
        .property("threshold", SPECTRUM_THRESHOLD_DB)
        .property("interval", 50_000_000u64)
        .property("post-messages", true)
        .build()
        .ok()
}

pub struct Player {
    inner: RefCell<Inner>,
    generation: Cell<u64>,
    started: Cell<bool>,
    on_event: RefCell<Option<EventCallback>>,
    /// Drop/replace audio buffers with silence in bit-perfect mode when a
    /// media bridge mutes the local output. Samples are untouched when false.
    muted: Arc<AtomicBool>,
}

/// Lower bitrate streams get more pre-buffering.
pub fn adaptive_buffer_ns(bitrate_kbps: Option<u32>) -> i64 {
    let seconds = match bitrate_kbps {
        Some(0..=96) => 20,
        Some(97..=192) => 15,
        Some(193..=320) => 10,
        Some(_) => 8,
        None => 10,
    };
    seconds * 1_000_000_000
}

/// Perceptual (cubic) volume, like `GstStreamVolume`'s cubic format.
pub fn linear_volume(slider: f64) -> f64 {
    sanitize_volume(slider).powi(3)
}

/// Clamp a volume to `[0, 1]`, rejecting NaN (which `f64::clamp` lets
/// through and which would poison the GStreamer pipeline).
pub fn sanitize_volume(volume: f64) -> f64 {
    if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

impl Player {
    pub fn new() -> Rc<Self> {
        Rc::new(Player {
            inner: RefCell::new(Inner::default()),
            generation: Cell::new(0),
            started: Cell::new(false),
            on_event: RefCell::new(None),
            muted: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Mute/unmute local bit-perfect output without touching the pipeline's
    /// format or timing. Used by MPRIS bridges that cast the stream elsewhere.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn connect_event<F: Fn(PlayerEvent) + 'static>(&self, f: F) {
        *self.on_event.borrow_mut() = Some(Rc::new(f));
    }

    fn emit(&self, event: PlayerEvent) {
        let callback = self.on_event.borrow().clone();
        if let Some(callback) = callback {
            callback(event);
        }
    }

    pub fn stop(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.started.set(false);
        let mut inner = self.inner.borrow_mut();
        inner.bus_guard = None;
        inner.bit_perfect = false;
        inner.fallback = None;
        if let Some(id) = inner.safety_timeout.take() {
            id.remove();
        }
        if let Some(pipeline) = inner.pipeline.take() {
            let _ = pipeline.set_state(gst::State::Null);
        }
    }

    pub fn set_volume(&self, slider: f64) {
        let inner = self.inner.borrow();
        if inner.bit_perfect {
            return;
        }
        if let Some(pipeline) = &inner.pipeline {
            pipeline.set_property("volume", linear_volume(slider));
        }
    }

    pub fn position(&self) -> Option<Duration> {
        let inner = self.inner.borrow();
        let position = inner
            .pipeline
            .as_ref()?
            .query_position::<gst::ClockTime>()?;
        Some(Duration::from_nanos(position.nseconds()))
    }

    /// (sample rate, bit depth) negotiated at the audio sink.
    pub fn audio_format(&self) -> (Option<i32>, Option<i32>) {
        let inner = self.inner.borrow();
        let Some(pipeline) = &inner.pipeline else {
            return (None, None);
        };
        let caps = pipeline
            .property::<Option<gst::Element>>("audio-sink")
            .and_then(|sink| sink.static_pad("sink"))
            .and_then(|pad| pad.current_caps());
        let Some(structure) = caps.as_ref().and_then(|c| c.structure(0)) else {
            return (None, None);
        };
        let rate = structure.get::<i32>("rate").ok();
        let depth = structure
            .get::<i32>("depth")
            .or_else(|_| structure.get::<i32>("width"))
            .ok()
            .or_else(|| {
                // audio/x-raw: derive from the format, e.g. S16LE / F32LE.
                let format = structure.get::<&str>("format").ok()?;
                format
                    .trim_start_matches(|c: char| c.is_ascii_alphabetic())
                    .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                    .parse()
                    .ok()
            });
        (rate, depth)
    }

    pub fn play(self: &Rc<Self>, url: &str, opts: &PlayOptions) -> Result<(), String> {
        self.stop();
        self.start_pipeline(url, opts, opts.bit_perfect)
    }

    fn start_pipeline(
        self: &Rc<Self>,
        url: &str,
        opts: &PlayOptions,
        use_bit_perfect: bool,
    ) -> Result<(), String> {
        let generation = self.generation.get();

        let audio_sink = if use_bit_perfect {
            let device = validate_alsa_device(&opts.alsa_device)?;
            gst::ElementFactory::make("alsasink")
                .property("device", device)
                .build()
                .map_err(|_| {
                    "the GStreamer ALSA output plugin (alsasink) is not installed".to_string()
                })?
        } else {
            gst::ElementFactory::make(&opts.sink)
                .build()
                .or_else(|_| gst::ElementFactory::make("autoaudiosink").build())
                .map_err(|_| "no audio output available".to_string())?
        };
        if opts.bit_perfect {
            // Mute local output (e.g. while a DLNA bridge casts the stream)
            // by replacing samples with digital silence right before the sink.
            // When unmuted, buffers pass through completely unmodified.
            if let Some(pad) = audio_sink.static_pad("sink") {
                let muted = self.muted.clone();
                pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if !muted.load(Ordering::Relaxed) {
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Some(buffer) = info.buffer_mut() {
                        let buffer = buffer.make_mut();
                        if let Ok(mut map) = buffer.map_writable() {
                            map.as_mut().fill(0);
                            return gst::PadProbeReturn::Ok;
                        }
                    }
                    gst::PadProbeReturn::Drop
                });
            }
        }
        let buffer_duration = if opts.prebuffer {
            adaptive_buffer_ns(opts.bitrate_kbps)
        } else {
            -1
        };
        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", url)
            .property("buffer-duration", buffer_duration)
            .property("audio-sink", &audio_sink)
            .build()
            .map_err(|_| "GStreamer playbin is not available".to_string())?;
        if use_bit_perfect {
            // `native-audio` keeps playbin from inserting audioconvert /
            // audioresample; omitting `soft-volume` keeps the software
            // volume element out of the chain. Only audio is selected.
            pipeline.set_property_from_str("flags", "audio+native-audio");
        } else if opts.bit_perfect {
            // Fallback for a bit-perfect device that cannot accept the
            // stream's native rate/format: allow conversion/resampling, but
            // still keep video and the analyzer out of the chain.
            pipeline.set_property_from_str("flags", "audio");
        } else if opts.disable_video {
            if let Ok(fake) = gst::ElementFactory::make("fakesink").build() {
                pipeline.set_property("video-sink", &fake);
            }
        }
        // Real analyzer data. The element is in gst-plugins-good; if it's
        // missing the analyzer simply stays flat. Skipped entirely when the
        // user has turned the analyzer off or bit-perfect output is active.
        if opts.spectrum && !opts.bit_perfect {
            if let Some(spectrum) = make_spectrum() {
                pipeline.set_property("audio-filter", &spectrum);
            }
        }
        if !opts.bit_perfect {
            pipeline.set_property("volume", linear_volume(opts.volume));
        }

        let bus = pipeline.bus().ok_or("pipeline has no bus")?;
        let weak: Weak<Player> = Rc::downgrade(self);
        let pipeline_weak = pipeline.downgrade();
        let prebuffer = opts.prebuffer;
        let guard = bus
            .add_watch_local(move |_, msg| {
                let (Some(player), Some(pipeline)) = (weak.upgrade(), pipeline_weak.upgrade())
                else {
                    return glib::ControlFlow::Break;
                };
                if player.generation.get() != generation {
                    return glib::ControlFlow::Break;
                }
                player.handle_message(msg, &pipeline, generation, prebuffer);
                glib::ControlFlow::Continue
            })
            .map_err(|err| err.to_string())?;

        let initial = if prebuffer {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        if let Err(err) = pipeline.set_state(initial) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(format!("couldn't start the stream ({})", err));
        }

        // Some streams never post buffering messages; don't wait forever.
        let safety_timeout = prebuffer.then(|| {
            let weak = Rc::downgrade(self);
            let pipeline_weak = pipeline.downgrade();
            glib::timeout_add_local_once(Duration::from_secs(12), move || {
                let (Some(player), Some(pipeline)) = (weak.upgrade(), pipeline_weak.upgrade())
                else {
                    return;
                };
                player.inner.borrow_mut().safety_timeout = None;
                if player.generation.get() == generation && !player.started.get() {
                    let _ = pipeline.set_state(gst::State::Playing);
                }
            })
        });

        let mut inner = self.inner.borrow_mut();
        inner.pipeline = Some(pipeline);
        inner.bus_guard = Some(guard);
        inner.safety_timeout = safety_timeout;
        inner.bit_perfect = opts.bit_perfect;
        inner.fallback = use_bit_perfect.then(|| (url.to_string(), opts.clone()));
        Ok(())
    }

    /// Retry a bit-perfect stream through the normal audio output when the
    /// hardware cannot accept its native format (e.g. 44.1 kHz on a 48 kHz-only
    /// laptop speaker device). Scheduled from an idle callback so the failing
    /// pipeline is not torn down from inside its own bus handler.
    fn retry_with_normal_output(self: &Rc<Self>, generation: u64) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(player) = weak.upgrade() else {
                return;
            };
            if player.generation.get() != generation {
                return;
            }
            let Some((url, opts)) = player.inner.borrow_mut().fallback.take() else {
                return;
            };
            let device = opts.alsa_device.clone();
            player.stop();
            player.emit(PlayerEvent::BitPerfectFallback { device });
            if let Err(err) = player.start_pipeline(&url, &opts, false) {
                player.emit(PlayerEvent::Failed(err));
            }
        });
    }

    fn handle_message(
        self: &Rc<Self>,
        msg: &gst::Message,
        pipeline: &gst::Element,
        generation: u64,
        prebuffer: bool,
    ) {
        use gst::MessageView;
        match msg.view() {
            MessageView::Buffering(b) => {
                let percent = b.percent().clamp(0, 100) as u32;
                if !prebuffer {
                    return;
                }
                self.emit(PlayerEvent::Buffering(percent));
                if percent == 100 {
                    let _ = pipeline.set_state(gst::State::Playing);
                }
            }
            MessageView::StateChanged(s) => {
                let from_pipeline = msg
                    .src()
                    .is_some_and(|src| src == pipeline.upcast_ref::<gst::Object>());
                if from_pipeline && s.current() == gst::State::Playing && !self.started.get() {
                    self.started.set(true);
                    if let Some(id) = self.inner.borrow_mut().safety_timeout.take() {
                        id.remove();
                    }
                    self.emit(PlayerEvent::Started);
                }
            }
            MessageView::Tag(t) => {
                let tags = t.tags();
                let title = tags
                    .index::<gst::tags::Title>(0)
                    .map(|v| v.get().to_string())
                    .or_else(|| {
                        tags.index::<gst::tags::Artist>(0)
                            .map(|v| v.get().to_string())
                    })
                    .filter(|s| !s.trim().is_empty());
                let bitrate_bps = tags
                    .index::<gst::tags::Bitrate>(0)
                    .or_else(|| tags.index::<gst::tags::NominalBitrate>(0))
                    .map(|v| v.get());
                let codec = tags
                    .index::<gst::tags::AudioCodec>(0)
                    .map(|v| v.get().to_string());
                if title.is_some() || bitrate_bps.is_some() || codec.is_some() {
                    self.emit(PlayerEvent::Tags {
                        title,
                        bitrate_bps,
                        codec,
                    });
                }
            }
            MessageView::Element(e) => {
                if let Some(s) = e.structure() {
                    if s.name() == "spectrum" {
                        if let Ok(list) = s.get::<gst::List>("magnitude") {
                            let mags: Vec<f32> =
                                list.iter().filter_map(|v| v.get::<f32>().ok()).collect();
                            self.emit(PlayerEvent::Spectrum(mags));
                        }
                    }
                }
            }
            MessageView::ClockLost(_) => {
                let _ = pipeline.set_state(gst::State::Paused);
                let _ = pipeline.set_state(gst::State::Playing);
            }
            MessageView::Error(err) => {
                let text = err.error().to_string();
                let debug = err.debug().unwrap_or_default();
                #[cfg(debug_assertions)]
                eprintln!("GStreamer error: {} ({:?})", text, err.debug());
                let can_fallback = self.inner.borrow().fallback.is_some();
                if can_fallback && is_negotiation_failure(&text, debug.as_str()) {
                    self.retry_with_normal_output(generation);
                } else {
                    self.finish(generation, PlayerEvent::Failed(text));
                }
            }
            MessageView::Eos(_) => self.finish(generation, PlayerEvent::Ended),
            _ => {}
        }
    }

    /// Tear down and report from an idle callback, so the handler may start
    /// a new stream without re-entering this bus watch.
    fn finish(self: &Rc<Self>, generation: u64, event: PlayerEvent) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(player) = weak.upgrade() {
                if player.generation.get() == generation {
                    player.stop();
                    player.emit(event);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_and_volume_curves() {
        assert_eq!(adaptive_buffer_ns(Some(64)), 20_000_000_000);
        assert_eq!(adaptive_buffer_ns(Some(320)), 10_000_000_000);
        assert_eq!(adaptive_buffer_ns(None), 10_000_000_000);
        assert_eq!(linear_volume(1.0), 1.0);
        assert!((linear_volume(0.5) - 0.125).abs() < 1e-9);
        assert_eq!(linear_volume(-1.0), 0.0);
        assert_eq!(linear_volume(f64::NAN), 0.0);
        assert_eq!(sanitize_volume(f64::NAN), 0.0);
        assert_eq!(sanitize_volume(f64::INFINITY), 1.0);
        assert_eq!(sanitize_volume(f64::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_volume(2.0), 1.0);
        assert_eq!(sanitize_volume(0.5), 0.5);
    }

    #[test]
    fn detects_format_negotiation_failure() {
        assert!(is_negotiation_failure(
            "Internal data stream error.",
            "streaming stopped, reason not-negotiated (-4)"
        ));
        assert!(is_negotiation_failure("Could not negotiate format", ""));
        assert!(!is_negotiation_failure(
            "Could not open audio device for playback.",
            "Device 'hw:0,0' is busy"
        ));
        assert!(!is_negotiation_failure("Resource not found.", ""));
    }

    #[test]
    fn bit_perfect_device_must_be_direct_hardware() {
        assert_eq!(validate_alsa_device("hw:0,0").unwrap(), "hw:0,0");
        assert_eq!(
            validate_alsa_device(" hw:CARD=PCH,DEV=0 ").unwrap(),
            "hw:CARD=PCH,DEV=0"
        );
        assert!(validate_alsa_device("").is_err());
        assert!(validate_alsa_device("default").is_err());
        assert!(validate_alsa_device("plughw:0,0").is_err());
        assert!(validate_alsa_device("pulse").is_err());
    }
}
