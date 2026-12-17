//! Application controller: owns radio, DSP, decoder, QSO sequencer and call queue,
//! drives them from `tick()`, handles keyboard input and produces `UiSnapshot`s.

use std::time::Instant;

use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ft8_queue_engine::Mode;

use crate::adif::{append_adif_record, load_adif_worked};
use crate::band::{band_dial_freq, canon_band, freq_to_band, mode_name, parse_digital_mode};
use crate::config::Config;
use crate::dsp::{encode_tx_audio, DecodeBatch, DecoderWorker, RxDsp, SlotClock};
use crate::qso::{parse_ft8_message, DirectedPayload, ParsedMessage, QsoSequencer, QsoStage, TxSlot};
use crate::queue::{CallQueue, QueueAction, QueueKey, RecentCq};
use crate::radio::{spawn_radio, RadioCommand, RadioEvent, RadioHandle, RadioState};
use crate::view::{DecodeKind, DecodeRow, ModalState, Pane, UiSnapshot};

pub const MAX_DECODES: usize = 300;
pub const MAX_LOG: usize = 200;
const FREQ_STEP_HZ: f32 = 50.0;
const TX_START_WINDOW_S: f64 = 1.5;

pub struct App {
    pub cfg: Config,
    pub mode: Mode,
    pub radio: RadioHandle,
    pub radio_state: RadioState,
    pub dsp: RxDsp,
    pub decoder: DecoderWorker,
    pub qso: QsoSequencer,
    pub queue: CallQueue,
    pub tx_gain: f32,

    pub decodes: Vec<DecodeRow>,
    pub event_log: Vec<String>,

    pub focused: Pane,
    pub decode_sel: usize,
    pub queue_sel: usize,
    pub cq_sel: usize,
    pub tx_sel: usize,
    pub modal: ModalState,
    pub status_msg: Option<String>,

    pub should_quit: bool,
    pub tx_in_progress: bool,
    pub last_tx_slot_index: Option<u64>,
    pub state_dirty: bool,
}

fn hhmmss(secs: u32) -> String {
    format!("{:02}{:02}{:02}", (secs / 3600) % 24, (secs / 60) % 60, secs % 60)
}

impl App {
    pub fn new(cfg: Config) -> Self {
        let mode: Mode = cfg.mode.into();
        let my_call = cfg.normalized_call();
        let mut queue = CallQueue::new(
            cfg.tx_turns,
            cfg.silence_timeout,
            cfg.cq_ttl,
            cfg.call_b4,
            cfg.arm,
        );
        queue.set_watch_bands(cfg.bands.as_deref());
        queue.set_watch_modes(cfg.modes.as_deref());

        let radio_state = RadioState {
            dial_freq_hz: cfg.initial_freq_hz(),
            ..RadioState::default()
        };
        let qso = QsoSequencer::new(
            my_call.clone(),
            cfg.normalized_grid(),
            cfg.rx_freq,
            cfg.tx_freq,
        );
        let tx_gain = cfg.tx_gain.clamp(0.05, 1.0);
        let radio = spawn_radio(&cfg);
        let decoder = DecoderWorker::spawn(my_call.clone(), cfg.depth, mode);

        let mut app = Self {
            dsp: RxDsp::new(mode),
            mode,
            radio,
            radio_state,
            decoder,
            qso,
            queue,
            tx_gain,
            decodes: Vec::new(),
            event_log: Vec::new(),
            focused: Pane::BandActivity,
            decode_sel: 0,
            queue_sel: 0,
            cq_sel: 0,
            tx_sel: 0,
            modal: ModalState::None,
            status_msg: None,
            should_quit: false,
            tx_in_progress: false,
            last_tx_slot_index: None,
            state_dirty: false,
            cfg,
        };

        app.log(format!(
            "ft8-tui {} — {} {} radio={:?}",
            env!("CARGO_PKG_VERSION"),
            my_call,
            mode_name(mode),
            app.cfg.radio
        ));
        match app.queue.load_state(&app.cfg.state_file) {
            Ok(n) if n > 0 => app.log(format!("loaded {n} queued call(s) from {}", app.cfg.state_file.display())),
            Ok(_) => {}
            Err(e) => app.log(format!("queue state load failed: {e}")),
        }
        match load_adif_worked(&app.cfg.adif) {
            Ok(list) => {
                let n = list.len();
                for (call, band, _mode, day) in list {
                    if !day.is_empty() {
                        app.queue.worked_days.insert((call, band, day));
                    }
                }
                if n > 0 {
                    app.log(format!("loaded {n} logged QSO(s) from {}", app.cfg.adif.display()));
                }
            }
            Err(e) => app.log(format!("ADIF load failed: {e}")),
        }
        if app.cfg.arm {
            app.log("call queue ARMED".into());
        }
        if let Some(pct) = app.cfg.power {
            app.set_radio_power(pct);
        }
        app
    }

