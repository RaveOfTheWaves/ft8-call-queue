//! Hamlib `rigctld` TCP CAT/PTT client + local soundcard audio (`cpal`).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};

use crate::radio::audio::SoundcardAudio;
use crate::radio::{RadioCommand, RadioEvent, RadioHandle, RadioState};

/// Simple synchronous Hamlib `rigctld` TCP client.
pub struct RigctldClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl RigctldClient {
    pub fn connect(addr: &str) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_millis(800)))?;
        stream.set_write_timeout(Some(Duration::from_millis(800)))?;
        let writer = stream.try_clone()?;
        let reader = BufReader::new(stream);
        Ok(Self { reader, writer })
    }

    fn send_line(&mut self, cmd: &str) -> std::io::Result<()> {
        self.writer.write_all(cmd.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    fn read_line(&mut self) -> std::io::Result<String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "rigctld closed connection",
            ));
        }
        Ok(line.trim().to_string())
    }

    pub fn get_freq(&mut self) -> std::io::Result<u64> {
        self.send_line("f")?;
        let line = self.read_line()?;
        line.parse::<u64>().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad freq: {line}"))
        })
    }

    pub fn set_freq(&mut self, hz: u64) -> std::io::Result<()> {
        self.send_line(&format!("F {hz}"))?;
        let _ = self.read_line()?; // RPRT 0
        Ok(())
    }

    pub fn get_mode(&mut self) -> std::io::Result<String> {
        self.send_line("m")?;
        let mode = self.read_line()?;
        let _passband = self.read_line()?;
        Ok(mode)
    }

    pub fn set_mode(&mut self, mode: &str) -> std::io::Result<()> {
        self.send_line(&format!("M {} 0", mode.to_ascii_uppercase()))?;
        let _ = self.read_line()?; // RPRT 0
        Ok(())
    }

    pub fn get_ptt(&mut self) -> std::io::Result<bool> {
        self.send_line("t")?;
        let line = self.read_line()?;
        Ok(line != "0")
    }

    pub fn set_ptt(&mut self, on: bool) -> std::io::Result<()> {
        let v = if on { 1 } else { 0 };
        self.send_line(&format!("T {v}"))?;
        let _ = self.read_line()?; // RPRT 0
        Ok(())
    }

    pub fn get_strength(&mut self) -> std::io::Result<f32> {
        self.send_line("l STRENGTH")?;
        let line = self.read_line()?;
        // Hamlib STRENGTH is dB relative to S9 (-54..+60). Convert to approx dBm (-73 + val).
        let rel = line.parse::<f32>().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad strength: {line}"),
            )
        })?;
        Ok(-73.0 + rel)
    }

    pub fn get_rf_power(&mut self) -> std::io::Result<u8> {
        self.send_line("l RFPOWER")?;
        let line = self.read_line()?;
        let frac = line.parse::<f32>().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad rfpower: {line}"),
            )
        })?;
        Ok((frac.clamp(0.0, 1.0) * 100.0).round() as u8)
    }

    pub fn set_rf_power(&mut self, pct: u8) -> std::io::Result<()> {
        let frac = (pct.min(100) as f32) / 100.0;
        self.send_line(&format!("L RFPOWER {frac:.2}"))?;
        let _ = self.read_line()?; // RPRT 0
        Ok(())
    }

    pub fn get_tx_power_watts(&mut self) -> std::io::Result<f32> {
        self.send_line("l RFPOWER_METER_WATTS")?;
        let line = self.read_line()?;
        if let Ok(w) = line.parse::<f32>() {
            if w >= 0.0 {
                return Ok(w);
            }
        }
        // Fallback to normalized 0.0..1.0 RF power meter (approximate watts on 100W scale)
        self.send_line("l RFPOWER_METER")?;
        let line2 = self.read_line()?;
        let frac = line2.parse::<f32>().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad rfpower_meter: {line2}"),
            )
        })?;
        Ok((frac.clamp(0.0, 1.0)) * 100.0)
    }

    pub fn get_swr(&mut self) -> std::io::Result<f32> {
        self.send_line("l SWR")?;
        let line = self.read_line()?;
        let swr = line.parse::<f32>().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad swr: {line}"))
        })?;
        if swr < 1.0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid swr: {swr}"),
            ));
        }
        Ok(swr)
    }
}

/// Spawn the Hamlib `rigctld` + soundcard radio worker thread.
pub fn spawn(
    addr: String,
    audio_in: Option<String>,
    audio_out: Option<String>,
    initial_freq_hz: u64,
) -> RadioHandle {
    let (cmd_tx, cmd_rx) = unbounded::<RadioCommand>();
    let (evt_tx, evt_rx) = bounded::<RadioEvent>(256);

    let worker = thread::Builder::new()
        .name("radio-hamlib".to_string())
        .spawn(move || {
            run_hamlib_loop(addr, audio_in, audio_out, initial_freq_hz, cmd_rx, evt_tx);
        })
        .expect("spawn radio-hamlib thread");

    RadioHandle::new(cmd_tx, evt_rx, worker)
}

