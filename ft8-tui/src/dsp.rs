//! Real-time DSP: UTC slot clock, RX audio accumulator, background FT8/FT4 decoder,
//! TX waveform encoder, and live FFT spectrum / waterfall history.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{bounded, Receiver, Sender};
use ft8_queue_engine::{encode_message, Decode, Mode, Session, NATIVE_SAMPLE_RATE};
use rustfft::{num_complex::Complex, Fft, FftPlanner};

use crate::radio::resample_linear;

pub const WATERFALL_BINS: usize = 72;
pub const WATERFALL_MIN_HZ: f32 = 200.0;
pub const WATERFALL_MAX_HZ: f32 = 3000.0;
pub const WATERFALL_ROWS: usize = 8;

/// UTC slot timing snapshot.
#[derive(Debug, Clone, Copy)]
pub struct SlotClock {
    pub utc_secs_of_day: f64,
    pub period_s: f64,
    pub slot_index: u64,
    pub elapsed_s: f64,
    pub is_even: bool,
    pub slot_utc_sec: u32,
}

impl SlotClock {
    pub fn now(mode: Mode) -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
            % 86_400.0;
        Self::from_utc_secs(secs, mode)
    }

    pub fn from_utc_secs(utc_secs_of_day: f64, mode: Mode) -> Self {
        let period_s = mode.period_seconds() as f64;
        let slot_index = (utc_secs_of_day / period_s).floor() as u64;
        let slot_start = slot_index as f64 * period_s;
        let elapsed_s = (utc_secs_of_day - slot_start).clamp(0.0, period_s);
        let is_even = (slot_index % 2) == 0;
        let slot_utc_sec = slot_start.round() as u32;
        Self {
            utc_secs_of_day,
            period_s,
            slot_index,
            elapsed_s,
            is_even,
            slot_utc_sec,
        }
    }

    pub fn progress_ratio(&self) -> f64 {
        (self.elapsed_s / self.period_s).clamp(0.0, 1.0)
    }
}

/// Request sent to the background decoder thread.
pub struct DecodeJob {
    pub samples_12k: Vec<f32>,
    pub utc_sec: u32,
    pub is_even: bool,
    pub mode: Mode,
    pub dial_freq_hz: u64,
}

/// Result returned from the background decoder thread.
#[derive(Debug, Clone)]
pub struct DecodeBatch {
    pub utc_sec: u32,
    pub is_even: bool,
    pub mode: Mode,
    pub dial_freq_hz: u64,
    pub decodes: Vec<Decode>,
}

/// Background FT8/FT4 decoder worker (keeps UI & audio threads completely non-blocking).
pub struct DecoderWorker {
    job_tx: Sender<DecodeJob>,
    pub result_rx: Receiver<DecodeBatch>,
    _handle: JoinHandle<()>,
}

impl DecoderWorker {
    pub fn spawn(my_call: String, depth: u8, initial_mode: Mode) -> Self {
        let (job_tx, job_rx) = bounded::<DecodeJob>(4);
        let (res_tx, res_rx) = bounded::<DecodeBatch>(16);

        let handle = thread::Builder::new()
            .name("ft8-decoder".to_string())
            .spawn(move || {
                let mut cur_mode = initial_mode;
                let mut session = Session::with_mode(
                    if my_call.is_empty() {
                        None
                    } else {
                        Some(my_call.as_str())
                    },
                    depth,
                    cur_mode,
                );

                while let Ok(job) = job_rx.recv() {
                    if job.mode != cur_mode {
                        cur_mode = job.mode;
                        session = Session::with_mode(
                            if my_call.is_empty() {
                                None
                            } else {
                                Some(my_call.as_str())
                            },
                            depth,
                            cur_mode,
                        );
                    }
                    let decodes =
                        session.decode_window(&job.samples_12k, NATIVE_SAMPLE_RATE, job.utc_sec);
                    let _ = res_tx.send(DecodeBatch {
                        utc_sec: job.utc_sec,
                        is_even: job.is_even,
                        mode: job.mode,
                        dial_freq_hz: job.dial_freq_hz,
                        decodes,
                    });
                }
            })
            .expect("spawn ft8-decoder thread");

        Self {
            job_tx,
            result_rx: res_rx,
            _handle: handle,
        }
    }

    pub fn submit(&self, job: DecodeJob) -> bool {
        self.job_tx.try_send(job).is_ok()
    }
}

