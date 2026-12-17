//! FT8/FT4 message parser and automatic QSO sequencer (Tx1..Tx6).

use chrono::{DateTime, Utc};
use ft8_queue_engine::Mode;

use crate::adif::AdifRecord;
use crate::band::{freq_to_band, mode_name};

/// Payload of a directed FT8/FT4 message (`TOCALL FROMCALL <payload>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectedPayload {
    Grid(String),
    Report(i32),
    RReport(i32),
    Rr73,
    Rrr,
    SeventyThree,
    Other(String),
}

/// Parsed FT8/FT4 message structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedMessage {
    Cq {
        directive: Option<String>,
        call: String,
        grid: Option<String>,
    },
    Directed {
        to: String,
        from: String,
        payload: DirectedPayload,
    },
    FreeText(String),
}

fn is_grid(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() == 4
        && (b'A'..=b'R').contains(&b[0])
        && (b'A'..=b'R').contains(&b[1])
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && tok != "RR73"
}

fn is_callsign_like(tok: &str) -> bool {
    let clean = tok.trim_matches(|c| c == '<' || c == '>');
    if clean.len() < 3 || clean.len() > 14 {
        return false;
    }
    let has_alpha = clean.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = clean.chars().any(|c| c.is_ascii_digit());
    let valid_chars = clean
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '/');
    has_alpha && has_digit && valid_chars
}

fn strip_brackets(tok: &str) -> String {
    tok.trim_matches(|c| c == '<' || c == '>')
        .to_ascii_uppercase()
}

fn parse_signed_report(tok: &str) -> Option<i32> {
    if (tok.starts_with('+') || tok.starts_with('-')) && tok.len() >= 2 && tok.len() <= 3 {
        tok.parse::<i32>().ok()
    } else {
        None
    }
}

/// Parse an FT8/FT4 decoded message string.
pub fn parse_ft8_message(raw: &str) -> ParsedMessage {
    let msg = raw.trim();
    let toks: Vec<String> = msg
        .split_whitespace()
        .map(|s| s.to_ascii_uppercase())
        .collect();
    if toks.is_empty() {
        return ParsedMessage::FreeText(String::new());
    }

    // CQ / QRZ
    if toks[0] == "CQ" || toks[0] == "QRZ" {
        if toks.len() == 2 && is_callsign_like(&toks[1]) {
            return ParsedMessage::Cq {
                directive: None,
                call: strip_brackets(&toks[1]),
                grid: None,
            };
        }
        if toks.len() == 3 {
            if is_callsign_like(&toks[1]) {
                let grid = if is_grid(&toks[2]) {
                    Some(toks[2].clone())
                } else {
                    None
                };
                return ParsedMessage::Cq {
                    directive: None,
                    call: strip_brackets(&toks[1]),
                    grid,
                };
            } else if is_callsign_like(&toks[2]) {
                // CQ DX K1ABC
                return ParsedMessage::Cq {
                    directive: Some(toks[1].clone()),
                    call: strip_brackets(&toks[2]),
                    grid: None,
                };
            }
        }
        if toks.len() >= 4 && is_callsign_like(&toks[2]) {
            let grid = if is_grid(&toks[3]) {
                Some(toks[3].clone())
            } else {
                None
            };
            return ParsedMessage::Cq {
                directive: Some(toks[1].clone()),
                call: strip_brackets(&toks[2]),
                grid,
            };
        }
    }

    // Directed message: TOCALL FROMCALL [PAYLOAD]
    if toks.len() >= 2 && is_callsign_like(&toks[0]) && is_callsign_like(&toks[1]) {
        let to = strip_brackets(&toks[0]);
        let from = strip_brackets(&toks[1]);
        let payload = if toks.len() == 2 {
            DirectedPayload::Other(String::new())
        } else {
            let p = toks[2].as_str();
            if p == "RR73" {
                DirectedPayload::Rr73
            } else if p == "RRR" {
                DirectedPayload::Rrr
            } else if p == "73" {
                DirectedPayload::SeventyThree
            } else if let Some(rest) = p.strip_prefix('R') {
                if let Some(rpt) = parse_signed_report(rest) {
                    DirectedPayload::RReport(rpt)
                } else if is_grid(p) {
                    DirectedPayload::Grid(p.to_string())
                } else {
                    DirectedPayload::Other(toks[2..].join(" "))
                }
            } else if let Some(rpt) = parse_signed_report(p) {
                DirectedPayload::Report(rpt)
            } else if is_grid(p) {
                DirectedPayload::Grid(p.to_string())
            } else {
                DirectedPayload::Other(toks[2..].join(" "))
            }
        };
        return ParsedMessage::Directed { to, from, payload };
    }

    ParsedMessage::FreeText(msg.to_string())
}

