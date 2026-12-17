//! Expert Electronics TCI (Transceiver Control Interface) WebSocket client.
//!
//! Primary radio backend for ft8-tui: carries both CAT/PTT control commands
//! (UTF-8 `;`-delimited text frames) and bidirectional RX/TX audio streams
//! (64-byte little-endian `DataStream` header + PCM/float32 payload).

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Error as WsError, Message, WebSocket};

use crate::radio::{resample_linear, RadioCommand, RadioEvent, RadioHandle, RadioState};

pub const TCI_HEADER_LEN: usize = 64;

/// TCI binary `StreamType` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum StreamType {
    IqStream = 0,
    RxAudioStream = 1,
    TxAudioStream = 2,
    TxChrono = 3,
    LineoutStream = 4,
}

impl StreamType {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::IqStream),
            1 => Some(Self::RxAudioStream),
            2 => Some(Self::TxAudioStream),
            3 => Some(Self::TxChrono),
            4 => Some(Self::LineoutStream),
            _ => None,
        }
    }
}

/// TCI binary `SampleType` (`format`) enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SampleFormat {
    Int16 = 0,
    Int24 = 1,
    Int32 = 2,
    Float32 = 3,
    Float64 = 4,
}

impl SampleFormat {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Int16),
            1 => Some(Self::Int24),
            2 => Some(Self::Int32),
            3 => Some(Self::Float32),
            4 => Some(Self::Float64),
            _ => None,
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "int16" => Some(Self::Int16),
            "int24" => Some(Self::Int24),
            "int32" => Some(Self::Int32),
            "float32" => Some(Self::Float32),
            "float64" => Some(Self::Float64),
            _ => None,
        }
    }
}

/// Official 64-byte little-endian TCI binary `DataStream` header (16 × u32).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TciStreamHeader {
    pub receiver: u32,
    pub sample_rate: u32,
    pub format: u32,
    pub codec: u32,
    pub crc: u32,
    /// Total number of sample values in payload (frames * channels).
    pub length: u32,
    pub stream_type: u32,
    /// Number of channels (1 = mono, 2 = stereo; 0 treated as 2 in legacy TCI 1.x).
    pub channels: u32,
    pub count: u32,
}

impl TciStreamHeader {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < TCI_HEADER_LEN {
            return None;
        }
        let u = |idx: usize| -> u32 {
            let off = idx * 4;
            u32::from_le_bytes([
                bytes[off],
                bytes[off + 1],
                bytes[off + 2],
                bytes[off + 3],
            ])
        };
        Some(Self {
            receiver: u(0),
            sample_rate: u(1),
            format: u(2),
            codec: u(3),
            crc: u(4),
            length: u(5),
            stream_type: u(6),
            channels: u(7),
            count: u(8),
        })
    }

    pub fn encode(&self) -> [u8; TCI_HEADER_LEN] {
        let mut buf = [0u8; TCI_HEADER_LEN];
        let fields = [
            self.receiver,
            self.sample_rate,
            self.format,
            self.codec,
            self.crc,
            self.length,
            self.stream_type,
            self.channels,
            self.count,
        ];
        for (i, val) in fields.iter().enumerate() {
            buf[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }
        buf
    }

    pub fn effective_channels(&self) -> usize {
        if self.channels == 0 {
            2
        } else {
            self.channels as usize
        }
    }
}

/// Decode a TCI binary RX audio payload into mono `f32` samples in `[-1.0, 1.0]`.
pub fn decode_rx_payload(header: &TciStreamHeader, payload: &[u8]) -> Vec<f32> {
    let ch = header.effective_channels();
    let format = SampleFormat::from_u32(header.format).unwrap_or(SampleFormat::Float32);
    let raw: Vec<f32> = match format {
        SampleFormat::Float32 => payload
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
        SampleFormat::Int16 => payload
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
            .collect(),
        SampleFormat::Int24 => payload
            .chunks_exact(3)
            .map(|c| {
                let sign = if c[2] & 0x80 != 0 { 0xFF } else { 0x00 };
                i32::from_le_bytes([c[0], c[1], c[2], sign]) as f32 / 8_388_608.0
            })
            .collect(),
        SampleFormat::Int32 => payload
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0)
            .collect(),
        SampleFormat::Float64 => payload
            .chunks_exact(8)
            .map(|c| {
                f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
            })
            .collect(),
    };

    if ch <= 1 {
        raw
    } else {
        raw.chunks_exact(ch)
            .map(|frame| frame.iter().copied().sum::<f32>() / ch as f32)
            .collect()
    }
}

