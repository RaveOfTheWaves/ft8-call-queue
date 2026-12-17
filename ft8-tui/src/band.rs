//! Amateur radio band and mode helpers for FT8/FT4.

use ft8_queue_engine::Mode;

/// Canonical band definitions with default FT8 and FT4 dial frequencies (Hz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandInfo {
    pub name: &'static str,
    pub min_hz: u64,
    pub max_hz: u64,
    pub ft8_hz: u64,
    pub ft4_hz: u64,
}

pub const BANDS: &[BandInfo] = &[
    BandInfo {
        name: "160M",
        min_hz: 1_800_000,
        max_hz: 2_000_000,
        ft8_hz: 1_840_000,
        ft4_hz: 1_840_000,
    },
    BandInfo {
        name: "80M",
        min_hz: 3_500_000,
        max_hz: 4_000_000,
        ft8_hz: 3_573_000,
        ft4_hz: 3_575_000,
    },
    BandInfo {
        name: "60M",
        min_hz: 5_250_000,
        max_hz: 5_450_000,
        ft8_hz: 5_357_000,
        ft4_hz: 5_357_000,
    },
    BandInfo {
        name: "40M",
        min_hz: 7_000_000,
        max_hz: 7_300_000,
        ft8_hz: 7_074_000,
        ft4_hz: 7_047_500,
    },
    BandInfo {
        name: "30M",
        min_hz: 10_100_000,
        max_hz: 10_150_000,
        ft8_hz: 10_136_000,
        ft4_hz: 10_140_000,
    },
    BandInfo {
        name: "20M",
        min_hz: 14_000_000,
        max_hz: 14_350_000,
        ft8_hz: 14_074_000,
        ft4_hz: 14_080_000,
    },
    BandInfo {
        name: "17M",
        min_hz: 18_068_000,
        max_hz: 18_168_000,
        ft8_hz: 18_100_000,
        ft4_hz: 18_104_000,
    },
    BandInfo {
        name: "15M",
        min_hz: 21_000_000,
        max_hz: 21_450_000,
        ft8_hz: 21_074_000,
        ft4_hz: 21_140_000,
    },
    BandInfo {
        name: "12M",
        min_hz: 24_890_000,
        max_hz: 24_990_000,
        ft8_hz: 24_915_000,
        ft4_hz: 24_919_000,
    },
    BandInfo {
        name: "10M",
        min_hz: 28_000_000,
        max_hz: 29_700_000,
        ft8_hz: 28_074_000,
        ft4_hz: 28_180_000,
    },
    BandInfo {
        name: "6M",
        min_hz: 50_000_000,
        max_hz: 54_000_000,
        ft8_hz: 50_313_000,
        ft4_hz: 50_318_000,
    },
    BandInfo {
        name: "2M",
        min_hz: 144_000_000,
        max_hz: 148_000_000,
        ft8_hz: 144_174_000,
        ft4_hz: 144_170_000,
    },
];

/// Map a dial frequency in Hz to a canonical band string (e.g. `"20M"`), or `"ANY"` if out-of-band.
pub fn freq_to_band(freq_hz: u64) -> &'static str {
    for b in BANDS {
        if freq_hz >= b.min_hz && freq_hz <= b.max_hz {
            return b.name;
        }
    }
    "ANY"
}

/// Canonicalize a user-provided band string (`"20m"` -> `"20M"`, `""` / `"*"` / `"any"` -> `"ANY"`).
pub fn canon_band(raw: &str) -> String {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s == "*" || s == "ANY" {
        return "ANY".to_string();
    }
    for b in BANDS {
        if b.name == s || b.name.trim_end_matches('M') == s {
            return b.name.to_string();
        }
    }
    "ANY".to_string()
}

/// Lookup default dial frequency for a band name and digital mode.
pub fn band_dial_freq(band: &str, mode: Mode) -> Option<u64> {
    let c = canon_band(band);
    BANDS.iter().find(|b| b.name == c).map(|b| match mode {
        Mode::Ft8 => b.ft8_hz,
        Mode::Ft4 => b.ft4_hz,
    })
}

/// Canonicalize a mode string (`"~"` / `"ft8"` -> `"FT8"`, `"+"` / `"ft4"` -> `"FT4"`, `""` / `"*"` -> `"ANY"`).
pub fn canon_mode(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s == "*" || s.eq_ignore_ascii_case("ANY") {
        return "ANY".to_string();
    }
    match s {
        "~" => "FT8".to_string(),
        "+" => "FT4".to_string(),
        _ => s.to_ascii_uppercase(),
    }
}

pub fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Ft8 => "FT8",
        Mode::Ft4 => "FT4",
    }
}

pub fn parse_digital_mode(s: &str) -> Option<Mode> {
    match s.trim().to_ascii_uppercase().as_str() {
        "FT8" | "~" => Some(Mode::Ft8),
        "FT4" | "+" => Some(Mode::Ft4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freq_mapping_works() {
        assert_eq!(freq_to_band(14_074_000), "20M");
        assert_eq!(freq_to_band(7_074_000), "40M");
        assert_eq!(freq_to_band(50_313_000), "6M");
        assert_eq!(freq_to_band(100_000), "ANY");
    }

    #[test]
    fn canon_band_and_mode() {
        assert_eq!(canon_band("20m"), "20M");
        assert_eq!(canon_band("40"), "40M");
        assert_eq!(canon_band("*"), "ANY");
        assert_eq!(canon_band("999m"), "ANY");
        assert_eq!(canon_mode("~"), "FT8");
        assert_eq!(canon_mode("ft4"), "FT4");
        assert_eq!(canon_mode(""), "ANY");
    }

    #[test]
    fn dial_freq_lookup() {
        assert_eq!(band_dial_freq("20m", Mode::Ft8), Some(14_074_000));
        assert_eq!(band_dial_freq("20m", Mode::Ft4), Some(14_080_000));
        assert_eq!(band_dial_freq("invalid", Mode::Ft8), None);
    }
}
