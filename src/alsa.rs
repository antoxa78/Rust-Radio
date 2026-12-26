//! Enumerate direct ALSA playback devices from `/proc/asound`.
//!
//! Only hardware PCM devices (`hw:CARD=...,DEV=...`) are listed, since
//! bit-perfect output must bypass ALSA's `default`/`plughw` conversion
//! plugins and sound servers.

use std::collections::{HashMap, HashSet};
use std::fs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlsaPlaybackDevice {
    /// Direct hardware device string, e.g. `hw:CARD=PCH,DEV=0`.
    pub device: String,
    /// Human-readable PCM/card description.
    pub description: String,
}

impl AlsaPlaybackDevice {
    /// Friendly label for the preferences UI, without the raw `hw:` device id.
    pub fn label(&self) -> String {
        self.description.clone()
    }
}

/// Normalize kernel-provided names: drop the `(*)` in-use marker and squeeze
/// repeated whitespace.
fn clean_name(name: &str) -> String {
    let name = name.trim();
    let name = name.strip_suffix("(*)").unwrap_or(name).trim_end();
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Return all playback PCM devices detected in `/proc/asound`.
pub fn playback_devices() -> Vec<AlsaPlaybackDevice> {
    let cards = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    let pcm = fs::read_to_string("/proc/asound/pcm").unwrap_or_default();
    parse_devices(&cards, &pcm)
}

/// Parse `/proc/asound/cards` and `/proc/asound/pcm` text.
fn parse_devices(cards_text: &str, pcm_text: &str) -> Vec<AlsaPlaybackDevice> {
    let cards = parse_cards(cards_text);
    let mut devices = Vec::new();
    let mut seen = HashSet::new();

    for line in pcm_text.lines() {
        let Some((ids, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((card_part, dev_part)) = ids.trim().split_once('-') else {
            continue;
        };
        let (Ok(card), Ok(dev)) = (
            card_part.trim().parse::<u32>(),
            dev_part.trim().parse::<u32>(),
        ) else {
            continue;
        };

        let mut fields = rest.split(':');
        let pcm_id = clean_name(fields.next().unwrap_or(""));
        let pcm_name = clean_name(fields.next().unwrap_or(""));
        let has_playback = fields.any(|field| field.trim().starts_with("playback"));
        if !has_playback {
            continue;
        }
        let name = if pcm_name.is_empty() {
            pcm_id.clone()
        } else {
            pcm_name
        };
        if name.is_empty() {
            continue;
        }

        let (device, description) = match cards.get(&card) {
            Some((card_id, card_name)) if !card_name.is_empty() => (
                format!("hw:CARD={},DEV={}", card_id, dev),
                format!("{} ({})", name, card_name),
            ),
            Some((card_id, _)) => (format!("hw:CARD={},DEV={}", card_id, dev), name.to_string()),
            None if !pcm_id.is_empty() => (
                format!("hw:{},{}", card, dev),
                format!("{} (card {})", name, card),
            ),
            None => (format!("hw:{},{}", card, dev), name.to_string()),
        };

        if seen.insert(device.clone()) {
            devices.push(AlsaPlaybackDevice {
                device,
                description,
            });
        }
    }

    devices.sort_by(|a, b| a.device.cmp(&b.device));
    devices
}

/// Map card index -> (card id, card human name).
fn parse_cards(text: &str) -> HashMap<u32, (String, String)> {
    let mut cards = HashMap::new();
    for line in text.lines() {
        let line = line.trim_start();
        let Some((index_part, rest)) = line.split_once('[') else {
            continue;
        };
        let Ok(index) = index_part.trim().parse::<u32>() else {
            continue;
        };
        let Some((card_id, after)) = rest.split_once(']') else {
            continue;
        };
        let card_id = card_id.trim();
        if card_id.is_empty() {
            continue;
        }
        let after = after.trim_start_matches(':').trim();
        let card_name = after
            .split_once(" - ")
            .map(|(_, name)| clean_name(name))
            .unwrap_or_else(|| clean_name(after));
        cards.insert(index, (card_id.to_string(), card_name.to_string()));
    }
    cards
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARDS: &str = "\
 0 [HDMI           ]: HDA-Intel - HDA Intel HDMI
                      HDA Intel HDMI at 0xf7e1c000 irq 49
 1 [PCH            ]: HDA-Intel - HDA Intel PCH
                      HDA Intel PCH at 0xf7e18000 irq 50
";

    const PCM: &str = "\
00-03: HDMI 0 : HDMI 0 : playback 1
00-07: HDMI 1 : HDMI 1 : playback 1
00-08: HDMI 2 : HDMI 2 : playback 1
01-00: ALC3236 Analog : ALC3236 Analog : playback 1 : capture 1
01-01: Capture Only : Capture Only : capture 1
";

    #[test]
    fn parses_playback_devices_only() {
        let devices = parse_devices(CARDS, PCM);
        assert_eq!(
            devices,
            vec![
                AlsaPlaybackDevice {
                    device: "hw:CARD=HDMI,DEV=3".to_string(),
                    description: "HDMI 0 (HDA Intel HDMI)".to_string(),
                },
                AlsaPlaybackDevice {
                    device: "hw:CARD=HDMI,DEV=7".to_string(),
                    description: "HDMI 1 (HDA Intel HDMI)".to_string(),
                },
                AlsaPlaybackDevice {
                    device: "hw:CARD=HDMI,DEV=8".to_string(),
                    description: "HDMI 2 (HDA Intel HDMI)".to_string(),
                },
                AlsaPlaybackDevice {
                    device: "hw:CARD=PCH,DEV=0".to_string(),
                    description: "ALC3236 Analog (HDA Intel PCH)".to_string(),
                },
            ]
        );
    }

    #[test]
    fn strips_kernel_markers_and_uses_friendly_labels() {
        let cards = "\
 1 [sofhdadsp      ]: sof-hda-dsp - sof-hda-dsp
                      DellInc.-G55500-039Y47
";
        let pcm = "\
01-00: HDA Analog (*) :  : playback 1 : capture 1
01-03: HDMI1 (*) : HDMI 1 : playback 1
01-31: HDA Analog Deep Buffer (*) :  : playback 1
";
        let devices = parse_devices(cards, pcm);
        assert_eq!(
            devices,
            vec![
                AlsaPlaybackDevice {
                    device: "hw:CARD=sofhdadsp,DEV=0".to_string(),
                    description: "HDA Analog (sof-hda-dsp)".to_string(),
                },
                AlsaPlaybackDevice {
                    device: "hw:CARD=sofhdadsp,DEV=3".to_string(),
                    description: "HDMI 1 (sof-hda-dsp)".to_string(),
                },
                AlsaPlaybackDevice {
                    device: "hw:CARD=sofhdadsp,DEV=31".to_string(),
                    description: "HDA Analog Deep Buffer (sof-hda-dsp)".to_string(),
                },
            ]
        );
        assert_eq!(devices[0].label(), "HDA Analog (sof-hda-dsp)");
    }

    #[test]
    fn falls_back_when_card_list_missing() {
        let devices = parse_devices("", "01-00: ALC3236 Analog : ALC3236 Analog : playback 1\n");
        assert_eq!(
            devices,
            vec![AlsaPlaybackDevice {
                device: "hw:1,0".to_string(),
                description: "ALC3236 Analog (card 1)".to_string(),
            }]
        );
    }
}