    pub fn log(&mut self, msg: String) {
        self.event_log
            .push(format!("{} {msg}", Utc::now().format("%H:%M:%S")));
        if self.event_log.len() > MAX_LOG {
            let n = self.event_log.len() - MAX_LOG;
            self.event_log.drain(..n);
        }
    }

    fn cur_band(&self) -> &'static str {
        freq_to_band(self.radio_state.dial_freq_hz)
    }

    fn is_busy(&self) -> bool {
        self.queue.active_call.is_some()
            || self.tx_in_progress
            || matches!(
                self.qso.stage,
                QsoStage::Calling | QsoStage::ReportSent | QsoStage::RReportSent | QsoStage::Rr73Sent
            )
            || (self.qso.stage == QsoStage::Completed && self.qso.tx_enabled)
    }

    fn is_queued(&self, call: &str) -> bool {
        self.queue
            .queues
            .values()
            .any(|l| l.iter().any(|e| e.call == call))
    }

    // ------------------------------------------------------------------ tick

    pub fn tick(&mut self) {
        self.drain_radio_events();

        let clock = SlotClock::now(self.mode);
        if let Some(job) = self.dsp.poll_slot_rollover(clock, self.radio_state.dial_freq_hz) {
            if !self.decoder.submit(job) {
                self.log("decoder busy — slot dropped".into());
            }
        }

        while let Ok(batch) = self.decoder.result_rx.try_recv() {
            self.process_batch(batch);
        }

        if let Some(QueueAction::HaltAndRotate { reason }) = self
            .queue
            .check_silence_watchdog(self.tx_in_progress, Instant::now())
        {
            self.on_halt_and_rotate(reason);
        }

        self.maybe_start_tx(clock);

        // Safety: never stay "transmitting" across a whole missed slot.
        if self.tx_in_progress {
            if let Some(i) = self.last_tx_slot_index {
                if clock.slot_index > i + 1 {
                    self.tx_in_progress = false;
                }
            }
        }

        self.clamp_selections();
        if self.state_dirty {
            self.save_state();
        }
    }

    fn drain_radio_events(&mut self) {
        while let Ok(evt) = self.radio.evt_rx.try_recv() {
            match evt {
                RadioEvent::StateChanged(s) => self.radio_state = s,
                RadioEvent::RxAudio { samples, sample_rate } => {
                    self.dsp.push_rx_audio(&samples, sample_rate)
                }
                RadioEvent::TxStarted => self.tx_in_progress = true,
                RadioEvent::TxFinished => self.on_tx_finished(),
                RadioEvent::Log(m) => self.log(m),
            }
        }
    }

    fn on_tx_finished(&mut self) {
        let was = self.tx_in_progress;
        self.tx_in_progress = false;
        if !was {
            return;
        }
        if self.radio_state.tx_power_w.is_some() || self.radio_state.tx_swr.is_some() {
            let pwr = self
                .radio_state
                .tx_power_w
                .map(|w| format!("{w:.1}W"))
                .unwrap_or_else(|| "--W".into());
            let swr = self
                .radio_state
                .tx_swr
                .map(|s| format!("SWR {s:.2}:1"))
                .unwrap_or_else(|| "SWR --".into());
            let warn = if self.radio_state.tx_swr.unwrap_or(1.0) >= 2.5 {
                " [HIGH SWR!]"
            } else {
                ""
            };
            self.log(format!("TX meter: {pwr}  {swr}{warn}"));
        }
        self.qso.on_tx_slot_completed();
        if self.qso.stage == QsoStage::Completed && !self.qso.tx_enabled {
            self.queue.clear_active();
        }
        if let Some(QueueAction::HaltAndRotate { reason }) = self.queue.on_tx_turn_completed() {
            self.on_halt_and_rotate(reason);
        } else {
            self.try_queue_pick();
        }
    }

    fn on_halt_and_rotate(&mut self, reason: String) {
        self.log(format!("WATCHDOG: {reason} — halting TX, rotating"));
        self.halt_tx_now();
        self.qso.clear_dx();
        self.try_queue_pick();
    }

    fn halt_tx_now(&mut self) {
        self.qso.halt_tx();
        self.radio.send(RadioCommand::AbortTx);
        self.tx_in_progress = false;
    }

    fn try_queue_pick(&mut self) {
        let busy = self.is_busy();
        let picked = self.queue.try_pick_next(
            self.cur_band(),
            mode_name(self.mode),
            busy,
            Instant::now(),
        );
        if let Some(QueueAction::ReplyToCq { cq, reason, .. }) = picked {
            self.log(format!("QUEUE: replying to {} ({reason})", cq.call));
            self.start_reply(&cq);
        }
    }

    fn start_reply(&mut self, cq: &RecentCq) {
        self.qso
            .start_reply_to_cq(&cq.call, cq.grid.as_deref(), cq.snr, cq.df, cq.is_even);
    }

    /// Process one decoded slot: classify rows, feed queue + QSO sequencer, log QSOs.
    pub fn process_batch(&mut self, batch: DecodeBatch) {
        let band = freq_to_band(batch.dial_freq_hz);
        let mode_s = mode_name(batch.mode);
        let my = self.cfg.normalized_call();
        let now = Instant::now();
        let at_tail = self.decodes.is_empty() || self.decode_sel + 1 >= self.decodes.len();

        for d in &batch.decodes {
            let parsed = parse_ft8_message(&d.message);
            let mut kind = DecodeKind::Normal;
            let mut call = None;
            let mut grid = None;

            match &parsed {
                ParsedMessage::Cq { directive, call: c, grid: g } => {
                    call = Some(c.clone());
                    grid = g.clone();
                    kind = if self.is_queued(c) {
                        DecodeKind::QueuedMatch
                    } else if self.queue.was_worked_today(c, band) {
                        DecodeKind::WorkedBefore
                    } else {
                        DecodeKind::Cq
                    };
                    if *c != my {
                        self.queue.on_decode_cq(
                            c,
                            g.clone(),
                            directive.clone(),
                            d.message.clone(),
                            d.snr_db,
                            d.dt_seconds,
                            d.freq_hz,
                            band,
                            mode_s,
                            batch.is_even,
                            now,
                        );
                    }
                }
                ParsedMessage::Directed { to, from, payload } => {
                    call = Some(from.clone());
                    if let DirectedPayload::Grid(g) = payload {
                        grid = Some(g.clone());
                    }
                    if *to == my && *from != my {
                        kind = DecodeKind::DirectedToMe;
                        self.handle_directed_to_me(from, payload, d.snr_db, d.freq_hz, &batch, now);
                    } else if self.is_queued(from) {
                        kind = DecodeKind::QueuedMatch;
                    }
                }
                ParsedMessage::FreeText(_) => {}
            }

            self.decodes.push(DecodeRow {
                utc_hhmmss: hhmmss(batch.utc_sec),
                snr_db: d.snr_db,
                dt_s: d.dt_seconds,
                freq_hz: d.freq_hz,
                message: d.message.clone(),
                kind,
                is_even: batch.is_even,
                call,
                grid,
            });
        }
        self.trim_decodes(at_tail);
        self.try_queue_pick();
    }

    fn handle_directed_to_me(
        &mut self,
        from: &str,
        payload: &DirectedPayload,
        snr: i32,
        freq: f32,
        batch: &DecodeBatch,
        now: Instant,
    ) {
        let rec = self.qso.on_directed_to_me(
            from,
            payload,
            snr,
            freq,
            batch.is_even,
            batch.dial_freq_hz,
            batch.mode,
        );
        if self.qso.dx_call == from {
            self.queue.on_directed_to_me(from, now);
        }
        if let Some(rec) = rec {
            match append_adif_record(&self.cfg.adif, &rec) {
                Ok(()) => {}
                Err(e) => self.log(format!("ADIF write failed: {e}")),
            }
            self.queue.mark_worked(&rec.call, &rec.band, None);
            self.state_dirty = true;
            self.log(format!("QSO! {} {} {} logged", rec.call, rec.band, rec.mode));
        }
    }

    fn trim_decodes(&mut self, follow_tail: bool) {
        if self.decodes.len() > MAX_DECODES {
            let n = self.decodes.len() - MAX_DECODES;
            self.decodes.drain(..n);
            self.decode_sel = self.decode_sel.saturating_sub(n);
        }
        if follow_tail && !self.decodes.is_empty() {
            self.decode_sel = self.decodes.len() - 1;
        }
    }

    fn maybe_start_tx(&mut self, clock: SlotClock) {
        if !(self.qso.tx_enabled
            && !self.tx_in_progress
            && clock.is_even == self.qso.tx_even
            && clock.elapsed_s < TX_START_WINDOW_S
            && self.last_tx_slot_index != Some(clock.slot_index))
        {
            return;
        }
        let msg = self.qso.current_tx_message().to_string();
        match encode_tx_audio(&msg, self.qso.tx_freq_hz, self.mode, self.tx_gain) {
            Ok(samples) => {
                self.radio.send(RadioCommand::TransmitAudio {
                    samples,
                    sample_rate: ft8_queue_engine::NATIVE_SAMPLE_RATE,
                });
                self.last_tx_slot_index = Some(clock.slot_index);
                self.tx_in_progress = true;
                let at_tail = self.decodes.is_empty() || self.decode_sel + 1 >= self.decodes.len();
                self.decodes.push(DecodeRow {
                    utc_hhmmss: hhmmss(clock.slot_utc_sec),
                    snr_db: 0,
                    dt_s: 0.0,
                    freq_hz: self.qso.tx_freq_hz,
                    message: msg.clone(),
                    kind: DecodeKind::MyTx,
                    is_even: clock.is_even,
                    call: (!self.qso.dx_call.is_empty()).then(|| self.qso.dx_call.clone()),
                    grid: None,
                });
                self.trim_decodes(at_tail);
                self.log(format!("TX {} @ {:.0} Hz: {msg}", self.qso.active_tx.label(), self.qso.tx_freq_hz));
            }
            Err(e) => {
                self.log(format!("TX encode failed for '{msg}': {e}"));
                self.qso.halt_tx();
            }
        }
    }

    fn save_state(&mut self) {
        self.state_dirty = false;
        if let Err(e) = self.queue.save_state(&self.cfg.state_file) {
            self.log(format!("queue state save failed: {e}"));
        }
    }

    // ------------------------------------------------------------ selection

    fn pane_len(&self) -> usize {
        match self.focused {
            Pane::BandActivity => self.decodes.len(),
            Pane::Queue => self.queue.flat_entries().len(),
            Pane::RecentCqs => self.queue.sorted_recent_cqs(Instant::now()).len(),
            Pane::TxMessages => 6,
        }
    }

    fn clamp_selections(&mut self) {
        let max = |n: usize| n.saturating_sub(1);
        self.decode_sel = self.decode_sel.min(max(self.decodes.len()));
        self.queue_sel = self.queue_sel.min(max(self.queue.flat_entries().len()));
        self.cq_sel = self.cq_sel.min(max(self.queue.sorted_recent_cqs(Instant::now()).len()));
        self.tx_sel = self.tx_sel.min(5);
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.pane_len();
        if len == 0 {
            return;
        }
        let sel = match self.focused {
            Pane::BandActivity => &mut self.decode_sel,
            Pane::Queue => &mut self.queue_sel,
            Pane::RecentCqs => &mut self.cq_sel,
            Pane::TxMessages => &mut self.tx_sel,
        };
        *sel = (*sel as isize + delta).clamp(0, len as isize - 1) as usize;
    }

    fn selected_queue_call(&self) -> Option<(QueueKey, String)> {
        self.queue
            .flat_entries()
            .get(self.queue_sel)
            .map(|(k, e)| (k.clone(), e.call.clone()))
    }

    // ------------------------------------------------------------- key input

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        match self.modal.clone() {
            ModalState::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?')) {
                    self.modal = ModalState::None;
                }
            }
            ModalState::Command { input } => self.handle_command_key(key, input),
            ModalState::AddCall { call, note, band, mode, field_idx } => {
                self.handle_add_key(key, call, note, band, mode, field_idx)
            }
            ModalState::None => self.handle_normal_key(key),
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent, mut input: String) {
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Enter => {
                self.modal = ModalState::None;
                let res = self.apply_command(&input);
                self.log(format!(":{input} -> {res}"));
                self.status_msg = Some(res);
            }
            KeyCode::Backspace => {
                input.pop();
                self.modal = ModalState::Command { input };
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                input.push(c);
                self.modal = ModalState::Command { input };
            }
            _ => {}
        }
    }

    fn handle_add_key(
        &mut self,
        key: KeyEvent,
        mut call: String,
        mut note: String,
        mut band: String,
        mut mode: String,
        mut field_idx: usize,
    ) {
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                return;
            }
            KeyCode::Enter => {
                let res = self
                    .queue
                    .add(&call, note.trim(), QueueKey::new(&band, &mode));
                self.state_dirty = true;
                self.log(res.clone());
                self.status_msg = Some(res);
                self.modal = ModalState::None;
                return;
            }
            KeyCode::Tab => field_idx = (field_idx + 1) % 4,
            KeyCode::BackTab => field_idx = (field_idx + 3) % 4,
            KeyCode::Backspace => {
                match field_idx {
                    0 => call.pop(),
                    1 => note.pop(),
                    2 => band.pop(),
                    _ => mode.pop(),
                };
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => match field_idx {
                0 => call.push(c.to_ascii_uppercase()),
                1 => note.push(c),
                2 => band.push(c),
                _ => mode.push(c),
            },
            _ => {}
        }
        self.modal = ModalState::AddCall { call, note, band, mode, field_idx };
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit(),
            KeyCode::Tab => self.focused = self.focused.next(),
            KeyCode::BackTab => self.focused = self.focused.prev(),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Enter => self.on_enter(),
            KeyCode::Delete => self.remove_selected(),
            KeyCode::Esc => {
                self.halt_tx_now();
                self.queue.clear_active();
                self.status_msg = Some("TX halted".into());
            }
            KeyCode::Char(c) if !ctrl => self.handle_char(c),
            _ => {}
        }
    }

    fn handle_char(&mut self, c: char) {
        match c {
            'q' => self.quit(),
            'j' => self.move_selection(1),
            'k' => self.move_selection(-1),
            'd' => self.remove_selected(),
            '[' | 'K' => self.move_selected_entry(-1),
            ']' | 'J' => self.move_selected_entry(1),
            'a' => self.open_add_modal(),
            'A' => {
                self.queue.armed = !self.queue.armed;
                let s = if self.queue.armed { "ARMED" } else { "DISARMED" };
                self.log(format!("call queue {s}"));
                self.status_msg = Some(format!("queue {s}"));
            }
            'T' | ' ' => {
                if self.qso.tx_enabled {
                    self.halt_tx_now();
                } else {
                    self.qso.tx_enabled = true;
                }
                let s = if self.qso.tx_enabled { "TX enabled" } else { "TX disabled" };
                self.status_msg = Some(s.into());
            }
            'H' => {
                self.halt_tx_now();
                self.queue.clear_active();
                self.queue.armed = false;
                self.log("HALT: TX stopped, queue disarmed".into());
                self.status_msg = Some("HALT — queue disarmed".into());
            }
            'C' => {
                self.qso.start_cq(None);
                self.status_msg = Some("calling CQ".into());
            }
            'S' => self.skip_current(),
            'E' => {
                self.qso.tx_even = !self.qso.tx_even;
                self.status_msg = Some(format!("TX {} slots", if self.qso.tx_even { "even" } else { "odd" }));
            }
            'f' => {
                self.qso.hold_tx_freq = !self.qso.hold_tx_freq;
                self.status_msg = Some(format!("hold TX freq {}", if self.qso.hold_tx_freq { "ON" } else { "OFF" }));
            }
            'M' => {
                let m = match self.mode {
                    Mode::Ft8 => Mode::Ft4,
                    Mode::Ft4 => Mode::Ft8,
                };
                self.set_mode(m);
            }
            '<' => self.adjust_tx_freq(-FREQ_STEP_HZ),
            '>' => self.adjust_tx_freq(FREQ_STEP_HZ),
            '-' | '_' => self.adjust_radio_power(-5),
            '+' | '=' => self.adjust_radio_power(5),
            ':' => self.modal = ModalState::Command { input: String::new() },
            '?' => self.modal = ModalState::Help,
            _ => {}
        }
    }

    fn quit(&mut self) {
        self.halt_tx_now();
        self.should_quit = true;
    }

    fn adjust_tx_freq(&mut self, delta: f32) {
        self.qso.tx_freq_hz = (self.qso.tx_freq_hz + delta).clamp(200.0, 2800.0);
        self.status_msg = Some(format!("TX freq {:.0} Hz", self.qso.tx_freq_hz));
    }

    fn set_radio_power(&mut self, pct: u8) {
        let p = pct.min(100);
        self.radio_state.tx_drive_pct = Some(p);
        self.radio.send(RadioCommand::SetDrive(p));
        let msg = format!("radio power {p}%");
        self.log(msg.clone());
        self.status_msg = Some(msg);
    }

    fn adjust_radio_power(&mut self, delta: i16) {
        let cur = self.radio_state.tx_drive_pct.unwrap_or(25) as i16;
        let next = (cur + delta).clamp(0, 100) as u8;
        self.set_radio_power(next);
    }

    fn set_mode(&mut self, m: Mode) {
        self.mode = m;
        self.dsp.set_mode(m);
        self.qso.rebuild_messages();
        let band = self.cur_band();
        if let Some(f) = band_dial_freq(band, m) {
            self.radio_state.dial_freq_hz = f;
            self.radio.send(RadioCommand::SetFreq(f));
        }
        self.log(format!("mode -> {}", mode_name(m)));
        self.status_msg = Some(format!("mode {}", mode_name(m)));
    }

    fn skip_current(&mut self) {
        match self.queue.skip_active() {
            Some(c) => {
                self.log(format!("SKIP {c}"));
                self.status_msg = Some(format!("skipped {c}"));
            }
            None => self.status_msg = Some("no active queued station".into()),
        }
        self.halt_tx_now();
        self.qso.clear_dx();
        self.try_queue_pick();
    }

    fn remove_selected(&mut self) {
        if self.focused != Pane::Queue {
            return;
        }
        if let Some((k, call)) = self.selected_queue_call() {
            let r = self.queue.remove(&call, Some(k));
            self.state_dirty = true;
            self.status_msg = Some(r);
        }
    }

    fn move_selected_entry(&mut self, delta: isize) {
        if self.focused != Pane::Queue {
            return;
        }
        if let Some((k, call)) = self.selected_queue_call() {
            let r = self.queue.move_entry(&call, delta, Some(k));
            self.state_dirty = true;
            self.status_msg = Some(r);
            let len = self.queue.flat_entries().len();
            if len > 0 {
                self.queue_sel = (self.queue_sel as isize + delta).clamp(0, len as isize - 1) as usize;
            }
        }
    }

    fn open_add_modal(&mut self) {
        let call = match self.focused {
            Pane::BandActivity => self.decodes.get(self.decode_sel).and_then(|r| r.call.clone()),
            Pane::RecentCqs => self
                .queue
                .sorted_recent_cqs(Instant::now())
                .get(self.cq_sel)
                .map(|c| c.call.clone()),
            Pane::Queue => self.selected_queue_call().map(|(_, c)| c),
            Pane::TxMessages => None,
        }
        .unwrap_or_default();
        self.modal = ModalState::AddCall {
            call,
            note: String::new(),
            band: String::new(),
            mode: String::new(),
            field_idx: 0,
        };
    }

    fn on_enter(&mut self) {
        match self.focused {
            Pane::BandActivity => {
                let Some(row) = self.decodes.get(self.decode_sel).cloned() else { return };
                if row.kind == DecodeKind::MyTx {
                    return;
                }
                let Some(call) = row.call.clone() else {
                    self.status_msg = Some("no callsign in selected message".into());
                    return;
                };
                self.call_station(&call, row.grid.as_deref(), row.snr_db, row.freq_hz, row.is_even);
            }
            Pane::RecentCqs => {
                let cqs = self.queue.sorted_recent_cqs(Instant::now());
                if let Some(cq) = cqs.get(self.cq_sel) {
                    self.call_station(&cq.call, cq.grid.as_deref(), cq.snr, cq.df, cq.is_even);
                }
            }
            Pane::Queue => {
                let Some((_, call)) = self.selected_queue_call() else { return };
                match self.queue.recent_cqs.get(&call).cloned() {
                    Some(cq) => self.call_station(&cq.call, cq.grid.as_deref(), cq.snr, cq.df, cq.is_even),
                    None => self.status_msg = Some(format!("{call} not heard yet")),
                }
            }
            Pane::TxMessages => {
                self.qso.active_tx = TxSlot::ALL[self.tx_sel.min(5)];
                self.status_msg = Some(format!("TX slot {}", self.qso.active_tx.label()));
            }
        }
    }

    fn call_station(&mut self, call: &str, grid: Option<&str>, snr: i32, freq: f32, was_even: bool) {
        self.qso.start_reply_to_cq(call, grid, snr, freq, was_even);
        self.log(format!("calling {call}"));
        self.status_msg = Some(format!("calling {call}"));
    }

    // ------------------------------------------------------------- commands

    pub fn apply_command(&mut self, line: &str) -> String {
        let line = line.trim().trim_start_matches(':').trim();
        let toks: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = toks.first() else {
            return "empty command".into();
        };
        let args = &toks[1..];
        let cmd = cmd.to_ascii_lowercase();

        match cmd.as_str() {
            "add" => {
                let Some(&call) = args.first() else { return "usage: add CALL [--band B] [--mode M] [note]".into() };
                let (mut band, mut mode) = (String::new(), String::new());
                let mut note: Vec<&str> = Vec::new();
                let mut i = 1;
                while i < args.len() {
                    match args[i] {
                        "--band" if i + 1 < args.len() => {
                            band = args[i + 1].to_string();
                            i += 2;
                        }
                        "--mode" if i + 1 < args.len() => {
                            mode = args[i + 1].to_string();
                            i += 2;
                        }
                        t => {
                            note.push(t);
                            i += 1;
                        }
                    }
                }
                self.state_dirty = true;
                self.queue.add(call, &note.join(" "), QueueKey::new(&band, &mode))
            }
            "del" | "rm" | "remove" => match args.first() {
                Some(c) => {
                    self.state_dirty = true;
                    self.queue.remove(c, None)
                }
                None => "usage: del CALL".into(),
            },
            "up" | "down" => match args.first() {
                Some(c) => {
                    self.state_dirty = true;
                    self.queue.move_entry(c, if cmd == "up" { -1 } else { 1 }, None)
                }
                None => format!("usage: {cmd} CALL"),
            },
            "clear" => {
                self.state_dirty = true;
                match args.first() {
                    Some(a) => {
                        let (b, m) = a.split_once('/').unwrap_or((a, "ANY"));
                        self.queue.clear(Some(QueueKey::new(b, m)))
                    }
                    None => self.queue.clear(None),
                }
            }
            "lever" => match args.first() {
                Some(d) => {
                    let w = match args.get(1) {
                        Some(w) => match w.parse::<i32>() {
                            Ok(w) => w,
                            Err(_) => return format!("bad weight '{w}'"),
                        },
                        None => 100,
                    };
                    self.state_dirty = true;
                    self.queue.set_lever(d, w)
                }
                None => "usage: lever DIR [WEIGHT]".into(),
            },
            "unlever" => match args.first() {
                Some(d) => {
                    self.state_dirty = true;
                    self.queue.remove_lever(d)
                }
                None => "usage: unlever DIR".into(),
            },
            "arm" => {
                self.queue.armed = true;
                "queue ARMED".into()
            }
            "disarm" => {
                self.queue.armed = false;
                "queue DISARMED".into()
            }
            "halt" => {
                self.halt_tx_now();
                self.queue.clear_active();
                "TX halted".into()
            }
            "skip" => {
                self.skip_current();
                self.status_msg.take().unwrap_or_else(|| "skipped".into())
            }
            "cq" => {
                self.qso.start_cq(args.first().map(|s| s.to_string()));
                match args.first() {
                    Some(d) => format!("calling CQ {}", d.to_ascii_uppercase()),
                    None => "calling CQ".into(),
                }
            }
            "freq" => {
                let Some(v) = args.first().and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0) else {
                    return "usage: freq <Hz|kHz|MHz>".into();
                };
                let hz = if v < 1_000.0 {
                    v * 1e6
                } else if v < 1e6 {
                    v * 1e3
                } else {
                    v
                }
                .round() as u64;
                self.radio_state.dial_freq_hz = hz;
                self.radio.send(RadioCommand::SetFreq(hz));
                format!("dial {hz} Hz ({})", freq_to_band(hz))
            }
            "band" => {
                let Some(b) = args.first() else { return "usage: band <20m|40m|...>".into() };
                match band_dial_freq(b, self.mode) {
                    Some(f) if canon_band(b) != "ANY" => {
                        self.radio_state.dial_freq_hz = f;
                        self.radio.send(RadioCommand::SetFreq(f));
                        format!("band {} @ {f} Hz", canon_band(b))
                    }
                    _ => format!("unknown band '{b}'"),
                }
            }
            "mode" => match args.first().and_then(|s| parse_digital_mode(s)) {
                Some(m) => {
                    self.set_mode(m);
                    format!("mode {}", mode_name(m))
                }
                None => "usage: mode <ft8|ft4>".into(),
            },
            "tx-freq" | "rx-freq" => match args.first().and_then(|s| s.parse::<f32>().ok()) {
                Some(f) if (200.0..=2800.0).contains(&f) => {
                    if cmd == "tx-freq" {
                        self.qso.tx_freq_hz = f;
                    } else {
                        self.qso.rx_freq_hz = f;
                    }
                    format!("{cmd} {f:.0} Hz")
                }
                _ => format!("usage: {cmd} <200..2800>"),
            },
            "tx-turns" => match args.first().and_then(|s| s.parse::<u32>().ok()) {
                Some(n) => {
                    self.queue.tx_turn_limit = n;
                    format!("tx-turns {n}")
                }
                None => "usage: tx-turns <N>".into(),
            },
            "silence-timeout" => match args.first().and_then(|s| s.parse::<u64>().ok()) {
                Some(n) => {
                    self.queue.silence_timeout_s = n;
                    format!("silence-timeout {n}s")
                }
                None => "usage: silence-timeout <S>".into(),
            },
            "cq-ttl" => match args.first().and_then(|s| s.parse::<u64>().ok()) {
                Some(n) => {
                    self.queue.cq_ttl_s = n;
                    format!("cq-ttl {n}s")
                }
                None => "usage: cq-ttl <S>".into(),
            },
            "tx-gain" => match args.first().and_then(|s| s.parse::<f32>().ok()) {
                Some(g) if (0.05..=1.0).contains(&g) => {
                    self.tx_gain = g;
                    format!("tx-gain {g:.2}")
                }
                _ => "usage: tx-gain <0.05..1.0>".into(),
            },
            "power" | "drive" | "pwr" => match args.first() {
                None => {
                    let drv = self
                        .radio_state
                        .tx_drive_pct
                        .map(|p| format!("{p}%"))
                        .unwrap_or_else(|| "unknown".into());
                    let out = self
                        .radio_state
                        .tx_power_w
                        .map(|w| format!("{w:.1}W"))
                        .unwrap_or_else(|| "--".into());
                    let swr = self
                        .radio_state
                        .tx_swr
                        .map(|s| format!("{s:.2}:1"))
                        .unwrap_or_else(|| "--".into());
                    format!("power drive={drv} out={out} swr={swr}")
                }
                Some(raw) => {
                    let clean = raw.trim_end_matches('%');
                    match clean.parse::<u8>() {
                        Ok(p) if p <= 100 => {
                            self.set_radio_power(p);
                            format!("radio power {p}%")
                        }
                        _ => format!("usage: {cmd} <0..100>"),
                    }
                }
            },
            "quit" | "exit" => {
                self.quit();
                "bye".into()
            }
            other => format!("unknown command '{other}' (press ? for help)"),
        }
    }

    // ------------------------------------------------------------- snapshot

    pub fn snapshot(&self) -> UiSnapshot {
        let q = &self.qso;
        UiSnapshot {
            my_call: self.cfg.normalized_call(),
            my_grid: self.cfg.normalized_grid(),
            digital_mode: self.mode,
            radio: self.radio_state.clone(),
            clock: SlotClock::now(self.mode),
            rx_rms_db: self.dsp.rx_rms_db,
            waterfall: self.dsp.waterfall.iter().cloned().collect(),
            spectrum: self.dsp.spectrum.clone(),
            dx_call: q.dx_call.clone(),
            dx_grid: q.dx_grid.clone(),
            rst_sent: q.rst_sent,
            rst_rcvd: q.rst_rcvd,
            stage: q.stage,
            active_tx: q.active_tx,
            tx_messages: q.tx_messages.clone(),
            tx_enabled: q.tx_enabled,
            tx_even: q.tx_even,
            tx_freq_hz: q.tx_freq_hz,
            rx_freq_hz: q.rx_freq_hz,
            hold_tx_freq: q.hold_tx_freq,
            auto_seq: q.auto_seq,
            tx_gain: self.tx_gain,
            armed: self.queue.armed,
            active_queue_call: self.queue.active_call.clone(),
            active_tx_turns: self.queue.active_tx_turns,
            tx_turn_limit: self.queue.tx_turn_limit,
            silence_timeout_s: self.queue.silence_timeout_s,
            queue_entries: self.queue.flat_entries(),
            levers: self.queue.levers.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            recent_cqs: self.queue.sorted_recent_cqs(Instant::now()),
            decodes: self.decodes.clone(),
            event_log: self.event_log.clone(),
            focused: self.focused,
            decode_sel: self.decode_sel,
            queue_sel: self.queue_sel,
            cq_sel: self.cq_sel,
            tx_sel: self.tx_sel,
            modal: self.modal.clone(),
            status_msg: self.status_msg.clone(),
        }
    }

    /// Persist state and stop the radio worker cleanly.
    pub fn shutdown(mut self) {
        self.halt_tx_now();
        self.save_state();
        self.radio.shutdown();
    }
}