/// Standard WSJT-X 6-message TX slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxSlot {
    Tx1 = 0,
    Tx2 = 1,
    Tx3 = 2,
    Tx4 = 3,
    Tx5 = 4,
    Tx6 = 5,
}

impl TxSlot {
    pub const ALL: [TxSlot; 6] = [
        TxSlot::Tx1,
        TxSlot::Tx2,
        TxSlot::Tx3,
        TxSlot::Tx4,
        TxSlot::Tx5,
        TxSlot::Tx6,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            TxSlot::Tx1 => "Tx1",
            TxSlot::Tx2 => "Tx2",
            TxSlot::Tx3 => "Tx3",
            TxSlot::Tx4 => "Tx4",
            TxSlot::Tx5 => "Tx5",
            TxSlot::Tx6 => "Tx6",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QsoStage {
    Idle,
    CallingCq,
    Calling,
    ReportSent,
    RReportSent,
    Rr73Sent,
    Completed,
}

impl QsoStage {
    pub fn label(self) -> &'static str {
        match self {
            QsoStage::Idle => "IDLE",
            QsoStage::CallingCq => "CQ",
            QsoStage::Calling => "CALLING",
            QsoStage::ReportSent => "RPT SENT",
            QsoStage::RReportSent => "R-RPT SENT",
            QsoStage::Rr73Sent => "RR73 SENT",
            QsoStage::Completed => "LOGGED",
        }
    }
}

pub fn format_snr(snr: i32) -> String {
    let clamped = snr.clamp(-30, 30);
    if clamped >= 0 {
        format!("+{clamped:02}")
    } else {
        format!("-{:02}", -clamped)
    }
}

/// Active QSO state and automatic FT8/FT4 TX sequencer.
#[derive(Debug, Clone)]
pub struct QsoSequencer {
    pub my_call: String,
    pub my_grid: String,
    pub cq_directive: Option<String>,
    pub dx_call: String,
    pub dx_grid: String,
    pub rst_sent: i32,
    pub rst_rcvd: Option<i32>,
    pub stage: QsoStage,
    pub active_tx: TxSlot,
    pub tx_messages: [String; 6],
    pub tx_enabled: bool,
    pub tx_even: bool,
    pub tx_freq_hz: f32,
    pub rx_freq_hz: f32,
    pub hold_tx_freq: bool,
    pub auto_seq: bool,
    pub qso_started_utc: Option<DateTime<Utc>>,
    pub logged_current_dx: bool,
}

impl QsoSequencer {
    pub fn new(my_call: String, my_grid: String, rx_freq_hz: f32, tx_freq_hz: f32) -> Self {
        let mut s = Self {
            my_call,
            my_grid,
            cq_directive: None,
            dx_call: String::new(),
            dx_grid: String::new(),
            rst_sent: -10,
            rst_rcvd: None,
            stage: QsoStage::Idle,
            active_tx: TxSlot::Tx6,
            tx_messages: Default::default(),
            tx_enabled: false,
            tx_even: true,
            tx_freq_hz: tx_freq_hz.clamp(200.0, 2800.0),
            rx_freq_hz: rx_freq_hz.clamp(200.0, 2800.0),
            hold_tx_freq: false,
            auto_seq: true,
            qso_started_utc: None,
            logged_current_dx: false,
        };
        s.rebuild_messages();
        s
    }

    pub fn rebuild_messages(&mut self) {
        let dx = if self.dx_call.is_empty() {
            "DXCALL"
        } else {
            self.dx_call.as_str()
        };
        let my = self.my_call.as_str();
        let grid = self.my_grid.as_str();
        let rpt = format_snr(self.rst_sent);

        self.tx_messages[0] = format!("{dx} {my} {grid}");
        self.tx_messages[1] = format!("{dx} {my} {rpt}");
        self.tx_messages[2] = format!("{dx} {my} R{rpt}");
        self.tx_messages[3] = format!("{dx} {my} RR73");
        self.tx_messages[4] = format!("{dx} {my} 73");
        self.tx_messages[5] = match &self.cq_directive {
            Some(dir) if !dir.is_empty() => format!("CQ {dir} {my} {grid}"),
            _ => format!("CQ {my} {grid}"),
        };
    }

    pub fn current_tx_message(&self) -> &str {
        &self.tx_messages[self.active_tx.index()]
    }

