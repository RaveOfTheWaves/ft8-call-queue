//! FT8 Call Queue engine (feature parity with `ft8-call-queue`):
//! - Per-band / per-mode queues (`20M/FT8`, `40M/FT8`, `ANY/ANY` wildcards)
//! - CQ priority levers (weighted directives e.g. DX=50, POTA=30)
//! - Recent CQs tracking with TTL & once-per-UTC-day worked-before dedupe
//! - Arm/Disarm auto-reply, Callback mode, TX-turn watchdog, Silence watchdog, Skip cooldown
//! - JSON state persistence

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::band::{canon_band, canon_mode};

pub const PRIORITY_FRESH_S: u64 = 45;
pub const SKIP_IGNORE_S: u64 = 45;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct QueueKey {
    pub band: String,
    pub mode: String,
}

impl QueueKey {
    pub fn new(band: &str, mode: &str) -> Self {
        Self {
            band: canon_band(band),
            mode: canon_mode(mode),
        }
    }

    pub fn any() -> Self {
        Self {
            band: "ANY".to_string(),
            mode: "ANY".to_string(),
        }
    }

    pub fn label(&self) -> String {
        format!("{}/{}", self.band, self.mode)
    }

    /// True if a stored queue key matches the currently-tuned `(band, mode)`.
    pub fn matches(&self, cur_band: &str, cur_mode: &str) -> bool {
        let band_ok = self.band == "ANY" || self.band == cur_band;
        let mode_ok = self.mode == "ANY" || self.mode == cur_mode;
        band_ok && mode_ok
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub call: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub attempts: u32,
}

#[derive(Debug, Clone)]
pub struct RecentCq {
    pub call: String,
    pub grid: Option<String>,
    pub directive: Option<String>,
    pub message: String,
    pub snr: i32,
    pub dt: f32,
    pub df: f32,
    pub band: String,
    pub mode: String,
    pub is_even: bool,
    pub last_seen: Instant,
    pub worked_today: bool,
}

/// Action recommended by the CallQueue to the App controller.
#[derive(Debug, Clone)]
pub enum QueueAction {
    /// Reply to a CQ (queued station or matching lever).
    ReplyToCq {
        cq: RecentCq,
        reason: String,
        key: Option<QueueKey>,
    },
    /// Halt current TX and optionally advance to next queued CQ.
    HaltAndRotate { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedState {
    version: u32,
    queues: BTreeMap<String, Vec<QueueEntry>>,
    levers: BTreeMap<String, i32>,
    worked_days: Vec<(String, String, String)>,
}

pub struct CallQueue {
    pub queues: BTreeMap<QueueKey, Vec<QueueEntry>>,
    pub levers: BTreeMap<String, i32>,
    pub recent_cqs: HashMap<String, RecentCq>,
    /// Worked-before today set: `(CALL, BAND, YYYY-MM-DD)`.
    pub worked_days: HashSet<(String, String, String)>,
    pub watch_bands: HashSet<String>,
    pub watch_modes: HashSet<String>,
    pub call_b4: bool,

    pub armed: bool,
    pub tx_turn_limit: u32,
    pub silence_timeout_s: u64,
    pub cq_ttl_s: u64,

    // Active hunt tracking
    pub active_call: Option<String>,
    pub active_key: Option<QueueKey>,
    pub active_tx_turns: u32,
    pub active_last_heard: Option<Instant>,
    pub active_heard_reply: bool,
    pub active_is_callback: bool,

    // Skip cooldown
    skip_ignore_dx: Option<String>,
    skip_ignore_until: Option<Instant>,
}

impl CallQueue {
    pub fn new(
        tx_turn_limit: u32,
        silence_timeout_s: u64,
        cq_ttl_s: u64,
        call_b4: bool,
        armed: bool,
    ) -> Self {
        Self {
            queues: BTreeMap::new(),
            levers: BTreeMap::new(),
            recent_cqs: HashMap::new(),
            worked_days: HashSet::new(),
            watch_bands: HashSet::new(),
            watch_modes: HashSet::new(),
            call_b4,
            armed,
            tx_turn_limit,
            silence_timeout_s,
            cq_ttl_s,
            active_call: None,
            active_key: None,
            active_tx_turns: 0,
            active_last_heard: None,
            active_heard_reply: false,
            active_is_callback: false,
            skip_ignore_dx: None,
            skip_ignore_until: None,
        }
    }

    pub fn set_watch_bands(&mut self, csv: Option<&str>) {
        self.watch_bands.clear();
        if let Some(s) = csv {
            for part in s.split(',') {
                let b = canon_band(part);
                if b != "ANY" {
                    self.watch_bands.insert(b);
                }
            }
        }
    }

    pub fn set_watch_modes(&mut self, csv: Option<&str>) {
        self.watch_modes.clear();
        if let Some(s) = csv {
            for part in s.split(',') {
                let m = canon_mode(part);
                if m != "ANY" {
                    self.watch_modes.insert(m);
                }
            }
        }
    }

    pub fn today_utc() -> String {
        Utc::now().format("%Y-%m-%d").to_string()
    }

    pub fn mark_worked(&mut self, call: &str, band: &str, day: Option<&str>) {
        let c = call.trim().to_ascii_uppercase();
        let b = canon_band(band);
        let d = day
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(Self::today_utc);
        self.worked_days.insert((c.clone(), b.clone(), d));
        if let Some(cq) = self.recent_cqs.get_mut(&c) {
            if cq.band == b {
                cq.worked_today = true;
            }
        }
        // Remove worked station from matching queue(s)
        for (k, list) in self.queues.iter_mut() {
            if k.band == "ANY" || k.band == b {
                list.retain(|e| e.call != c);
            }
        }
        self.queues.retain(|_, v| !v.is_empty());
        if self.active_call.as_deref() == Some(c.as_str()) {
            self.clear_active();
        }
    }

    pub fn was_worked_today(&self, call: &str, band: &str) -> bool {
        let c = call.trim().to_ascii_uppercase();
        let b = canon_band(band);
        let today = Self::today_utc();
        self.worked_days.contains(&(c, b, today))
    }

    pub fn add(&mut self, call: &str, note: &str, key: QueueKey) -> String {
        let c = call.trim().to_ascii_uppercase();
        if c.is_empty() {
            return "callsign required".into();
        }
        let list = self.queues.entry(key.clone()).or_default();
        if let Some(existing) = list.iter_mut().find(|e| e.call == c) {
            if !note.is_empty() {
                existing.note = note.to_string();
            }
            return format!("{c} already in {}", key.label());
        }
        list.push(QueueEntry {
            call: c.clone(),
            note: note.to_string(),
            attempts: 0,
        });
        if note.is_empty() {
            format!("queued {c} on {}", key.label())
        } else {
            format!("queued {c} on {} ({note})", key.label())
        }
    }

    pub fn remove(&mut self, call: &str, key: Option<QueueKey>) -> String {
        let c = call.trim().to_ascii_uppercase();
        let mut removed = 0usize;
        match key {
            Some(k) => {
                if let Some(list) = self.queues.get_mut(&k) {
                    let before = list.len();
                    list.retain(|e| e.call != c);
                    removed += before - list.len();
                }
            }
            None => {
                for list in self.queues.values_mut() {
                    let before = list.len();
                    list.retain(|e| e.call != c);
                    removed += before - list.len();
                }
            }
        }
        self.queues.retain(|_, v| !v.is_empty());
        if removed > 0 {
            if self.active_call.as_deref() == Some(c.as_str()) {
                self.clear_active();
            }
            format!("removed {c} ({removed})")
        } else {
            format!("{c} not found in queue")
        }
    }

    pub fn move_entry(&mut self, call: &str, delta: isize, key: Option<QueueKey>) -> String {
        let c = call.trim().to_ascii_uppercase();
        let keys: Vec<QueueKey> = match key {
            Some(k) => vec![k],
            None => self.queues.keys().cloned().collect(),
        };
        for k in keys {
            if let Some(list) = self.queues.get_mut(&k) {
                if let Some(idx) = list.iter().position(|e| e.call == c) {
                    let target = (idx as isize + delta).clamp(0, (list.len() - 1) as isize) as usize;
                    if target != idx {
                        let item = list.remove(idx);
                        list.insert(target, item);
                        return format!("moved {c} to #{} on {}", target + 1, k.label());
                    }
                    return format!("{c} already at edge on {}", k.label());
                }
            }
        }
        format!("{c} not found in queue")
    }

    pub fn clear(&mut self, key: Option<QueueKey>) -> String {
        match key {
            Some(k) => {
                let n = self.queues.remove(&k).map(|v| v.len()).unwrap_or(0);
                if self.active_key.as_ref() == Some(&k) {
                    self.clear_active();
                }
                format!("cleared {n} from {}", k.label())
            }
            None => {
                let n: usize = self.queues.values().map(|v| v.len()).sum();
                self.queues.clear();
                self.clear_active();
                format!("cleared {n}")
            }
        }
    }

    pub fn set_lever(&mut self, directive: &str, weight: i32) -> String {
        let d = directive.trim().to_ascii_uppercase();
        if d.is_empty() {
            return "directive required".into();
        }
        self.levers.insert(d.clone(), weight);
        format!("CQ lever {d}={weight}")
    }

    pub fn remove_lever(&mut self, directive: &str) -> String {
        let d = directive.trim().to_ascii_uppercase();
        if self.levers.remove(&d).is_some() {
            format!("CQ lever removed {d}")
        } else {
            format!("no lever {d}")
        }
    }

    pub fn clear_active(&mut self) {
        self.active_call = None;
        self.active_key = None;
        self.active_tx_turns = 0;
        self.active_last_heard = None;
        self.active_heard_reply = false;
        self.active_is_callback = false;
    }

    /// Flat list of `(QueueKey, QueueEntry)` for TUI display & selection.
    pub fn flat_entries(&self) -> Vec<(QueueKey, QueueEntry)> {
        let mut out = Vec::new();
        for (k, list) in &self.queues {
            for e in list {
                out.push((k.clone(), e.clone()));
            }
        }
        out
    }

    /// Sorted recent CQs (newest first, pruned by TTL).
    pub fn sorted_recent_cqs(&self, now: Instant) -> Vec<RecentCq> {
        let mut v: Vec<RecentCq> = self
            .recent_cqs
            .values()
            .filter(|cq| {
                self.cq_ttl_s == 0
                    || now.saturating_duration_since(cq.last_seen).as_secs() <= self.cq_ttl_s
            })
            .cloned()
            .collect();
        v.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        v
    }

    pub fn prune_expired_cqs(&mut self, now: Instant) {
        if self.cq_ttl_s == 0 {
            return;
        }
        let ttl = Duration::from_secs(self.cq_ttl_s);
        self.recent_cqs
            .retain(|_, cq| now.saturating_duration_since(cq.last_seen) <= ttl);
    }

    /// Record a decoded CQ and refresh `active_last_heard` if it's our active target.
    #[allow(clippy::too_many_arguments)]
    pub fn on_decode_cq(
        &mut self,
        call: &str,
        grid: Option<String>,
        directive: Option<String>,
        message: String,
        snr: i32,
        dt: f32,
        df: f32,
        band: &str,
        mode: &str,
        is_even: bool,
        now: Instant,
    ) {
        let c = call.to_ascii_uppercase();
        let b = canon_band(band);
        let m = canon_mode(mode);
        let worked_today = self.was_worked_today(&c, &b);

        if self.active_call.as_deref() == Some(c.as_str()) {
            self.active_last_heard = Some(now);
        }

        self.recent_cqs.insert(
            c.clone(),
            RecentCq {
                call: c,
                grid,
                directive,
                message,
                snr,
                dt,
                df,
                band: b,
                mode: m,
                is_even,
                last_seen: now,
                worked_today,
            },
        );
    }

    /// Notify queue that a station sent a message directed to us (callback / reply).
    pub fn on_directed_to_me(&mut self, from: &str, now: Instant) {
        let f = from.to_ascii_uppercase();
        if self.active_call.as_deref() == Some(f.as_str()) {
            self.active_heard_reply = true;
            self.active_last_heard = Some(now);
        } else {
            // Callback pickup!
            self.active_call = Some(f);
            self.active_key = None;
            self.active_tx_turns = 0;
            self.active_last_heard = Some(now);
            self.active_heard_reply = true;
            self.active_is_callback = true;
        }
    }

    /// Score a candidate CQ against matching queues & levers.
    /// Lever score = 1_000_000 + weight; Queue score = 100_000 - index.
    pub fn score_cq(
        &self,
        cq: &RecentCq,
        cur_band: &str,
        cur_mode: &str,
    ) -> Option<(i64, String, Option<QueueKey>)> {
        // Watch filters
        if !self.watch_bands.is_empty() && !self.watch_bands.contains(cur_band) {
            return None;
        }
        if !self.watch_modes.is_empty() && !self.watch_modes.contains(cur_mode) {
            return None;
        }
        // Only match CQs heard on current band/mode
        if cq.band != cur_band || cq.mode != cur_mode {
            return None;
        }
        // B4 check
        if !self.call_b4 && cq.worked_today {
            return None;
        }
        // Skip cooldown check
        if let (Some(ref skip_call), Some(until)) = (&self.skip_ignore_dx, self.skip_ignore_until) {
            if skip_call == &cq.call && Instant::now() < until {
                return None;
            }
        }

        let mut best: Option<(i64, String, Option<QueueKey>)> = None;

        // 1. Check CQ directive levers
        if let Some(ref dir) = cq.directive {
            if let Some(&weight) = self.levers.get(dir) {
                let score = 1_000_000i64 + weight as i64;
                best = Some((score, format!("lever {dir}={weight}"), None));
            }
        }

        // 2. Check per-band/mode queues (exact + wildcard)
        for (k, list) in &self.queues {
            if !k.matches(cur_band, cur_mode) {
                continue;
            }
            if let Some(idx) = list.iter().position(|e| e.call == cq.call) {
                let score = 100_000i64 - idx as i64;
                if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                    best = Some((
                        score,
                        format!("queue #{} on {}", idx + 1, k.label()),
                        Some(k.clone()),
                    ));
                }
            }
        }

        best
    }

    /// If armed and not busy, pick the highest-priority fresh CQ to auto-reply to.
    pub fn try_pick_next(
        &mut self,
        cur_band: &str,
        cur_mode: &str,
        is_busy: bool,
        now: Instant,
    ) -> Option<QueueAction> {
        if !self.armed || is_busy {
            return None;
        }
        self.prune_expired_cqs(now);

        let b = canon_band(cur_band);
        let m = canon_mode(cur_mode);
        let fresh = Duration::from_secs(PRIORITY_FRESH_S);

        let mut best: Option<(i64, RecentCq, String, Option<QueueKey>)> = None;
        for cq in self.recent_cqs.values() {
            if now.saturating_duration_since(cq.last_seen) > fresh {
                continue;
            }
            if let Some((score, reason, key)) = self.score_cq(cq, &b, &m) {
                if best.as_ref().map(|x| score > x.0).unwrap_or(true) {
                    best = Some((score, cq.clone(), reason, key));
                }
            }
        }

        let (_, cq, reason, key) = best?;
        // Increment attempt count if from queue
        if let Some(ref k) = key {
            if let Some(list) = self.queues.get_mut(k) {
                if let Some(entry) = list.iter_mut().find(|e| e.call == cq.call) {
                    entry.attempts += 1;
                }
            }
        }

        self.active_call = Some(cq.call.clone());
        self.active_key = key.clone();
        self.active_tx_turns = 0;
        self.active_last_heard = Some(cq.last_seen);
        self.active_heard_reply = false;
        self.active_is_callback = false;

        Some(QueueAction::ReplyToCq { cq, reason, key })
    }

    /// Called after each TX cycle completes; enforces TX-turn watchdog (exempt for callbacks/replied).
    pub fn on_tx_turn_completed(&mut self) -> Option<QueueAction> {
        let active = self.active_call.clone()?;
        if self.active_is_callback || self.active_heard_reply {
            return None;
        }
        self.active_tx_turns += 1;
        if self.tx_turn_limit > 0 && self.active_tx_turns >= self.tx_turn_limit {
            let turns = self.active_tx_turns;
            self.set_skip_cooldown(&active);
            self.clear_active();
            return Some(QueueAction::HaltAndRotate {
                reason: format!("{active}: TX-turn watchdog ({turns} turns)"),
            });
        }
        None
    }

    /// Silence watchdog (hunt rotation hardening): drops active if unheard for `silence_timeout_s`.
    pub fn check_silence_watchdog(
        &mut self,
        transmitting: bool,
        now: Instant,
    ) -> Option<QueueAction> {
        if transmitting || self.silence_timeout_s == 0 {
            return None;
        }
        if self.active_heard_reply || self.active_is_callback {
            return None;
        }
        let active = self.active_call.clone()?;
        let last = self.active_last_heard?;
        if now.saturating_duration_since(last).as_secs() >= self.silence_timeout_s {
            self.set_skip_cooldown(&active);
            self.clear_active();
            return Some(QueueAction::HaltAndRotate {
                reason: format!("{active}: silence watchdog ({}s)", self.silence_timeout_s),
            });
        }
        None
    }

    /// Skip current active station and set cooldown so we don't immediately re-pick them.
    pub fn skip_active(&mut self) -> Option<String> {
        let active = self.active_call.clone()?;
        self.set_skip_cooldown(&active);
        self.clear_active();
        Some(active)
    }

    fn set_skip_cooldown(&mut self, call: &str) {
        self.skip_ignore_dx = Some(call.to_ascii_uppercase());
        self.skip_ignore_until = Some(Instant::now() + Duration::from_secs(SKIP_IGNORE_S));
    }

    pub fn save_state(&self, path: &Path) -> std::io::Result<()> {
        let mut qmap = BTreeMap::new();
        for (k, v) in &self.queues {
            qmap.insert(k.label(), v.clone());
        }
        let data = PersistedState {
            version: 5,
            queues: qmap,
            levers: self.levers.clone(),
            worked_days: self.worked_days.iter().cloned().collect(),
        };
        let json = serde_json::to_string_pretty(&data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(path, json)
    }

    pub fn load_state(&mut self, path: &Path) -> std::io::Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let raw = fs::read_to_string(path)?;
        let data: PersistedState = serde_json::from_str(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut count = 0usize;
        for (kstr, entries) in data.queues {
            let (b, m) = kstr.split_once('/').unwrap_or(("ANY", "ANY"));
            let key = QueueKey::new(b, m);
            count += entries.len();
            self.queues.insert(key, entries);
        }
        self.levers = data.levers;
        for wd in data.worked_days {
            self.worked_days.insert(wd);
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn queue_priority_levers_and_persistence() {
        let mut q = CallQueue::new(3, 90, 600, false, true);
        q.add("K1ABC", "rare", QueueKey::new("20m", "ft8"));
        q.add("W1AW", "", QueueKey::any());
        q.set_lever("DX", 50);

        let now = Instant::now();
        q.on_decode_cq(
            "K1ABC",
            Some("FN42".into()),
            None,
            "CQ K1ABC FN42".into(),
            -8,
            0.1,
            1200.0,
            "20M",
            "FT8",
            true,
            now,
        );
        q.on_decode_cq(
            "JA1XYZ",
            Some("PM95".into()),
            Some("DX".into()),
            "CQ DX JA1XYZ PM95".into(),
            -12,
            0.2,
            1500.0,
            "20M",
            "FT8",
            true,
            now,
        );

        // Lever DX=50 should outrank K1ABC in queue
        let act = q.try_pick_next("20M", "FT8", false, now).unwrap();
        match act {
            QueueAction::ReplyToCq { cq, .. } => assert_eq!(cq.call, "JA1XYZ"),
            _ => panic!("expected ReplyToCq"),
        }

        // Skip JA1XYZ -> next pick should be K1ABC
        q.skip_active();
        let act2 = q.try_pick_next("20M", "FT8", false, now).unwrap();
        match act2 {
            QueueAction::ReplyToCq { cq, .. } => assert_eq!(cq.call, "K1ABC"),
            _ => panic!("expected ReplyToCq"),
        }

        // Persist & restore
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        q.save_state(&path).unwrap();
        let mut q2 = CallQueue::new(3, 90, 600, false, false);
        let n = q2.load_state(&path).unwrap();
        assert_eq!(n, 2);
        assert_eq!(q2.levers.get("DX"), Some(&50));
    }

    #[test]
    fn tx_turn_and_silence_watchdogs() {
        let mut q = CallQueue::new(2, 60, 600, false, true);
        q.add("K1ABC", "", QueueKey::any());
        let now = Instant::now();
        q.on_decode_cq(
            "K1ABC",
            None,
            None,
            "CQ K1ABC".into(),
            -5,
            0.0,
            1000.0,
            "20M",
            "FT8",
            true,
            now,
        );
        let _ = q.try_pick_next("20M", "FT8", false, now).unwrap();
        assert!(q.on_tx_turn_completed().is_none());
        // 2nd turn hits limit
        assert!(matches!(
            q.on_tx_turn_completed(),
            Some(QueueAction::HaltAndRotate { .. })
        ));
    }
}
