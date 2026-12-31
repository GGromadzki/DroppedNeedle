//! DN 4.0 entity layer: acceptance classification over locations.
//!
//! The desired release group is the intent; a local file (or provider
//! link) is only a location that may or may not satisfy it. Playback
//! stays local-first and separate: this module only decides whether a
//! location counts as fulfilling the intent at a policy level, which is
//! what the rebuild/replace work queues consume.

/// How good a location must be to count as fulfilling the intent, per
/// acceptance level (1 = strictest, 4 = placeholder counts).
#[must_use]
pub const fn threshold(level: u32) -> u16 {
    match level {
        1 => 80,
        2 => 60,
        3 => 40,
        4 => 10,
        _ => 60,
    }
}

/// Quality rank of one audio file, 0..=100. Mirrors the sidecar core
/// (`dn4/app.py:format_rank`) so both implementations agree.
#[must_use]
pub fn format_rank(
    format: &str,
    bitrate: Option<i64>,
    sample_rate: Option<i64>,
    bit_depth: Option<i64>,
) -> u16 {
    let bitrate = bitrate.unwrap_or(0) as u64;
    match format.to_ascii_lowercase().as_str() {
        "flac" => {
            if bit_depth.unwrap_or(0) >= 24 || sample_rate.unwrap_or(0) > 48_000 {
                95
            } else {
                85
            }
        }
        "alac" | "ape" | "wav" | "wv" => 82,
        "mp3" => {
            if bitrate >= 320_000 {
                65
            } else if bitrate >= 256_000 {
                55
            } else if bitrate > 0 {
                40
            } else {
                35
            }
        }
        "m4a" | "aac" => {
            if bitrate >= 256_000 {
                60
            } else {
                40
            }
        }
        "ogg" | "opus" => {
            if bitrate >= 192_000 {
                62
            } else {
                42
            }
        }
        _ => 30,
    }
}

/// Fulfilment of one desired track by its best location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fulfillment {
    /// No location at all.
    Missing,
    /// Something playable exists, but it is below every bar (weak match).
    Placeholder,
    /// A real recording, still below this level's bar: replace when possible.
    Fallback,
    /// Meets this level's bar.
    Fulfilled,
}

/// Classify the best location score at a policy level.
#[must_use]
pub const fn classify(best_score: Option<u16>, level: u32) -> Fulfillment {
    let Some(score) = best_score else {
        return Fulfillment::Missing;
    };
    if score >= threshold(level) {
        Fulfillment::Fulfilled
    } else if score >= 40 {
        Fulfillment::Fallback
    } else {
        Fulfillment::Placeholder
    }
}

#[cfg(test)]
mod tests {
    use super::{Fulfillment, classify, format_rank, threshold};

    #[test]
    fn thresholds_are_the_four_levels() {
        assert_eq!(threshold(1), 80);
        assert_eq!(threshold(2), 60);
        assert_eq!(threshold(3), 40);
        assert_eq!(threshold(4), 10);
        assert_eq!(threshold(99), 60);
    }

    #[test]
    fn classify_states() {
        assert_eq!(classify(None, 2), Fulfillment::Missing);
        assert_eq!(classify(Some(85), 1), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(55), 2), Fulfillment::Fallback);
        assert_eq!(classify(Some(55), 3), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(10), 4), Fulfillment::Fulfilled);
        assert_eq!(classify(Some(10), 2), Fulfillment::Placeholder);
    }

    #[test]
    fn format_ranks() {
        assert_eq!(format_rank("flac", None, Some(44_100), Some(16)), 85);
        assert_eq!(format_rank("FLAC", None, Some(96_000), Some(24)), 95);
        assert_eq!(format_rank("mp3", Some(320_000), None, None), 65);
        assert_eq!(format_rank("mp3", Some(128_000), None, None), 40);
        assert_eq!(format_rank("unknown", None, None, None), 30);
    }
}