    /// Initiate a reply to a heard CQ (from user click/Enter or FT8 queue auto-reply).
    pub fn start_reply_to_cq(
        &mut self,
        dx_call: &str,
        dx_grid: Option<&str>,
        snr_db: i32,
        rx_freq_hz: f32,
        dx_was_even: bool,
    ) {
        self.dx_call = dx_call.to_ascii_uppercase();
        self.dx_grid = dx_grid.unwrap_or("").to_ascii_uppercase();
        self.rst_sent = snr_db;
        self.rst_rcvd = None;
        self.rx_freq_hz = rx_freq_hz.clamp(200.0, 2800.0);
        if !self.hold_tx_freq {
            self.tx_freq_hz = self.rx_freq_hz;
        }
        self.tx_even = !dx_was_even;
        self.active_tx = TxSlot::Tx1;
        self.stage = QsoStage::Calling;
        self.tx_enabled = true;
        self.qso_started_utc = Some(Utc::now());
        self.logged_current_dx = false;
        self.rebuild_messages();
    }

    /// Start calling CQ on the current TX parity.
    pub fn start_cq(&mut self, directive: Option<String>) {
        self.cq_directive = directive.map(|d| d.to_ascii_uppercase());
        self.dx_call.clear();
        self.dx_grid.clear();
        self.rst_rcvd = None;
        self.active_tx = TxSlot::Tx6;
        self.stage = QsoStage::CallingCq;
        self.tx_enabled = true;
        self.qso_started_utc = None;
        self.logged_current_dx = false;
        self.rebuild_messages();
    }

    pub fn halt_tx(&mut self) {
        self.tx_enabled = false;
    }

    pub fn clear_dx(&mut self) {
        self.dx_call.clear();
        self.dx_grid.clear();
        self.rst_rcvd = None;
        self.stage = QsoStage::Idle;
        self.qso_started_utc = None;
        self.logged_current_dx = false;
        self.rebuild_messages();
    }

    /// Process a decoded message directed to `my_call`.
    /// Returns `Some(AdifRecord)` when the QSO completes and should be logged.
    pub fn on_directed_to_me(
        &mut self,
        from: &str,
        payload: &DirectedPayload,
        snr_db: i32,
        rx_freq_hz: f32,
        dx_was_even: bool,
        dial_freq_hz: u64,
        mode: Mode,
    ) -> Option<AdifRecord> {
        if !self.auto_seq {
            return None;
        }
        let from_up = from.to_ascii_uppercase();
        if from_up == self.my_call {
            return None;
        }

        // If we aren't locked on another DX, or this is a new caller answering our CQ / callback
        let is_current_dx = self.dx_call.eq_ignore_ascii_case(&from_up);
        if !is_current_dx && !self.dx_call.is_empty() && self.stage != QsoStage::CallingCq && self.stage != QsoStage::Idle && self.stage != QsoStage::Completed {
            // Busy with someone else
            return None;
        }

        if !is_current_dx {
            self.dx_call = from_up.clone();
            self.dx_grid.clear();
            self.rst_rcvd = None;
            self.qso_started_utc = Some(Utc::now());
            self.logged_current_dx = false;
        }

        self.rst_sent = snr_db;
        self.rx_freq_hz = rx_freq_hz.clamp(200.0, 2800.0);
        if !self.hold_tx_freq {
            self.tx_freq_hz = self.rx_freq_hz;
        }
        self.tx_even = !dx_was_even;

        let mut completed = None;
        match payload {
            DirectedPayload::Grid(g) => {
                self.dx_grid = g.clone();
                self.active_tx = TxSlot::Tx2;
                self.stage = QsoStage::ReportSent;
                self.tx_enabled = true;
            }
            DirectedPayload::Report(r) => {
                self.rst_rcvd = Some(*r);
                self.active_tx = TxSlot::Tx3;
                self.stage = QsoStage::RReportSent;
                self.tx_enabled = true;
            }
            DirectedPayload::RReport(r) => {
                self.rst_rcvd = Some(*r);
                self.active_tx = TxSlot::Tx4;
                self.stage = QsoStage::Rr73Sent;
                self.tx_enabled = true;
                completed = self.build_adif_once(dial_freq_hz, mode);
            }
            DirectedPayload::Rr73 | DirectedPayload::Rrr => {
                self.active_tx = TxSlot::Tx5;
                self.stage = QsoStage::Completed;
                self.tx_enabled = true; // transmit final 73 once, then stop
                completed = self.build_adif_once(dial_freq_hz, mode);
            }
            DirectedPayload::SeventyThree => {
                self.stage = QsoStage::Completed;
                self.tx_enabled = false;
                completed = self.build_adif_once(dial_freq_hz, mode);
            }
            DirectedPayload::Other(_) => {}
        }

        self.rebuild_messages();
        completed
    }

