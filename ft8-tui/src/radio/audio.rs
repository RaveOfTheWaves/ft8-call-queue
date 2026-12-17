//! Local soundcard audio I/O via `cpal` (used by the Hamlib `rigctld` backend).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream};
use crossbeam_channel::Sender;

use crate::radio::{resample_linear, RadioEvent};

/// Return human-readable list of available audio input and output devices.
pub fn list_audio_devices() -> String {
    let host = cpal::default_host();
    let mut out = String::new();
    out.push_str("=== Audio Input Devices ===\n");
    if let Ok(devs) = host.input_devices() {
        for (i, d) in devs.enumerate() {
            let name = d.name().unwrap_or_else(|_| "<unknown>".into());
            out.push_str(&format!("  [{i}] {name}\n"));
        }
    } else {
        out.push_str("  (none or unavailable)\n");
    }
    out.push_str("=== Audio Output Devices ===\n");
    if let Ok(devs) = host.output_devices() {
        for (i, d) in devs.enumerate() {
            let name = d.name().unwrap_or_else(|_| "<unknown>".into());
            out.push_str(&format!("  [{i}] {name}\n"));
        }
    } else {
        out.push_str("  (none or unavailable)\n");
    }
    out
}

fn find_input_device(filter: Option<&str>) -> Option<Device> {
    let host = cpal::default_host();
    if let Some(sub) = filter {
        let low = sub.to_ascii_lowercase();
        if let Ok(devs) = host.input_devices() {
            for d in devs {
                if let Ok(name) = d.name() {
                    if name.to_ascii_lowercase().contains(&low) {
                        return Some(d);
                    }
                }
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(filter: Option<&str>) -> Option<Device> {
    let host = cpal::default_host();
    if let Some(sub) = filter {
        let low = sub.to_ascii_lowercase();
        if let Ok(devs) = host.output_devices() {
            for d in devs {
                if let Ok(name) = d.name() {
                    if name.to_ascii_lowercase().contains(&low) {
                        return Some(d);
                    }
                }
            }
        }
    }
    host.default_output_device()
}

/// Manages active `cpal` RX and TX streams for soundcard-based radio operation.
pub struct SoundcardAudio {
    _in_stream: Option<Stream>,
    _out_stream: Option<Stream>,
    pub rx_sample_rate: u32,
    pub tx_sample_rate: u32,
    tx_buf: Arc<Mutex<VecDeque<f32>>>,
    tx_active: Arc<AtomicBool>,
}

impl SoundcardAudio {
    pub fn open(
        in_filter: Option<&str>,
        out_filter: Option<&str>,
        evt_tx: Sender<RadioEvent>,
    ) -> Self {
        let tx_buf = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let tx_active = Arc::new(AtomicBool::new(false));

        let (in_stream, rx_sr) = Self::open_input(in_filter, evt_tx.clone());
        let (out_stream, tx_sr) =
            Self::open_output(out_filter, tx_buf.clone(), tx_active.clone(), evt_tx);

        Self {
            _in_stream: in_stream,
            _out_stream: out_stream,
            rx_sample_rate: rx_sr,
            tx_sample_rate: tx_sr,
            tx_buf,
            tx_active,
        }
    }

    fn open_input(
        filter: Option<&str>,
        evt_tx: Sender<RadioEvent>,
    ) -> (Option<Stream>, u32) {
        let Some(dev) = find_input_device(filter) else {
            let _ = evt_tx.send(RadioEvent::Log(
                "Audio: no input device found (RX audio disabled)".into(),
            ));
            return (None, 48_000);
        };
        let dev_name = dev.name().unwrap_or_else(|_| "default".into());
        let Ok(cfg) = dev.default_input_config() else {
            let _ = evt_tx.send(RadioEvent::Log(format!(
                "Audio: failed to query input config for {dev_name}"
            )));
            return (None, 48_000);
        };
        let sr = cfg.sample_rate().0;
        let ch = cfg.channels() as usize;
        let err_tx = evt_tx.clone();
        let err_fn = move |e| {
            let _ = err_tx.send(RadioEvent::Log(format!("Audio RX error: {e}")));
        };

        let tx_cb = evt_tx.clone();
        let stream_res = match cfg.sample_format() {
            SampleFormat::F32 => dev.build_input_stream(
                &cfg.into(),
                move |data: &[f32], _| {
                    let mono: Vec<f32> = if ch <= 1 {
                        data.to_vec()
                    } else {
                        data.chunks_exact(ch)
                            .map(|f| f.iter().copied().sum::<f32>() / ch as f32)
                            .collect()
                    };
                    let _ = tx_cb.try_send(RadioEvent::RxAudio {
                        samples: mono,
                        sample_rate: sr,
                    });
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => dev.build_input_stream(
                &cfg.into(),
                move |data: &[i16], _| {
                    let mono: Vec<f32> = if ch <= 1 {
                        data.iter().map(|&s| s as f32 / 32768.0).collect()
                    } else {
                        data.chunks_exact(ch)
                            .map(|f| {
                                f.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / ch as f32
                            })
                            .collect()
                    };
                    let _ = tx_cb.try_send(RadioEvent::RxAudio {
                        samples: mono,
                        sample_rate: sr,
                    });
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => dev.build_input_stream(
                &cfg.into(),
                move |data: &[u16], _| {
                    let mono: Vec<f32> = if ch <= 1 {
                        data.iter()
                            .map(|&s| (s as f32 / 32768.0) - 1.0)
                            .collect()
                    } else {
                        data.chunks_exact(ch)
                            .map(|f| {
                                f.iter()
                                    .map(|&s| (s as f32 / 32768.0) - 1.0)
                                    .sum::<f32>()
                                    / ch as f32
                            })
                            .collect()
                    };
                    let _ = tx_cb.try_send(RadioEvent::RxAudio {
                        samples: mono,
                        sample_rate: sr,
                    });
                },
                err_fn,
                None,
            ),
            _ => {
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio: unsupported input sample format on {dev_name}"
                )));
                return (None, sr);
            }
        };

        match stream_res {
            Ok(stream) => {
                if let Err(e) = stream.play() {
                    let _ = evt_tx.send(RadioEvent::Log(format!(
                        "Audio: failed to start input stream: {e}"
                    )));
                    return (None, sr);
                }
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio RX: opened '{dev_name}' @ {sr} Hz ({ch} ch)"
                )));
                (Some(stream), sr)
            }
            Err(e) => {
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio: failed to open input '{dev_name}': {e}"
                )));
                (None, sr)
            }
        }
    }

    fn open_output(
        filter: Option<&str>,
        tx_buf: Arc<Mutex<VecDeque<f32>>>,
        tx_active: Arc<AtomicBool>,
        evt_tx: Sender<RadioEvent>,
    ) -> (Option<Stream>, u32) {
        let Some(dev) = find_output_device(filter) else {
            let _ = evt_tx.send(RadioEvent::Log(
                "Audio: no output device found (TX audio disabled)".into(),
            ));
            return (None, 48_000);
        };
        let dev_name = dev.name().unwrap_or_else(|_| "default".into());
        let Ok(cfg) = dev.default_output_config() else {
            let _ = evt_tx.send(RadioEvent::Log(format!(
                "Audio: failed to query output config for {dev_name}"
            )));
            return (None, 48_000);
        };
        let sr = cfg.sample_rate().0;
        let ch = cfg.channels() as usize;
        let err_tx = evt_tx.clone();
        let err_fn = move |e| {
            let _ = err_tx.send(RadioEvent::Log(format!("Audio TX error: {e}")));
        };

        let stream_res = match cfg.sample_format() {
            SampleFormat::F32 => dev.build_output_stream(
                &cfg.into(),
                move |data: &mut [f32], _| {
                    if !tx_active.load(Ordering::Relaxed) {
                        data.fill(0.0);
                        return;
                    }
                    let mut guard = tx_buf.lock().unwrap();
                    for frame in data.chunks_exact_mut(ch) {
                        let s = guard.pop_front().unwrap_or(0.0);
                        for out in frame.iter_mut() {
                            *out = s;
                        }
                    }
                    if guard.is_empty() {
                        tx_active.store(false, Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => dev.build_output_stream(
                &cfg.into(),
                move |data: &mut [i16], _| {
                    if !tx_active.load(Ordering::Relaxed) {
                        data.fill(0);
                        return;
                    }
                    let mut guard = tx_buf.lock().unwrap();
                    for frame in data.chunks_exact_mut(ch) {
                        let s = (guard.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 32767.0)
                            .round() as i16;
                        for out in frame.iter_mut() {
                            *out = s;
                        }
                    }
                    if guard.is_empty() {
                        tx_active.store(false, Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            _ => {
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio: unsupported output sample format on {dev_name}"
                )));
                return (None, sr);
            }
        };

        match stream_res {
            Ok(stream) => {
                if let Err(e) = stream.play() {
                    let _ = evt_tx.send(RadioEvent::Log(format!(
                        "Audio: failed to start output stream: {e}"
                    )));
                    return (None, sr);
                }
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio TX: opened '{dev_name}' @ {sr} Hz ({ch} ch)"
                )));
                (Some(stream), sr)
            }
            Err(e) => {
                let _ = evt_tx.send(RadioEvent::Log(format!(
                    "Audio: failed to open output '{dev_name}': {e}"
                )));
                (None, sr)
            }
        }
    }

    /// Queue mono `f32` samples for immediate TX playback.
    pub fn queue_tx(&self, samples: &[f32], sample_rate: u32) {
        let resampled = resample_linear(samples, sample_rate, self.tx_sample_rate);
        let mut guard = self.tx_buf.lock().unwrap();
        guard.clear();
        guard.extend(resampled);
        self.tx_active.store(true, Ordering::Relaxed);
    }

    pub fn is_tx_playing(&self) -> bool {
        self.tx_active.load(Ordering::Relaxed)
    }

    pub fn abort_tx(&self) {
        self.tx_active.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.tx_buf.lock() {
            guard.clear();
        }
    }

    pub fn has_output(&self) -> bool {
        self._out_stream.is_some()
    }
}
