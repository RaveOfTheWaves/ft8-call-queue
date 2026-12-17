//! CLI configuration for ft8-tui.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use ft8_queue_engine::Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RadioKind {
    /// Expert Electronics TCI (WebSocket CAT + RX/TX audio stream) — default / primary
    Tci,
    /// Hamlib rigctld (TCP CAT/PTT) + local soundcard (cpal)
    Hamlib,
    /// Built-in FT8/FT4 RF simulator (synthesizes live CQs & answers your calls)
    Sim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DigitalModeArg {
    Ft8,
    Ft4,
}

impl From<DigitalModeArg> for Mode {
    fn from(m: DigitalModeArg) -> Self {
        match m {
            DigitalModeArg::Ft8 => Mode::Ft8,
            DigitalModeArg::Ft4 => Mode::Ft4,
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "ft8-tui",
    version,
    about = "Standalone TUI FT8/FT4 transceiver with FT8 call queue, TCI-first radio control, and Hamlib support"
)]
pub struct Config {
    /// Your station callsign (e.g. W1AW)
    #[arg(long, default_value = "N0CALL")]
    pub call: String,

    /// Your 4-character Maidenhead grid square (e.g. FN31)
    #[arg(long, default_value = "EM00")]
    pub grid: String,

    /// Radio connection backend (tci first, hamlib rigctld, or sim)
    #[arg(long, value_enum, default_value_t = RadioKind::Tci)]
    pub radio: RadioKind,

    /// TCI WebSocket URL (used when --radio tci)
    #[arg(long, default_value = "ws://127.0.0.1:50001")]
    pub tci_url: String,

    /// TCI transceiver index (0 = RX1/TX1, 1 = RX2)
    #[arg(long, default_value_t = 0)]
    pub tci_trx: u32,

    /// TCI audio sample rate to negotiate (12000, 24000, or 48000)
    #[arg(long, default_value_t = 48_000)]
    pub tci_sample_rate: u32,

    /// Hamlib rigctld host:port (used when --radio hamlib)
    #[arg(long, default_value = "127.0.0.1:4532")]
    pub rigctld: String,

    /// Audio input device name substring (used with --radio hamlib; empty = system default)
    #[arg(long)]
    pub audio_in: Option<String>,

    /// Audio output device name substring (used with --radio hamlib; empty = system default)
    #[arg(long)]
    pub audio_out: Option<String>,

    /// List available local soundcard input/output devices and exit
    #[arg(long)]
    pub list_audio: bool,

    /// Initial digital mode (ft8 or ft4)
    #[arg(long, value_enum, default_value_t = DigitalModeArg::Ft8)]
    pub mode: DigitalModeArg,

    /// Initial dial frequency in Hz (optional; e.g. 14074000)
    #[arg(long)]
    pub freq: Option<u64>,

    /// Initial band preset (e.g. 20m, 40m; overridden by --freq)
    #[arg(long)]
    pub band: Option<String>,

    /// Initial TX audio offset in Hz (200..2800)
    #[arg(long, default_value_t = 1500.0)]
    pub tx_freq: f32,

    /// Initial RX audio offset in Hz (200..2800)
    #[arg(long, default_value_t = 1500.0)]
    pub rx_freq: f32,

    /// TX audio output gain (0.05..1.0)
    #[arg(long, default_value_t = 0.5)]
    pub tx_gain: f32,

    /// Initial radio RF power / drive level in percent (0..=100; optional)
    #[arg(long, alias = "drive")]
    pub power: Option<u8>,

    /// Decoder depth (1 = fast, 2 = normal, 3 = deep)
    #[arg(long, default_value_t = 2)]
    pub depth: u8,

    /// Queue state JSON persistence path
    #[arg(long, default_value = "ft8-queue-state.json")]
    pub state_file: PathBuf,

    /// ADIF log file path (loaded for worked-before + appended on logged QSO)
    #[arg(long, default_value = "ft8-tui.adi")]
    pub adif: PathBuf,

    /// Optional comma-separated bands to watch for auto-reply (e.g. 20m,40m)
    #[arg(long)]
    pub bands: Option<String>,

    /// Optional comma-separated modes to watch for auto-reply (e.g. FT8,FT4)
    #[arg(long)]
    pub modes: Option<String>,

    /// Allow calling stations already worked today on the same band
    #[arg(long)]
    pub call_b4: bool,

    /// TX-turn watchdog limit before halting/rotating (0 = off)
    #[arg(long, default_value_t = 3)]
    pub tx_turns: u32,

    /// Silence watchdog seconds before rotating active queued station (0 = off)
    #[arg(long, default_value_t = 90)]
    pub silence_timeout: u64,

    /// Recent CQ TTL in seconds (0 = never expire)
    #[arg(long, default_value_t = 600)]
    pub cq_ttl: u64,

    /// Start with the FT8 call queue armed
    #[arg(long)]
    pub arm: bool,
}

impl Config {
    pub fn normalized_call(&self) -> String {
        self.call.trim().to_ascii_uppercase()
    }

    pub fn normalized_grid(&self) -> String {
        let g = self.grid.trim().to_ascii_uppercase();
        g.chars().take(4).collect()
    }

    pub fn initial_freq_hz(&self) -> u64 {
        if let Some(f) = self.freq {
            return f;
        }
        let mode: Mode = self.mode.into();
        if let Some(ref b) = self.band {
            if let Some(f) = crate::band::band_dial_freq(b, mode) {
                return f;
            }
        }
        match mode {
            Mode::Ft8 => 14_074_000,
            Mode::Ft4 => 14_080_000,
        }
    }
}
