//! Built-in real-time FT8/FT4 RF simulator backend (`--radio sim`).
//!
//! Synthesizes realistic FT8/FT4 audio waveforms using `ft8-queue-engine` so
//! the full RX decode -> Queue -> Auto-Reply -> TX -> QSO -> ADIF pipeline can
//! be exercised and demonstrated without physical radio hardware.

use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};
use ft8_queue_engine::{encode_message, Mode, Session, NATIVE_SAMPLE_RATE};

use crate::radio::{RadioCommand, RadioEvent, RadioHandle, RadioState};

const SIM_STATIONS: &[(&str, &str, f32, &str)] = &[
    ("K1ABC", "FN42", 1120.0, ""),
    ("JA1XYZ", "PM95", 1640.0, "DX"),
    ("W1AW", "FN31", 1980.0, "POTA"),
    ("DL2DEF", "JO31", 860.0, ""),
];

pub fn spawn(my_call: String, mode: Mode, initial_freq_hz: u64) -> RadioHandle {
    let (cmd_tx, cmd_rx) = unbounded::<RadioCommand>();
    let (evt_tx, evt_rx) = bounded::<RadioEvent>(256);

    let worker = thread::Builder::new()
        .name("radio-sim".to_string())
        .spawn(move || {
            run_sim_loop(my_call, mode, initial_freq_hz, cmd_rx, evt_tx);
        })
        .expect("spawn radio-sim thread");

    RadioHandle::new(cmd_tx, evt_rx, worker)
}

fn utc_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        % 86_400.0
}

/// Simple deterministic PRNG for gentle AWGN noise floor.
struct Lcg(u64);
impl Lcg {
    fn next_f32(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        let u = ((self.0 >> 33) as f32) / (u32::MAX as f32 / 2.0) - 1.0;
        u * 0.015
    }
}

