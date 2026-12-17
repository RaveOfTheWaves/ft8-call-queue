//! Radio backend abstraction: TCI (primary), Hamlib rigctld + soundcard, and RF simulator.

pub mod audio;
pub mod hamlib;
pub mod sim;
pub mod tci;

use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender};

use crate::config::{Config, RadioKind};

/// Snapshot of live transceiver state reported to the UI and state machine.
#[derive(Debug, Clone)]
pub struct RadioState {
    pub backend_name: String,
    pub connected: bool,
    pub device_info: String,
    pub dial_freq_hz: u64,
    pub rf_mode: String,
    pub ptt: bool,
    pub s_meter_dbm: Option<f32>,
    /// Radio TX drive / RF power setting in percent (0..=100).
    pub tx_drive_pct: Option<u8>,
    pub tx_power_w: Option<f32>,
    pub tx_swr: Option<f32>,
    pub audio_sample_rate: u32,
    pub last_error: Option<String>,
}

impl Default for RadioState {
    fn default() -> Self {
        Self {
            backend_name: "NONE".to_string(),
            connected: false,
            device_info: String::new(),
            dial_freq_hz: 14_074_000,
            rf_mode: "DIGU".to_string(),
            ptt: false,
            s_meter_dbm: None,
            tx_drive_pct: None,
            tx_power_w: None,
            tx_swr: None,
            audio_sample_rate: 48_000,
            last_error: None,
        }
    }
}

/// Commands sent from the application controller to the active radio backend.
#[derive(Debug, Clone)]
pub enum RadioCommand {
    SetFreq(u64),
    SetMode(String),
    SetPtt(bool),
    /// Key PTT and transmit mono f32 audio (at `sample_rate` Hz), then unkey.
    TransmitAudio {
        samples: Vec<f32>,
        sample_rate: u32,
    },
    /// Immediately abort any in-progress transmission and drop PTT.
    AbortTx,
    SetDrive(u8),
    Shutdown,
}

/// Events emitted by the radio backend to the application controller / DSP.
#[derive(Debug, Clone)]
pub enum RadioEvent {
    StateChanged(RadioState),
    RxAudio {
        samples: Vec<f32>,
        sample_rate: u32,
    },
    TxStarted,
    TxFinished,
    Log(String),
}

/// Active radio worker handle.
pub struct RadioHandle {
    pub cmd_tx: Sender<RadioCommand>,
    pub evt_rx: Receiver<RadioEvent>,
    worker: Option<JoinHandle<()>>,
}

impl RadioHandle {
    pub fn new(
        cmd_tx: Sender<RadioCommand>,
        evt_rx: Receiver<RadioEvent>,
        worker: JoinHandle<()>,
    ) -> Self {
        Self {
            cmd_tx,
            evt_rx,
            worker: Some(worker),
        }
    }

    pub fn send(&self, cmd: RadioCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(RadioCommand::AbortTx);
        let _ = self.cmd_tx.send(RadioCommand::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Spawn the configured radio backend.
pub fn spawn_radio(cfg: &Config) -> RadioHandle {
    match cfg.radio {
        RadioKind::Tci => tci::spawn(
            cfg.tci_url.clone(),
            cfg.tci_trx,
            cfg.tci_sample_rate,
            cfg.initial_freq_hz(),
        ),
        RadioKind::Hamlib => hamlib::spawn(
            cfg.rigctld.clone(),
            cfg.audio_in.clone(),
            cfg.audio_out.clone(),
            cfg.initial_freq_hz(),
        ),
        RadioKind::Sim => sim::spawn(
            cfg.normalized_call(),
            cfg.mode.into(),
            cfg.initial_freq_hz(),
        ),
    }
}

/// Simple linear resampler for mono `f32` audio.
pub fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let s0 = input.get(idx).copied().unwrap_or(0.0);
        let s1 = input.get(idx + 1).copied().unwrap_or(s0);
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_preserves_length_ratio() {
        let src: Vec<f32> = (0..1200).map(|i| (i as f32 * 0.01).sin()).collect();
        let up = resample_linear(&src, 12_000, 48_000);
        assert_eq!(up.len(), 4800);
        let down = resample_linear(&up, 48_000, 12_000);
        assert_eq!(down.len(), 1200);
    }
}
