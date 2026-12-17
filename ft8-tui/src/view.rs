//! Shared UI view-model types decoupling `app.rs` (state/controller) from `ui.rs` (ratatui renderer).

use ft8_queue_engine::Mode;

use crate::dsp::SlotClock;
use crate::qso::{QsoStage, TxSlot};
use crate::queue::{QueueEntry, QueueKey, RecentCq};
use crate::radio::RadioState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    BandActivity,
    Queue,
    RecentCqs,
    TxMessages,
}

impl Pane {
    pub fn next(self) -> Self {
        match self {
            Pane::BandActivity => Pane::Queue,
            Pane::Queue => Pane::RecentCqs,
            Pane::RecentCqs => Pane::TxMessages,
            Pane::TxMessages => Pane::BandActivity,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Pane::BandActivity => Pane::TxMessages,
            Pane::Queue => Pane::BandActivity,
            Pane::RecentCqs => Pane::Queue,
            Pane::TxMessages => Pane::RecentCqs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeKind {
    Normal,
    Cq,
    QueuedMatch,
    DirectedToMe,
    MyTx,
    WorkedBefore,
}

#[derive(Debug, Clone)]
pub struct DecodeRow {
    pub utc_hhmmss: String,
    pub snr_db: i32,
    pub dt_s: f32,
    pub freq_hz: f32,
    pub message: String,
    pub kind: DecodeKind,
    pub is_even: bool,
    pub call: Option<String>,
    pub grid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalState {
    None,
    /// `:` command bar at bottom.
    Command { input: String },
    /// Quick modal to add a callsign + optional note to the FT8 queue.
    AddCall {
        call: String,
        note: String,
        band: String,
        mode: String,
        field_idx: usize, // 0=call, 1=note, 2=band, 3=mode
    },
    /// Full keybinding & command help overlay.
    Help,
}

/// Complete immutable snapshot passed to `ui::render(frame, &UiSnapshot)`.
#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub my_call: String,
    pub my_grid: String,
    pub digital_mode: Mode,
    pub radio: RadioState,
    pub clock: SlotClock,
    pub rx_rms_db: f32,
    pub waterfall: Vec<Vec<u8>>,
    pub spectrum: Vec<u8>,

    // QSO / TX state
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
    pub tx_gain: f32,

    // Queue state
    pub armed: bool,
    pub active_queue_call: Option<String>,
    pub active_tx_turns: u32,
    pub tx_turn_limit: u32,
    pub silence_timeout_s: u64,
    pub queue_entries: Vec<(QueueKey, QueueEntry)>,
    pub levers: Vec<(String, i32)>,
    pub recent_cqs: Vec<RecentCq>,

    // Lists & logs
    pub decodes: Vec<DecodeRow>,
    pub event_log: Vec<String>,

    // UI navigation state
    pub focused: Pane,
    pub decode_sel: usize,
    pub queue_sel: usize,
    pub cq_sel: usize,
    pub tx_sel: usize,
    pub modal: ModalState,
    pub status_msg: Option<String>,
}