fn run_sim_loop(
    my_call: String,
    mode: Mode,
    initial_freq_hz: u64,
    cmd_rx: Receiver<RadioCommand>,
    evt_tx: Sender<RadioEvent>,
) {
    let mut state = RadioState {
        backend_name: "SIM (RF Loopback)".to_string(),
        connected: true,
        device_info: "Virtual FT8 Transceiver".to_string(),
        dial_freq_hz: initial_freq_hz,
        rf_mode: "DIGU".to_string(),
        ptt: false,
        s_meter_dbm: Some(-95.0),
        tx_drive_pct: Some(25),
        tx_power_w: Some(25.0),
        tx_swr: Some(1.1),
        audio_sample_rate: NATIVE_SAMPLE_RATE,
        last_error: None,
    };
    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
    let _ = evt_tx.send(RadioEvent::Log(
        "SIM: virtual transceiver active — generating live FT8 CQs & QSO replies".into(),
    ));

    let period = mode.period_seconds() as f64;
    let slot_samples = (period * NATIVE_SAMPLE_RATE as f64).round() as usize;
    let chunk_samples = (NATIVE_SAMPLE_RATE as usize) / 20; // 50 ms chunks = 600 samples
    let mut prng = Lcg(0x1234_5678_9ABC_DEF0);

    let mut pending_reply: Option<(String, f32)> = None; // (message, freq_hz)
    let mut current_slot_id: i64 = -1;
    let mut slot_wave: Vec<f32> = vec![0.0; slot_samples];
    let mut tx_end: Option<Instant> = None;
    let mut sim_decoder = Session::with_mode(None, 1, mode);

    loop {
        // 1. Process commands
        loop {
            match cmd_rx.try_recv() {
                Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Ok(RadioCommand::SetFreq(hz)) => {
                    state.dial_freq_hz = hz;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetMode(m)) => {
                    state.rf_mode = m.to_ascii_uppercase();
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetPtt(on)) => {
                    state.ptt = on;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::TransmitAudio {
                    samples,
                    sample_rate,
                }) => {
                    state.ptt = true;
                    let drive = state.tx_drive_pct.unwrap_or(25) as f32;
                    state.tx_power_w = Some(drive);
                    state.tx_swr = Some(1.15);
                    let dur = samples.len() as f64 / sample_rate.max(1) as f64;
                    tx_end = Some(Instant::now() + Duration::from_secs_f64(dur));
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                    let _ = evt_tx.send(RadioEvent::TxStarted);

                    // Decode the user's TX to prepare a simulated DX reply on the next slot!
                    let decodes = sim_decoder.decode_window(&samples, sample_rate, 0);
                    for d in decodes {
                        let toks: Vec<&str> = d.message.split_whitespace().collect();
                        if toks.len() >= 3 && toks[1].eq_ignore_ascii_case(&my_call) {
                            let dx = toks[0];
                            let payload = toks[2];
                            let reply_msg = if payload == "RR73" || payload == "RRR" {
                                format!("{my_call} {dx} 73")
                            } else if payload.starts_with("R-") || payload.starts_with("R+") {
                                format!("{my_call} {dx} RR73")
                            } else if payload.starts_with('-') || payload.starts_with('+') {
                                format!("{my_call} {dx} R-07")
                            } else {
                                // Grid call -> answer with report
                                format!("{my_call} {dx} -09")
                            };
                            let freq = SIM_STATIONS
                                .iter()
                                .find(|(c, ..)| c.eq_ignore_ascii_case(dx))
                                .map(|s| s.2)
                                .unwrap_or(d.freq_hz);
                            pending_reply = Some((reply_msg, freq));
                        } else if toks.first().copied() == Some("CQ") {
                            // Someone answers our CQ!
                            pending_reply =
                                Some((format!("{my_call} K1ABC FN42"), 1120.0));
                        }
                    }
                }
                Ok(RadioCommand::AbortTx) => {
                    if state.ptt {
                        state.ptt = false;
                        tx_end = None;
                        let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                        let _ = evt_tx.send(RadioEvent::TxFinished);
                    }
                }
                Ok(RadioCommand::SetDrive(pct)) => {
                    let p = pct.min(100);
                    state.tx_drive_pct = Some(p);
                    state.tx_power_w = Some(p as f32);
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        if let Some(end) = tx_end {
            if Instant::now() >= end {
                tx_end = None;
                state.ptt = false;
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::TxFinished);
            }
        }

        // 2. Determine current UTC slot and synthesize slot waveform on slot boundary
        let now = utc_now_secs();
        let slot_id = (now / period).floor() as i64;
        let slot_offset_s = now - (slot_id as f64 * period);

        if slot_id != current_slot_id {
            current_slot_id = slot_id;
            slot_wave.fill(0.0);

            // Mix 2 simulated CQ stations per slot (alternating even/odd)
            let is_even = (slot_id % 2) == 0;
            for (idx, &(call, grid, freq, dir)) in SIM_STATIONS.iter().enumerate() {
                if (idx % 2 == 0) == is_even {
                    let msg = if dir.is_empty() {
                        format!("CQ {call} {grid}")
                    } else {
                        format!("CQ {dir} {call} {grid}")
                    };
                    if let Ok(w) = encode_message(&msg, freq, NATIVE_SAMPLE_RATE, mode) {
                        for (dst, &src) in slot_wave.iter_mut().zip(w.iter()) {
                            *dst += src * 0.25;
                        }
                    }
                }
            }

            // Mix any pending DX reply to the user
            if let Some((reply_msg, freq)) = pending_reply.take() {
                if let Ok(w) = encode_message(&reply_msg, freq, NATIVE_SAMPLE_RATE, mode) {
                    for (dst, &src) in slot_wave.iter_mut().zip(w.iter()) {
                        *dst += src * 0.35;
                    }
                }
            }
        }

        // 3. Emit 50ms chunk of RX audio (muted while transmitting)
        let start_idx = ((slot_offset_s * NATIVE_SAMPLE_RATE as f64).round() as usize)
            .min(slot_samples.saturating_sub(chunk_samples));
        let mut chunk = Vec::with_capacity(chunk_samples);
        for i in 0..chunk_samples {
            let s = if state.ptt {
                0.0
            } else {
                slot_wave.get(start_idx + i).copied().unwrap_or(0.0) + prng.next_f32()
            };
            chunk.push(s);
        }
        let _ = evt_tx.try_send(RadioEvent::RxAudio {
            samples: chunk,
            sample_rate: NATIVE_SAMPLE_RATE,
        });

        thread::sleep(Duration::from_millis(50));
    }
}