fn run_hamlib_loop(
    addr: String,
    audio_in: Option<String>,
    audio_out: Option<String>,
    initial_freq_hz: u64,
    cmd_rx: Receiver<RadioCommand>,
    evt_tx: Sender<RadioEvent>,
) {
    let audio = SoundcardAudio::open(audio_in.as_deref(), audio_out.as_deref(), evt_tx.clone());

    let mut state = RadioState {
        backend_name: format!("Hamlib ({addr})"),
        connected: false,
        device_info: "Connecting...".to_string(),
        dial_freq_hz: initial_freq_hz,
        rf_mode: "PKTUSB".to_string(),
        ptt: false,
        s_meter_dbm: None,
        tx_drive_pct: None,
        tx_power_w: None,
        tx_swr: None,
        audio_sample_rate: audio.rx_sample_rate,
        last_error: None,
    };
    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));

    let mut backoff_ms = 500u64;

    loop {
        match cmd_rx.try_recv() {
            Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => return,
            _ => {}
        }

        let _ = evt_tx.send(RadioEvent::Log(format!("Hamlib: connecting to {addr} ...")));
        match RigctldClient::connect(&addr) {
            Ok(mut client) => {
                backoff_ms = 500;
                state.connected = true;
                state.last_error = None;
                state.device_info = "rigctld".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log(format!("Hamlib: connected to {addr}")));

                let shutdown =
                    run_connected_hamlib(&mut client, &audio, &mut state, &cmd_rx, &evt_tx);
                if shutdown {
                    let _ = client.set_ptt(false);
                    audio.abort_tx();
                    return;
                }

                state.connected = false;
                state.ptt = false;
                state.device_info = "Disconnected".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log(
                    "Hamlib: disconnected, reconnecting...".into(),
                ));
            }
            Err(e) => {
                state.connected = false;
                state.last_error = Some(e.to_string());
                state.device_info = "Offline".to_string();
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::Log(format!("Hamlib: connect failed: {e}")));
            }
        }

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

