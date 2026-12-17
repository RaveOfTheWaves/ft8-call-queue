//! ADIF (.adi/.adif) reader (for worked-before dedupe) and writer (QSO logging).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::band::{canon_band, canon_mode};

/// A completed QSO ready to append to an ADIF log file.
#[derive(Debug, Clone)]
pub struct AdifRecord {
    pub call: String,
    pub grid: String,
    pub mode: String,
    pub band: String,
    pub freq_mhz: String,
    pub rst_sent: String,
    pub rst_rcvd: String,
    pub qso_date: String, // YYYYMMDD
    pub time_on: String,  // HHMMSS
    pub time_off: String, // HHMMSS
    pub station_callsign: String,
    pub my_gridsquare: String,
    pub comment: String,
}

fn adif_field(tag: &str, val: &str) -> String {
    if val.is_empty() {
        String::new()
    } else {
        format!("<{}:{}>{} ", tag, val.len(), val)
    }
}

impl AdifRecord {
    pub fn format_line(&self) -> String {
        let mut s = String::new();
        s.push_str(&adif_field("CALL", &self.call));
        s.push_str(&adif_field("GRIDSQUARE", &self.grid));
        s.push_str(&adif_field("MODE", &self.mode));
        s.push_str(&adif_field("BAND", &self.band.to_ascii_lowercase()));
        s.push_str(&adif_field("FREQ", &self.freq_mhz));
        s.push_str(&adif_field("RST_SENT", &self.rst_sent));
        s.push_str(&adif_field("RST_RCVD", &self.rst_rcvd));
        s.push_str(&adif_field("QSO_DATE", &self.qso_date));
        s.push_str(&adif_field("TIME_ON", &self.time_on));
        s.push_str(&adif_field("TIME_OFF", &self.time_off));
        s.push_str(&adif_field("STATION_CALLSIGN", &self.station_callsign));
        s.push_str(&adif_field("MY_GRIDSQUARE", &self.my_gridsquare));
        s.push_str(&adif_field("COMMENT", &self.comment));
        s.push_str("<EOR>\n");
        s
    }
}

/// Append a QSO record to an ADIF file (creating with header if needed).
pub fn append_adif_record(path: &Path, rec: &AdifRecord) -> std::io::Result<()> {
    let needs_header = !path.exists() || fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if needs_header {
        f.write_all(b"ft8-tui ADIF Log\n<ADIF_VER:5>3.1.4 <PROGRAMID:7>ft8-tui <EOH>\n")?;
    }
    f.write_all(rec.format_line().as_bytes())?;
    f.flush()
}

/// Parse ADIF text into a list of uppercase-tag -> value maps (splits on `<EOR>`).
pub fn parse_adif_records(content: &str) -> Vec<HashMap<String, String>> {
    // Skip header up to <EOH> if present
    let body = if let Some(idx) = content.to_ascii_uppercase().find("<EOH>") {
        &content[idx + 5..]
    } else {
        content
    };

    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut records = Vec::new();
    let mut current: HashMap<String, String> = HashMap::new();

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(rel_close) = bytes[i + 1..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag_str = &body[i + 1..i + 1 + rel_close];
        i += rel_close + 2;

        let tag_upper = tag_str.trim().to_ascii_uppercase();
        if tag_upper == "EOR" {
            if !current.is_empty() {
                records.push(std::mem::take(&mut current));
            }
            continue;
        }
        let mut parts = tag_upper.split(':');
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(len_str) = parts.next() else {
            continue;
        };
        let Ok(len) = len_str.trim().parse::<usize>() else {
            continue;
        };
        let end = (i + len).min(body.len());
        let val = body[i..end].trim().to_string();
        current.insert(name.trim().to_string(), val);
        i = end;
    }
    if !current.is_empty() {
        records.push(current);
    }
    records
}

/// Load `(call, band, mode, YYYY-MM-DD)` tuples from an ADIF file for worked-before tracking.
pub fn load_adif_worked(path: &Path) -> std::io::Result<Vec<(String, String, String, String)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for rec in parse_adif_records(&content) {
        let Some(call) = rec.get("CALL").map(|s| s.trim().to_ascii_uppercase()) else {
            continue;
        };
        if call.is_empty() {
            continue;
        }
        let band = rec
            .get("BAND")
            .map(|b| canon_band(b))
            .unwrap_or_else(|| "ANY".to_string());
        let mode = rec
            .get("SUBMODE")
            .or_else(|| rec.get("MODE"))
            .map(|m| canon_mode(m))
            .unwrap_or_else(|| "FT8".to_string());
        let day = rec
            .get("QSO_DATE")
            .and_then(|d| {
                let d = d.trim();
                if d.len() == 8 {
                    Some(format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        out.push((call, band, mode, day));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_and_read_adif_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.adi");
        let rec = AdifRecord {
            call: "K1ABC".into(),
            grid: "FN42".into(),
            mode: "FT8".into(),
            band: "20M".into(),
            freq_mhz: "14.075500".into(),
            rst_sent: "-08".into(),
            rst_rcvd: "-12".into(),
            qso_date: "20261216".into(),
            time_on: "180000".into(),
            time_off: "180100".into(),
            station_callsign: "W1AW".into(),
            my_gridsquare: "FN31".into(),
            comment: "ft8-tui".into(),
        };
        append_adif_record(&path, &rec).unwrap();
        let loaded = load_adif_worked(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0],
            (
                "K1ABC".to_string(),
                "20M".to_string(),
                "FT8".to_string(),
                "2026-12-16".to_string()
            )
        );
    }
}