/// Encode mono `f32` samples into a full TCI `TxAudioStream` binary frame.
pub fn encode_tx_frame(
    receiver: u32,
    sample_rate: u32,
    format: SampleFormat,
    channels: u32,
    count: u32,
    mono_samples: &[f32],
) -> Vec<u8> {
    let ch = if channels == 0 { 2 } else { channels as usize };
    let total_values = mono_samples.len() * ch;
    let header = TciStreamHeader {
        receiver,
        sample_rate,
        format: format as u32,
        codec: 0,
        crc: 0,
        length: total_values as u32,
        stream_type: StreamType::TxAudioStream as u32,
        channels: ch as u32,
        count,
    };

    let bps = match format {
        SampleFormat::Int16 => 2,
        SampleFormat::Int24 => 3,
        SampleFormat::Int32 | SampleFormat::Float32 => 4,
        SampleFormat::Float64 => 8,
    };

    let mut out = Vec::with_capacity(TCI_HEADER_LEN + total_values * bps);
    out.extend_from_slice(&header.encode());

    for &s in mono_samples {
        let clamped = s.clamp(-1.0, 1.0);
        for _ in 0..ch {
            match format {
                SampleFormat::Float32 => out.extend_from_slice(&clamped.to_le_bytes()),
                SampleFormat::Int16 => {
                    let v = (clamped * 32767.0).round() as i16;
                    out.extend_from_slice(&v.to_le_bytes());
                }
                SampleFormat::Int24 => {
                    let v = (clamped * 8_388_607.0).round() as i32;
                    let b = v.to_le_bytes();
                    out.extend_from_slice(&b[0..3]);
                }
                SampleFormat::Int32 => {
                    let v = (clamped * 2_147_483_647.0).round() as i32;
                    out.extend_from_slice(&v.to_le_bytes());
                }
                SampleFormat::Float64 => {
                    out.extend_from_slice(&(clamped as f64).to_le_bytes());
                }
            }
        }
    }
    out
}

/// Parsed TCI text command (`name:arg0,arg1,...;`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TciTextCmd {
    pub name: String,
    pub args: Vec<String>,
}

/// Parse one or more `;`-terminated TCI text commands from a WebSocket text frame.
pub fn parse_tci_text(text: &str) -> Vec<TciTextCmd> {
    let mut cmds = Vec::new();
    for raw in text.split(';') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, rest)) = trimmed.split_once(':') {
            let args = rest
                .split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect();
            cmds.push(TciTextCmd {
                name: name.trim().to_ascii_lowercase(),
                args,
            });
        } else {
            cmds.push(TciTextCmd {
                name: trimmed.to_ascii_lowercase(),
                args: Vec::new(),
            });
        }
    }
    cmds
}

fn configure_socket_timeout(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    if let MaybeTlsStream::Plain(ref tcp) = ws.get_ref() {
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(20)));
        let _ = tcp.set_nodelay(true);
    }
}

/// Spawn the TCI radio worker thread.
pub fn spawn(
    url: String,
    trx: u32,
    desired_sample_rate: u32,
    initial_freq_hz: u64,
) -> RadioHandle {
    let (cmd_tx, cmd_rx) = unbounded::<RadioCommand>();
    let (evt_tx, evt_rx) = bounded::<RadioEvent>(256);

    let worker = thread::Builder::new()
        .name("radio-tci".to_string())
        .spawn(move || {
            run_tci_loop(url, trx, desired_sample_rate, initial_freq_hz, cmd_rx, evt_tx);
        })
        .expect("spawn radio-tci thread");

    RadioHandle::new(cmd_tx, evt_rx, worker)
}