/// Real-time RX audio accumulator + FFT spectrum/waterfall analyzer.
pub struct RxDsp {
    mode: Mode,
    current_slot_index: u64,
    slot_utc_sec: u32,
    slot_is_even: bool,
    slot_buf: Vec<f32>,
    fft_buf: Vec<f32>,
    fft: Arc<dyn Fft<f32>>,
    hann: Vec<f32>,
    pub rx_rms_db: f32,
    /// Latest spectrum row (0..=255 intensity per bin across WATERFALL_MIN_HZ..WATERFALL_MAX_HZ).
    pub spectrum: Vec<u8>,
    /// Scrolling waterfall history (newest at front).
    pub waterfall: VecDeque<Vec<u8>>,
}

impl RxDsp {
    const FFT_SIZE: usize = 1024;

    pub fn new(mode: Mode) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(Self::FFT_SIZE);
        let hann: Vec<f32> = (0..Self::FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (Self::FFT_SIZE - 1) as f32).cos()))
            .collect();
        let clock = SlotClock::now(mode);
        let mut wf = VecDeque::with_capacity(WATERFALL_ROWS);
        for _ in 0..WATERFALL_ROWS {
            wf.push_back(vec![0u8; WATERFALL_BINS]);
        }
        Self {
            mode,
            current_slot_index: clock.slot_index,
            slot_utc_sec: clock.slot_utc_sec,
            slot_is_even: clock.is_even,
            slot_buf: Vec::with_capacity((mode.period_seconds() * NATIVE_SAMPLE_RATE as f32) as usize + 4096),
            fft_buf: Vec::with_capacity(Self::FFT_SIZE * 2),
            fft,
            hann,
            rx_rms_db: -96.0,
            spectrum: vec![0u8; WATERFALL_BINS],
            waterfall: wf,
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            let clock = SlotClock::now(mode);
            self.current_slot_index = clock.slot_index;
            self.slot_utc_sec = clock.slot_utc_sec;
            self.slot_is_even = clock.is_even;
            self.slot_buf.clear();
        }
    }

    /// Push incoming RX audio chunk (at arbitrary sample rate), update RMS & waterfall.
    pub fn push_rx_audio(&mut self, samples: &[f32], sample_rate: u32) {
        if samples.is_empty() || sample_rate == 0 {
            return;
        }
        let s12k = resample_linear(samples, sample_rate, NATIVE_SAMPLE_RATE);

        // Compute RMS dB
        let sum_sq: f32 = s12k.iter().map(|&x| x * x).sum();
        let rms = (sum_sq / s12k.len().max(1) as f32).sqrt();
        self.rx_rms_db = if rms > 1e-6 {
            (20.0 * rms.log10()).clamp(-96.0, 0.0)
        } else {
            -96.0
        };

        // Append to slot buffer (cap at slot_len + 1s safety)
        let max_len = (self.mode.period_seconds() * NATIVE_SAMPLE_RATE as f32).round() as usize
            + NATIVE_SAMPLE_RATE as usize;
        if self.slot_buf.len() < max_len {
            let take = (max_len - self.slot_buf.len()).min(s12k.len());
            self.slot_buf.extend_from_slice(&s12k[..take]);
        }

        // Update FFT spectrum / waterfall whenever we have FFT_SIZE samples
        self.fft_buf.extend_from_slice(&s12k);
        while self.fft_buf.len() >= Self::FFT_SIZE {
            let block: Vec<f32> = self.fft_buf.drain(..Self::FFT_SIZE).collect();
            self.compute_spectrum(&block);
        }
    }

    fn compute_spectrum(&mut self, block: &[f32]) {
        let mut buf: Vec<Complex<f32>> = block
            .iter()
            .zip(self.hann.iter())
            .map(|(&s, &w)| Complex::new(s * w, 0.0))
            .collect();
        self.fft.process(&mut buf);

        let hz_per_bin = NATIVE_SAMPLE_RATE as f32 / Self::FFT_SIZE as f32;
        let span = WATERFALL_MAX_HZ - WATERFALL_MIN_HZ;
        let mut row = vec![0u8; WATERFALL_BINS];

        for (col, out) in row.iter_mut().enumerate() {
            let f0 = WATERFALL_MIN_HZ + (col as f32 / WATERFALL_BINS as f32) * span;
            let f1 = WATERFALL_MIN_HZ + ((col + 1) as f32 / WATERFALL_BINS as f32) * span;
            let b0 = ((f0 / hz_per_bin).floor() as usize).clamp(1, Self::FFT_SIZE / 2 - 1);
            let b1 = ((f1 / hz_per_bin).ceil() as usize).clamp(b0 + 1, Self::FFT_SIZE / 2);

            let mut peak = 0.0f32;
            for c in &buf[b0..b1] {
                let mag = c.norm() / (Self::FFT_SIZE as f32 * 0.25);
                if mag > peak {
                    peak = mag;
                }
            }
            let db = if peak > 1e-6 {
                20.0 * peak.log10()
            } else {
                -90.0
            };
            // Map -70 dB .. -10 dB -> 0..255
            let norm = ((db + 70.0) / 60.0).clamp(0.0, 1.0);
            *out = (norm * 255.0).round() as u8;
        }

        self.spectrum = row.clone();
        self.waterfall.push_front(row);
        while self.waterfall.len() > WATERFALL_ROWS {
            self.waterfall.pop_back();
        }
    }

    /// Check if we crossed a slot boundary; if so, return a `DecodeJob` for the finished slot.
    pub fn poll_slot_rollover(&mut self, clock: SlotClock, dial_freq_hz: u64) -> Option<DecodeJob> {
        if clock.slot_index == self.current_slot_index {
            return None;
        }
        let finished_utc = self.slot_utc_sec;
        let finished_even = self.slot_is_even;
        self.current_slot_index = clock.slot_index;
        self.slot_utc_sec = clock.slot_utc_sec;
        self.slot_is_even = clock.is_even;

        let target_len = (self.mode.period_seconds() * NATIVE_SAMPLE_RATE as f32).round() as usize;
        let mut samples = std::mem::take(&mut self.slot_buf);

        // Only decode if we captured at least 4 seconds of audio in this slot
        if samples.len() < (NATIVE_SAMPLE_RATE as usize * 4) {
            return None;
        }
        if samples.len() < target_len {
            // Left-pad if we started mid-slot? Right-pad preserves slot start timing.
            samples.resize(target_len, 0.0);
        } else {
            samples.truncate(target_len);
        }

        Some(DecodeJob {
            samples_12k: samples,
            utc_sec: finished_utc,
            is_even: finished_even,
            mode: self.mode,
            dial_freq_hz,
        })
    }
}