    /// Called right after a TX slot finishes transmitting.
    pub fn on_tx_slot_completed(&mut self) {
        if self.active_tx == TxSlot::Tx5 && self.stage == QsoStage::Completed {
            // Sent final 73 -> stop TX
            self.tx_enabled = false;
        } else if self.active_tx == TxSlot::Tx4 && self.stage == QsoStage::Rr73Sent {
            // Sent RR73 -> stop TX after sending RR73 (if they don't ask again)
            self.tx_enabled = false;
            self.stage = QsoStage::Completed;
        }
    }

    fn build_adif_once(&mut self, dial_freq_hz: u64, mode: Mode) -> Option<AdifRecord> {
        if self.logged_current_dx || self.dx_call.is_empty() {
            return None;
        }
        self.logged_current_dx = true;
        let now = Utc::now();
        let start = self.qso_started_utc.unwrap_or(now);
        let total_hz = dial_freq_hz + self.tx_freq_hz.round() as u64;
        Some(AdifRecord {
            call: self.dx_call.clone(),
            grid: self.dx_grid.clone(),
            mode: mode_name(mode).to_string(),
            band: freq_to_band(dial_freq_hz).to_string(),
            freq_mhz: format!("{:.6}", total_hz as f64 / 1_000_000.0),
            rst_sent: format_snr(self.rst_sent),
            rst_rcvd: self
                .rst_rcvd
                .map(format_snr)
                .unwrap_or_else(|| "-10".to_string()),
            qso_date: start.format("%Y%m%d").to_string(),
            time_on: start.format("%H%M%S").to_string(),
            time_off: now.format("%H%M%S").to_string(),
            station_callsign: self.my_call.clone(),
            my_gridsquare: self.my_grid.clone(),
            comment: "ft8-tui".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_various_ft8_messages() {
        assert_eq!(
            parse_ft8_message("CQ K1ABC FN42"),
            ParsedMessage::Cq {
                directive: None,
                call: "K1ABC".into(),
                grid: Some("FN42".into()),
            }
        );
        assert_eq!(
            parse_ft8_message("CQ DX JA1XYZ PM95"),
            ParsedMessage::Cq {
                directive: Some("DX".into()),
                call: "JA1XYZ".into(),
                grid: Some("PM95".into()),
            }
        );
        assert_eq!(
            parse_ft8_message("W1AW K1ABC -12"),
            ParsedMessage::Directed {
                to: "W1AW".into(),
                from: "K1ABC".into(),
                payload: DirectedPayload::Report(-12),
            }
        );
        assert_eq!(
            parse_ft8_message("W1AW K1ABC R+03"),
            ParsedMessage::Directed {
                to: "W1AW".into(),
                from: "K1ABC".into(),
                payload: DirectedPayload::RReport(3),
            }
        );
        assert_eq!(
            parse_ft8_message("W1AW K1ABC RR73"),
            ParsedMessage::Directed {
                to: "W1AW".into(),
                from: "K1ABC".into(),
                payload: DirectedPayload::Rr73,
            }
        );
    }

    #[test]
    fn full_auto_qso_sequence_logs_adif() {
        let mut seq = QsoSequencer::new("W1AW".into(), "FN31".into(), 1500.0, 1500.0);
        seq.start_reply_to_cq("K1ABC", Some("FN42"), -8, 1200.0, true);
        assert!(!seq.tx_even);
        assert_eq!(seq.current_tx_message(), "K1ABC W1AW FN31");

        // DX sends report
        let r1 = seq.on_directed_to_me(
            "K1ABC",
            &DirectedPayload::Report(-11),
            -7,
            1200.0,
            true,
            14_074_000,
            Mode::Ft8,
        );
        assert!(r1.is_none());
        assert_eq!(seq.current_tx_message(), "K1ABC W1AW R-07");

        // DX sends RR73 -> we send 73 and log QSO!
        let r2 = seq.on_directed_to_me(
            "K1ABC",
            &DirectedPayload::Rr73,
            -6,
            1200.0,
            true,
            14_074_000,
            Mode::Ft8,
        );
        let adif = r2.expect("QSO should be logged on RR73");
        assert_eq!(adif.call, "K1ABC");
        assert_eq!(adif.band, "20M");
        assert_eq!(adif.rst_rcvd, "-11");
        assert_eq!(seq.current_tx_message(), "K1ABC W1AW 73");
    }
}