fn run_tci_loop(
    url: String,
    trx: u32,
    desired_sample_rate: u32,
    initial_freq_hz: u64,
    cmd_rx: Receiver<RadioCommand>,
    evt_tx: Sender<RadioEvent>,
) {
    let mut state = RadioState {
        backend_name: format!("TCI ({url})"),
        connected: false,
        device_info: "Connecting...".to_string(),
        dial_freq_hz: initial_freq_hz,
        rf_mode: "DIGU".to_string(),
        ptt: false,
        s_meter_dbm: None,
        tx_drive_pct: None,
        tx_power_w: None,
        tx_swr: None,
        audio_sample_rate: desired_sample_rate,
        last_error: None,
    };
    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));

    let mut backoff_ms = 500u64;

    loop {
        // Check for shutdown before attempting connect
        match cmd_rx.try_recv() {
            Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
            _ => {}
        }

        let _ = evt_tx.send(RadioEvent::Log(format!("TCI: connecting to {url} ...")));
        match connect(url.as_str()) {
            Ok((mut ws, _resp)) => {
                backoff_ms = 500;
                configure_socket_timeout(&mut ws);
                state.connected = true;
                state.last_error = None;
                state.device_info = "Connected".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log(format!("TCI: connected to {url}")));

                let shutdown = run_connected_session(
                    &mut ws,
                    trx,
                    desired_sample_rate,
                    &mut state,
                    &cmd_rx,
                    &evt_tx,
                );
                let _ = ws.close(None);
                if shutdown {
                    return;
                }

                state.connected = false;
                state.ptt = false;
                state.device_info = "Disconnected".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log("TCI: disconnected, reconnecting...".into()));
            }
            Err(e) => {
                state.connected = false;
                state.last_error = Some(e.to_string());
                state.device_info = "Offline".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log(format!("TCI: connect failed: {e}")));
            }
        }

        // Sleep with responsive shutdown check
        let deadline = Instant::now() + Duration::from_millis(backoff_ms);
        while Instant::now() < deadline {
            match cmd_rx.try_recv() {
                Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
        backoff_ms = (backoff_ms * 2).min(5_000);
    }
}