fn run_connected_hamlib(
    client: &mut RigctldClient,
    audio: &SoundcardAudio,
    state: &mut RadioState,
    cmd_rx: &Receiver<RadioCommand>,
    evt_tx: &Sender<RadioEvent>,
) -> bool {
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let mut last_tx_meter_poll = Instant::now() - Duration::from_secs(10);
    let mut tx_active = false;
    let mut tx_deadline: Option<Instant> = None;

    loop {
        // 1. Handle outbound commands
        loop {
            match cmd_rx.try_recv() {
                Ok(RadioCommand::Shutdown) | Err(TryRecvError::Disconnected) => {
                    audio.abort_tx();
                    let _ = client.set_ptt(false);
                    return true;
                }
                Ok(RadioCommand::SetFreq(hz)) => {
                    if client.set_freq(hz).is_err() {
                        return false;
                    }
                    state.dial_freq_hz = hz;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetMode(m)) => {
                    if client.set_mode(&m).is_err() {
                        return false;
                    }
                    state.rf_mode = m.to_ascii_uppercase();
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetPtt(on)) => {
                    if client.set_ptt(on).is_err() {
                        return false;
                    }
                    state.ptt = on;
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::SetDrive(pct)) => {
                    let p = pct.min(100);
                    if client.set_rf_power(p).is_err() {
                        return false;
                    }
                    state.tx_drive_pct = Some(p);
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
                Ok(RadioCommand::TransmitAudio {
                    samples,
                    sample_rate,
                }) => {
                    if client.set_ptt(true).is_err() {
                        return false;
                    }
                    state.ptt = true;
                    tx_active = true;
                    let dur_s = samples.len() as f64 / sample_rate.max(1) as f64;
                    tx_deadline = Some(Instant::now() + Duration::from_secs_f64(dur_s + 0.1));
                    if audio.has_output() {
                        audio.queue_tx(&samples, sample_rate);
                    }
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                    let _ = evt_tx.send(RadioEvent::TxStarted);
                }
                Ok(RadioCommand::AbortTx) => {
                    audio.abort_tx();
                    if tx_active || state.ptt {
                        tx_active = false;
                        tx_deadline = None;
                        let _ = client.set_ptt(false);
                        state.ptt = false;
                        let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                        let _ = evt_tx.send(RadioEvent::TxFinished);
                    }
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        // 2. Check if TX playback completed & poll live TX power/SWR meters during TX
        if tx_active {
            if last_tx_meter_poll.elapsed() >= Duration::from_millis(200) {
                last_tx_meter_poll = Instant::now();
                let mut changed = false;
                if let Ok(w) = client.get_tx_power_watts() {
                    state.tx_power_w = Some(w);
                    changed = true;
                }
                if let Ok(swr) = client.get_swr() {
                    state.tx_swr = Some(swr);
                    changed = true;
                }
                if changed {
                    let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                }
            }

            let done_audio = audio.has_output() && !audio.is_tx_playing();
            let done_time = tx_deadline.map(|d| Instant::now() >= d).unwrap_or(false);
            if done_audio || done_time {
                tx_active = false;
                tx_deadline = None;
                let _ = client.set_ptt(false);
                state.ptt = false;
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
                let _ = evt_tx.send(RadioEvent::TxFinished);
            }
        }

        // 3. Periodic CAT poll (every 500 ms when idle)
        if !tx_active && last_poll.elapsed() >= Duration::from_millis(500) {
            last_poll = Instant::now();
            let mut changed = false;
            match client.get_freq() {
                Ok(hz) if hz != state.dial_freq_hz => {
                    state.dial_freq_hz = hz;
                    changed = true;
                }
                Ok(_) => {}
                Err(_) => return false,
            }
            if let Ok(m) = client.get_mode() {
                if m != state.rf_mode && !m.is_empty() {
                    state.rf_mode = m;
                    changed = true;
                }
            }
            if let Ok(p) = client.get_ptt() {
                if p != state.ptt {
                    state.ptt = p;
                    changed = true;
                }
            }
            if let Ok(dbm) = client.get_strength() {
                state.s_meter_dbm = Some(dbm);
                changed = true;
            }
            if let Ok(pct) = client.get_rf_power() {
                if state.tx_drive_pct != Some(pct) {
                    state.tx_drive_pct = Some(pct);
                    changed = true;
                }
            }
            if changed {
                let _ = evt_tx.send(RadioEvent::StateChanged(state.clone()));
            }
        }

        thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn rigctld_client_freq_mode_ptt_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let reader = BufReader::new(stream);
            let mut freq = 14_074_000u64;
            let mut mode = "PKTUSB".to_string();
            let mut ptt = 0u8;
            let mut rfpower = 0.50f32;

            for line in reader.lines().map_while(Result::ok) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                match parts.first().copied() {
                    Some("f") => {
                        let _ = writeln!(writer, "{freq}");
                    }
                    Some("F") => {
                        freq = parts[1].parse().unwrap();
                        let _ = writeln!(writer, "RPRT 0");
                    }
                    Some("m") => {
                        let _ = writeln!(writer, "{mode}");
                        let _ = writeln!(writer, "2400");
                    }
                    Some("M") => {
                        mode = parts[1].to_string();
                        let _ = writeln!(writer, "RPRT 0");
                    }
                    Some("t") => {
                        let _ = writeln!(writer, "{ptt}");
                    }
                    Some("T") => {
                        ptt = parts[1].parse().unwrap();
                        let _ = writeln!(writer, "RPRT 0");
                    }
                    Some("L") if parts.get(1).copied() == Some("RFPOWER") => {
                        rfpower = parts[2].parse().unwrap();
                        let _ = writeln!(writer, "RPRT 0");
                    }
                    Some("l") => match parts.get(1).copied() {
                        Some("STRENGTH") => {
                            let _ = writeln!(writer, "-10");
                        }
                        Some("RFPOWER") => {
                            let _ = writeln!(writer, "{rfpower:.2}");
                        }
                        Some("RFPOWER_METER_WATTS") => {
                            let _ = writeln!(writer, "{:.1}", rfpower * 100.0);
                        }
                        Some("SWR") => {
                            let _ = writeln!(writer, "1.35");
                        }
                        _ => {
                            let _ = writeln!(writer, "0");
                        }
                    },
                    _ => break,
                }
                let _ = writer.flush();
            }
        });

        let mut cli = RigctldClient::connect(&addr).unwrap();
        assert_eq!(cli.get_freq().unwrap(), 14_074_000);
        cli.set_freq(7_074_000).unwrap();
        assert_eq!(cli.get_freq().unwrap(), 7_074_000);
        assert_eq!(cli.get_mode().unwrap(), "PKTUSB");
        cli.set_mode("USB").unwrap();
        assert_eq!(cli.get_mode().unwrap(), "USB");
        assert!(!cli.get_ptt().unwrap());
        cli.set_ptt(true).unwrap();
        assert!(cli.get_ptt().unwrap());
        assert!((cli.get_strength().unwrap() - (-83.0)).abs() < 0.01);
        assert_eq!(cli.get_rf_power().unwrap(), 50);
        cli.set_rf_power(35).unwrap();
        assert_eq!(cli.get_rf_power().unwrap(), 35);
        assert!((cli.get_tx_power_watts().unwrap() - 35.0).abs() < 0.1);
        assert!((cli.get_swr().unwrap() - 1.35).abs() < 0.01);
        drop(cli);
        server.join().unwrap();
    }
}