/// Encode an FT8/FT4 message into mono 12 kHz `f32` audio scaled by `tx_gain`.
pub fn encode_tx_audio(
    message: &str,
    freq_hz: f32,
    mode: Mode,
    tx_gain: f32,
) -> Result<Vec<f32>, String> {
    let mut wave = encode_message(message, freq_hz, NATIVE_SAMPLE_RATE, mode)
        .map_err(|e| e.to_string())?;
    let gain = tx_gain.clamp(0.05, 1.0);
    for s in &mut wave {
        *s = (*s * gain).clamp(-1.0, 1.0);
    }
    Ok(wave)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_clock_even_odd() {
        let c0 = SlotClock::from_utc_secs(30.5, Mode::Ft8);
        assert!(c0.is_even);
        assert_eq!(c0.slot_utc_sec, 30);
        assert!((c0.elapsed_s - 0.5).abs() < 1e-6);

        let c1 = SlotClock::from_utc_secs(45.2, Mode::Ft8);
        assert!(!c1.is_even);
        assert_eq!(c1.slot_utc_sec, 45);
    }

    #[test]
    fn encode_and_worker_decode_roundtrip() {
        let wave = encode_tx_audio("CQ K1ABC FN42", 1500.0, Mode::Ft8, 0.7).unwrap();
        let worker = DecoderWorker::spawn("W1AW".into(), 2, Mode::Ft8);
        let mut padded = wave;
        padded.resize(15 * NATIVE_SAMPLE_RATE as usize, 0.0);
        assert!(worker.submit(DecodeJob {
            samples_12k: padded,
            utc_sec: 0,
            is_even: true,
            mode: Mode::Ft8,
            dial_freq_hz: 14_074_000,
        }));
        let batch = worker
            .result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            batch.decodes.iter().any(|d| d.message == "CQ K1ABC FN42"),
            "expected CQ K1ABC FN42 in {:?}",
            batch.decodes
        );
    }
}