/// Returns `true` if caller requested shutdown, `false` if connection dropped.
fn run_connected_session(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    trx: u32,
    desired_sample_rate: u32,
    state: &mut RadioState,
    cmd_rx: &Receiver<RadioCommand>,
    evt_tx: &Sender<RadioEvent>,
) -> bool {
    let mut negotiated_rate = desired_sample_rate;
    let mut negotiated_format = SampleFormat::Float32;
    let mut negotiated_channels: u32 = 2; // safe default; updated from server
    let mut negotiated_samples: usize = 1024;
    let mut audio_started;

    let mut tx_queue: VecDeque<f32> = VecDeque::new();
    let mut tx_active = false;
    let mut tx_count: u32 = 0;
    let mut saw_tx_chrono = false;
    let mut tx_started_at: Option<Instant> = None;
    let mut last_fallback_tx = Instant::now();

    let send_text = |ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, s: String| -> bool {
        ws.send(Message::Text(s)).is_ok()
    };

    // Proactively request initial state + audio stream negotiation (also re-sent on `ready;`)
    let negotiate_audio = |ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, rate: u32, trx: u32| -> bool {
        let cmds = [
            format!("audio_samplerate:{rate};"),
            "audio_stream_sample_type:float32;".to_string(),
            "audio_stream_channels:1;".to_string(),
            "audio_stream_samples:1024;".to_string(),
            format!("audio_start:{trx};"),
            "tx_sensors_enable:true,200;".to_string(),
            format!("drive:{trx};"),
            format!("vfo:{trx},0;"),
            format!("modulation:{trx};"),
        ];
        for c in cmds {
            if ws.send(Message::Text(c)).is_err() {
                return false;
            }
        }
        true
    };

    // Start negotiation immediately (some TCI servers don't send `ready;` until polled)
    if !negotiate_audio(ws, desired_sample_rate, trx) {
        return false;
    }
    audio_started = true;

    loop {
        // 1. Drain outbound RadioCommands
        loop {
            match cmd_rx.try_recv() {
                Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => {
                    let _ = send_text(ws, format!("trx:{trx},false,tci;"));
                    let _ = send_text(ws, format!("audio_stop:{trx};"));
                    return true;
                }
                Ok(RadioCommand::SetFreq(hz)) => {
                    if !send_text(ws, format!("vfo:{trx},0,{hz};")) {
                        return false;
                    }
                    state.dial_freq_hz = hz;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetMode(m)) => {
                    let mode_up = m.to_ascii_uppercase();
                    if !send_text(ws, format!("modulation:{trx},{mode_up};")) {
                        return false;
                    }
                    state.rf_mode = mode_up;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetPtt(on)) => {
                    let b = if on { "true" } else { "false" };
                    if !send_text(ws, format!("trx:{trx},{b},tci;")) {
                        return false;
                    }
                    state.ptt = on;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetDrive(pct)) => {
                    let p = pct.min(100);
                    if !send_text(ws, format!("drive:{trx},{p};")) {
                        return false;
                    }
                    state.tx_drive_pct = Some(p);
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::TransmitAudio {
                    samples,
                    sample_rate,
                }) => {
                    let resampled = resample_linear(&samples, sample_rate, negotiated_rate);
                    tx_queue.clear();
                    tx_queue.extend(resampled);
                    tx_active = true;
                    tx_count = 0;
                    saw_tx_chrono = false;
                    tx_started_at = Some(Instant::now());
                    last_fallback_tx = Instant::now();
                    if !send_text(ws, format!("trx:{trx},true,tci;")) {
                        return false;
                    }
                    state.ptt = true;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                    let _ = evt_tx.send(RadioEvent::TxStarted);
                }
                Ok(RadioCommand::AbortTx) => {
                    tx_queue.clear();
                    if tx_active || state.ptt {
                        tx_active = false;
                        tx_started_at = None;
                        let _ = send_text(ws, format!("trx:{trx},false,tci;"));
                        state.ptt = false;
                        let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                        let _ = evt_tx.send(RadioEvent::TxFinished);
                    }
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        // 2. Fallback TX pacing if server hasn't sent TX_CHRONO within 150 ms
        if tx_active && !saw_tx_chrono {
            if let Some(started) = tx_started_at {
                let frame_dur = Duration::from_secs_f64(
                    negotiated_samples as f64 / negotiated_rate.max(8000) as f64,
                );
                if started.elapsed() >= Duration::from_millis(150)
                    && last_fallback_tx.elapsed() >= frame_dur
                {
                    last_fallback_tx = Instant::now();
                    let n = negotiated_samples.min(tx_queue.len());
                    if n > 0 {
                        let mut chunk: Vec<f32> = tx_queue.drain(..n).collect();
                        if chunk.len() < negotiated_samples {
                            chunk.resize(negotiated_samples, 0.0);
                        }
                        let pkt = encode_tx_frame(
                            trx,
                            negotiated_rate,
                            negotiated_format,
                            negotiated_channels,
                            tx_count,
                            &chunk,
                        );
                        tx_count = tx_count.wrapping_add(1);
                        if ws.send(Message::Binary(pkt)).is_err() {
                            return false;
                        }
                    } else {
                        tx_active = false;
                        tx_started_at = None;
                        let _ = send_text(ws, format!("trx:{trx},false,tci;"));
                        state.ptt = false;
                        let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                        let _ = evt_tx.send(RadioEvent::TxFinished);
                    }
                }
            }
        }

        // 3. Read next WebSocket message (non-blocking via 20ms read timeout)
        match ws.read() {
            Ok(Message::Text(txt)) => {
                let mut changed = false;
                for cmd in parse_tci_text(&txt) {
                    match cmd.name.as_str() {
                        "protocol" => {
                            let info = cmd.args.join(" ");
                            if !info.is_empty() {
                                state.device_info = info;
                                changed = true;
                            }
                        }
                        "device" => {
                            if let Some(dev) = cmd.args.first() {
                                state.device_info = dev.clone();
                                changed = true;
                            }
                        }
                        "ready" => {
                            if !audio_started {
                                if !negotiate_audio(ws, desired_sample_rate, trx) {
                                    return false;
                                }
                                audio_started = true;
                            }
                        }
                        "vfo" => {
                            // vfo:trx,channel,freq_hz
                            if cmd.args.len() >= 3 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                let ch = cmd.args[1].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx && ch == 0 {
                                    if let Ok(hz) = cmd.args[2].parse::<u64>() {
                                        if state.dial_freq_hz != hz {
                                            state.dial_freq_hz = hz;
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                        "modulation" => {
                            if cmd.args.len() >= 2 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    let m = cmd.args[1].to_ascii_uppercase();
                                    if state.rf_mode != m {
                                        state.rf_mode = m;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        "trx" => {
                            if cmd.args.len() >= 2 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    let on = cmd.args[1].eq_ignore_ascii_case("true");
                                    if state.ptt != on {
                                        state.ptt = on;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        "audio_samplerate" => {
                            if let Some(r) = cmd.args.first().and_then(|s| s.parse::<u32>().ok()) {
                                if r > 0 {
                                    negotiated_rate = r;
                                    state.audio_sample_rate = r;
                                    changed = true;
                                }
                            }
                        }
                        "audio_stream_sample_type" => {
                            if let Some(fmt) =
                                cmd.args.first().and_then(|s| SampleFormat::from_str_name(s))
                            {
                                negotiated_format = fmt;
                            }
                        }
                        "audio_stream_channels" => {
                            if let Some(c) = cmd.args.first().and_then(|s| s.parse::<u32>().ok()) {
                                if c == 1 || c == 2 {
                                    negotiated_channels = c;
                                }
                            }
                        }
                        "audio_stream_samples" => {
                            if let Some(n) = cmd.args.first().and_then(|s| s.parse::<usize>().ok()) {
                                if (64..=8192).contains(&n) {
                                    negotiated_samples = n;
                                }
                            }
                        }
                        "rx_smeter" => {
                            if cmd.args.len() >= 3 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                let ch = cmd.args[1].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx && ch == 0 {
                                    if let Ok(dbm) = cmd.args[2].parse::<f32>() {
                                        state.s_meter_dbm = Some(dbm);
                                        changed = true;
                                    }
                                }
                            }
                        }
                        "drive" => {
                            // drive:trx,pct or legacy drive:pct
                            let parsed = if cmd.args.len() >= 2 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    cmd.args[1].parse::<f32>().ok()
                                } else {
                                    None
                                }
                            } else {
                                cmd.args.first().and_then(|s| s.parse::<f32>().ok())
                            };
                            if let Some(p) = parsed {
                                let pct = p.round().clamp(0.0, 100.0) as u8;
                                if state.tx_drive_pct != Some(pct) {
                                    state.tx_drive_pct = Some(pct);
                                    changed = true;
                                }
                            }
                        }
                        "tx_sensors" => {
                            // TCI 2.x: tx_sensors:trx,mic_dbm,rms_power_w,peak_power_w,swr;
                            if cmd.args.len() >= 5 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    let rms = cmd.args[2].parse::<f32>().ok();
                                    let peak = cmd.args[3].parse::<f32>().ok();
                                    let swr = cmd.args[4].parse::<f32>().ok();
                                    let pwr = match (rms, peak) {
                                        (Some(r), Some(p)) if r <= 0.01 && p > 0.01 => Some(p),
                                        (Some(r), _) => Some(r),
                                        (None, Some(p)) => Some(p),
                                        (None, None) => None,
                                    };
                                    if let Some(w) = pwr {
                                        state.tx_power_w = Some(w.max(0.0));
                                        changed = true;
                                    }
                                    if let Some(s) = swr {
                                        state.tx_swr = Some(s.max(1.0));
                                        changed = true;
                                    }
                                }
                            }
                        }
                        "tx_power" => {
                            // TCI 1.x / Thetis: tx_power:watts or tx_power:trx,watts
                            let parsed = if cmd.args.len() >= 2 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    cmd.args[1].parse::<f32>().ok()
                                } else {
                                    None
                                }
                            } else {
                                cmd.args.first().and_then(|s| s.parse::<f32>().ok())
                            };
                            if let Some(w) = parsed {
                                state.tx_power_w = Some(w.max(0.0));
                                changed = true;
                            }
                        }
                        "tx_swr" => {
                            // TCI 1.x / Thetis: tx_swr:swr or tx_swr:trx,swr
                            let parsed = if cmd.args.len() >= 2 {
                                let t = cmd.args[0].parse::<u32>().unwrap_or(u32::MAX);
                                if t == trx {
                                    cmd.args[1].parse::<f32>().ok()
                                } else {
                                    None
                                }
                            } else {
                                cmd.args.first().and_then(|s| s.parse::<f32>().ok())
                            };
                            if let Some(swr) = parsed {
                                state.tx_swr = Some(swr.max(1.0));
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }
                if changed {
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
            }
            Ok(Message::Binary(bin)) => {
                if let Some(hdr) = TciStreamHeader::parse(&bin) {
                    if hdr.receiver == trx {
                        match StreamType::from_u32(hdr.stream_type) {
                            Some(StreamType::RxAudioStream) => {
                                let mono = decode_rx_payload(&hdr, &bin[TCI_HEADER_LEN..]);
                                if !mono.is_empty() {
                                    let sr = if hdr.sample_rate > 0 {
                                        hdr.sample_rate
                                    } else {
                                        negotiated_rate
                                    };
                                    let _ = evt_tx.try_send(RadioEvent::RxAudio {
                                        samples: mono,
                                        sample_rate: sr,
                                    });
                                }
                            }
                            Some(StreamType::TxChrono) => {
                                saw_tx_chrono = true;
                                if tx_active {
                                    let ch = hdr.effective_channels();
                                    let req_frames = if hdr.length > 0 {
                                        (hdr.length as usize) / ch
                                    } else {
                                        negotiated_samples
                                    };
                                    let req_rate = if hdr.sample_rate > 0 {
                                        hdr.sample_rate
                                    } else {
                                        negotiated_rate
                                    };
                                    let req_fmt = SampleFormat::from_u32(hdr.format)
                                        .unwrap_or(negotiated_format);

                                    if tx_queue.is_empty() {
                                        // Send one zeroed tail frame, then unkey PTT
                                        let silence = vec![0.0f32; req_frames];
                                        let pkt = encode_tx_frame(
                                            trx,
                                            req_rate,
                                            req_fmt,
                                            ch as u32,
                                            hdr.count,
                                            &silence,
                                        );
                                        let _ = ws.send(Message::Binary(pkt));
                                        tx_active = false;
                                        tx_started_at = None;
                                        let _ = send_text(ws, format!("trx:{trx},false,tci;"));
                                        state.ptt = false;
                                        let _ =
                                            evt_tx.send(RadioEvent::StateChanged(state.clone()));
                                        let _ = evt_tx.send(RadioEvent::TxFinished);
                                    } else {
                                        let n = req_frames.min(tx_queue.len());
                                        let mut chunk: Vec<f32> = tx_queue.drain(..n).collect();
                                        if chunk.len() < req_frames {
                                            chunk.resize(req_frames, 0.0);
                                        }
                                        let pkt = encode_tx_frame(
                                            trx,
                                            req_rate,
                                            req_fmt,
                                            ch as u32,
                                            hdr.count,
                                            &chunk,
                                        );
                                        tx_count = hdr.count.wrapping_add(1);
                                        if ws.send(Message::Binary(pkt)).is_err() {
                                            return false;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => return false,
            Ok(_) => {}
            Err(WsError::Io(ref e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::accept;

    #[test]
    fn header_roundtrip() {
        let h = TciStreamHeader {
            receiver: 0,
            sample_rate: 48_000,
            format: SampleFormat::Float32 as u32,
            codec: 0,
            crc: 0,
            length: 2048,
            stream_type: StreamType::RxAudioStream as u32,
            channels: 2,
            count: 42,
        };
        let bytes = h.encode();
        assert_eq!(bytes.len(), 64);
        let parsed = TciStreamHeader::parse(&bytes).unwrap();
        assert_eq!(parsed, h);
    }

    #[test]
    fn parse_multiple_tci_commands() {
        let cmds = parse_tci_text("VFO:0,0,14074000; MODULATION:0,DIGU; ready;");
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].name, "vfo");
        assert_eq!(cmds[0].args, vec!["0", "0", "14074000"]);
        assert_eq!(cmds[1].name, "modulation");
        assert_eq!(cmds[1].args, vec!["0", "DIGU"]);
        assert_eq!(cmds[2].name, "ready");
        assert!(cmds[2].args.is_empty());
    }

    #[test]
    fn encode_decode_audio_stereo_float32() {
        let mono = vec![0.25f32, -0.5, 0.75, 0.0];
        let pkt = encode_tx_frame(0, 48_000, SampleFormat::Float32, 2, 7, &mono);
        let hdr = TciStreamHeader::parse(&pkt).unwrap();
        assert_eq!(hdr.stream_type, StreamType::TxAudioStream as u32);
        assert_eq!(hdr.length, 8);
        assert_eq!(hdr.channels, 2);
        let decoded = decode_rx_payload(&hdr, &pkt[TCI_HEADER_LEN..]);
        assert_eq!(decoded.len(), 4);
        for (a, b) in mono.iter().zip(decoded.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn mock_tci_server_vfo_rx_and_tx_chrono_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = accept(stream).unwrap();
            ws.send(Message::Text(
                "protocol:ExpertSDR3,1.11;device:SunSDR2DX;vfo:0,0,7074000;modulation:0,DIGU;drive:0,50;tx_sensors:0,-27.2,47.4,67.5,1.7;audio_samplerate:12000;audio_stream_channels:1;ready;".into(),
            ))
            .unwrap();

            // Send one RX audio frame
            let rx_hdr = TciStreamHeader {
                receiver: 0,
                sample_rate: 12_000,
                format: SampleFormat::Float32 as u32,
                codec: 0,
                crc: 0,
                length: 4,
                stream_type: StreamType::RxAudioStream as u32,
                channels: 1,
                count: 1,
            };
            let mut rx_bin = Vec::from(rx_hdr.encode());
            for s in [0.1f32, 0.2, 0.3, 0.4] {
                rx_bin.extend_from_slice(&s.to_le_bytes());
            }
            ws.send(Message::Binary(rx_bin)).unwrap();

            let mut got_tx_audio = false;
            let mut got_vfo_set = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !(got_tx_audio && got_vfo_set) {
                if let Ok(msg) = ws.read() {
                    match msg {
                        Message::Text(t) => {
                            for c in parse_tci_text(&t) {
                                if c.name == "vfo" && c.args.get(2).map(|s| s.as_str()) == Some("14074000") {
                                    got_vfo_set = true;
                                }
                                if c.name == "trx" && c.args.get(1).map(|s| s.as_str()) == Some("true") {
                                    // Emit TX_CHRONO requesting 4 frames
                                    let chrono_hdr = TciStreamHeader {
                                        receiver: 0,
                                        sample_rate: 12_000,
                                        format: SampleFormat::Float32 as u32,
                                        codec: 0,
                                        crc: 0,
                                        length: 4,
                                        stream_type: StreamType::TxChrono as u32,
                                        channels: 1,
                                        count: 1,
                                    };
                                    ws.send(Message::Binary(chrono_hdr.encode().to_vec())).unwrap();
                                }
                            }
                        }
                        Message::Binary(b) => {
                            if let Some(h) = TciStreamHeader::parse(&b) {
                                if h.stream_type == StreamType::TxAudioStream as u32 {
                                    got_tx_audio = true;
                                    // Send another TX_CHRONO so client finishes and unkeys
                                    let chrono_hdr = TciStreamHeader {
                                        receiver: 0,
                                        sample_rate: 12_000,
                                        format: SampleFormat::Float32 as u32,
                                        codec: 0,
                                        crc: 0,
                                        length: 4,
                                        stream_type: StreamType::TxChrono as u32,
                                        channels: 1,
                                        count: 2,
                                    };
                                    let _ = ws.send(Message::Binary(chrono_hdr.encode().to_vec()));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            assert!(got_vfo_set, "server should have received VFO set");
            assert!(got_tx_audio, "server should have received TxAudioStream");
        });

        let handle = spawn(format!("ws://127.0.0.1:{port}"), 0, 12_000, 14_074_000);
        let mut saw_rx = false;
        let mut saw_connected = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(saw_rx && saw_connected) {
            if let Ok(evt) = handle.evt_rx.recv_timeout(Duration::from_millis(50)) {
                match evt {
                    RadioEvent::StateChanged(st) if st.connected && st.device_info == "SunSDR2DX" => {
                        assert_eq!(st.tx_drive_pct, Some(50));
                        assert!((st.tx_power_w.unwrap_or(0.0) - 47.4).abs() < 0.01);
                        assert!((st.tx_swr.unwrap_or(0.0) - 1.7).abs() < 0.01);
                        saw_connected = true;
                    }
                    RadioEvent::RxAudio { samples, .. } if samples.len() == 4 => {
                        saw_rx = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_connected);
        assert!(saw_rx);

        handle.send(RadioCommand::SetFreq(14_074_000));
        handle.send(RadioCommand::TransmitAudio {
            samples: vec![0.5, -0.5, 0.25, -0.25],
            sample_rate: 12_000,
        });

        server.join().unwrap();
        handle.shutdown();
    }
}
