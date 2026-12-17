use std::time::{Duration, Instant};

use clap::Parser;
use ft8_queue_engine::{Decode, Mode};
use ft8_tui::app::App;
use ft8_tui::config::Config;
use ft8_tui::dsp::DecodeBatch;
use ft8_tui::qso::QsoStage;
use ft8_tui::queue::QueueKey;
use ft8_tui::view::DecodeKind;
use tempfile::TempDir;

fn make_app(dir: &TempDir, extra: &[&str]) -> App {
    let state = dir.path().join("state.json");
    let adif = dir.path().join("log.adi");
    let mut args = vec![
        "ft8-tui",
        "--radio",
        "sim",
        "--call",
        "N0CALL",
        "--grid",
        "FN31",
        "--freq",
        "14074000",
        "--state-file",
        state.to_str().unwrap(),
        "--adif",
        adif.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    App::new(Config::parse_from(args))
}

fn batch(msgs: &[(&str, i32, f32)], is_even: bool) -> DecodeBatch {
    DecodeBatch {
        utc_sec: 45,
        is_even,
        mode: Mode::Ft8,
        dial_freq_hz: 14_074_000,
        decodes: msgs
            .iter()
            .map(|(m, snr, f)| Decode {
                snr_db: *snr,
                dt_seconds: 0.1,
                freq_hz: *f,
                message: m.to_string(),
                ap_type: 0,
            })
            .collect(),
    }
}

#[test]
fn command_queue_add_del_up_down() {
    let dir = TempDir::new().unwrap();
    let mut app = make_app(&dir, &[]);
    assert!(app.apply_command("add K1ABC --band 20m --mode ft8 rare one").contains("K1ABC"));
    app.apply_command("add W1AW");
    app.apply_command("add JA1XYZ --band 20m --mode ft8");

    let key = QueueKey::new("20m", "ft8");
    let list = &app.queue.queues[&key];
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].call, "K1ABC");
    assert_eq!(list[0].note, "rare one");
    assert!(app.queue.queues.contains_key(&QueueKey::any()));

    app.apply_command("down K1ABC");
    assert_eq!(app.queue.queues[&key][1].call, "K1ABC");
    app.apply_command("up K1ABC");
    assert_eq!(app.queue.queues[&key][0].call, "K1ABC");

    assert!(app.apply_command("del K1ABC").contains("removed"));
    assert!(app.apply_command("rm NOBODY").contains("not found"));
    assert!(app.apply_command("clear 20m/ft8").contains("cleared"));
    assert!(!app.queue.queues.contains_key(&key));
    assert!(app.apply_command("clear").contains("cleared"));
    assert!(app.queue.queues.is_empty());
    app.shutdown();
}

#[test]
fn command_settings() {
    let dir = TempDir::new().unwrap();
    let mut app = make_app(&dir, &[]);

    app.apply_command("lever DX 75");
    assert_eq!(app.queue.levers.get("DX"), Some(&75));
    app.apply_command("unlever dx");
    assert!(app.queue.levers.is_empty());

    app.apply_command("arm");
    assert!(app.queue.armed);
    app.apply_command("disarm");
    assert!(!app.queue.armed);

    app.apply_command("band 40m");
    assert_eq!(app.radio_state.dial_freq_hz, 7_074_000);
    assert!(app.apply_command("band 99m").contains("unknown"));
    app.apply_command("freq 14.074");
    assert_eq!(app.radio_state.dial_freq_hz, 14_074_000);
    app.apply_command("freq 7074");
    assert_eq!(app.radio_state.dial_freq_hz, 7_074_000);
    app.apply_command("freq 10136000");
    assert_eq!(app.radio_state.dial_freq_hz, 10_136_000);

    app.apply_command("mode ft4");
    assert_eq!(app.mode, Mode::Ft4);
    app.apply_command("mode ft8");
    assert_eq!(app.mode, Mode::Ft8);

    app.apply_command("tx-turns 5");
    assert_eq!(app.queue.tx_turn_limit, 5);
    app.apply_command("silence-timeout 30");
    assert_eq!(app.queue.silence_timeout_s, 30);
    app.apply_command("cq-ttl 120");
    assert_eq!(app.queue.cq_ttl_s, 120);
    app.apply_command("tx-freq 1800");
    assert_eq!(app.qso.tx_freq_hz, 1800.0);
    assert!(app.apply_command("tx-freq 5000").contains("usage"));
    app.apply_command("tx-gain 0.3");
    assert_eq!(app.tx_gain, 0.3);

    assert_eq!(app.apply_command("power 45"), "radio power 45%");
    assert_eq!(app.radio_state.tx_drive_pct, Some(45));
    assert!(app.apply_command("power").contains("drive=45%"));
    assert!(app.apply_command("power 150").contains("usage"));

    app.apply_command("cq DX");
    assert!(app.qso.tx_enabled);
    assert_eq!(app.qso.stage, QsoStage::CallingCq);
    app.apply_command("halt");
    assert!(!app.qso.tx_enabled);

    assert!(app.apply_command("bogus").contains("unknown command"));
    app.apply_command("quit");
    assert!(app.should_quit);
    app.shutdown();
}

#[test]
fn sim_app_snapshot_and_clean_shutdown() {
    let dir = TempDir::new().unwrap();
    let mut app = make_app(&dir, &["--arm"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !app.radio_state.connected {
        app.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
    let snap = app.snapshot();
    assert_eq!(snap.my_call, "N0CALL");
    assert_eq!(snap.my_grid, "FN31");
    assert!(snap.radio.connected, "sim radio should report connected");
    assert!(snap.armed);
    assert_eq!(snap.digital_mode, Mode::Ft8);
    assert_eq!(snap.tx_messages[5], "CQ N0CALL FN31");
    assert!(!snap.event_log.is_empty());
    assert!(!snap.waterfall.is_empty());

    app.apply_command("add K1ABC");
    app.shutdown();
    let saved = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
    assert!(saved.contains("K1ABC"));
}

#[test]
fn end_to_end_queue_to_qso_to_adif() {
    let dir = TempDir::new().unwrap();
    let mut app = make_app(&dir, &["--arm"]);
    app.apply_command("add K1ABC --band 20m --mode ft8");

    // Station heard calling CQ -> queue auto-replies.
    app.process_batch(batch(&[("CQ K1ABC FN42", -8, 1200.0)], true));
    assert_eq!(app.decodes.last().unwrap().kind, DecodeKind::QueuedMatch);
    assert_eq!(app.queue.active_call.as_deref(), Some("K1ABC"));
    assert_eq!(app.qso.dx_call, "K1ABC");
    assert_eq!(app.qso.stage, QsoStage::Calling);
    assert!(app.qso.tx_enabled);
    assert!(!app.qso.tx_even, "must answer on opposite parity");
    assert_eq!(app.qso.current_tx_message(), "K1ABC N0CALL FN31");

    // They answer with a report, then R-report -> QSO complete.
    app.process_batch(batch(&[("N0CALL K1ABC -12", -12, 1200.0)], true));
    assert_eq!(app.decodes.last().unwrap().kind, DecodeKind::DirectedToMe);
    assert_eq!(app.qso.stage, QsoStage::RReportSent);
    app.process_batch(batch(&[("N0CALL K1ABC R-10", -11, 1200.0)], true));
    assert_eq!(app.qso.stage, QsoStage::Rr73Sent);

    // Logged to ADIF, removed from queue, marked worked.
    let adif = std::fs::read_to_string(dir.path().join("log.adi")).unwrap();
    assert!(adif.contains("K1ABC"), "adif: {adif}");
    assert!(app.queue.queues.is_empty());
    assert!(app.queue.was_worked_today("K1ABC", "20M"));
    assert!(app.queue.active_call.is_none());
    assert!(app.event_log.iter().any(|l| l.contains("QSO!")));

    // A second CQ from the same station is flagged worked-before.
    app.process_batch(batch(&[("CQ K1ABC FN42", -8, 1200.0)], true));
    assert_eq!(app.decodes.last().unwrap().kind, DecodeKind::WorkedBefore);

    // State is persisted and ADIF reloaded as worked-before on restart.
    app.tick();
    app.shutdown();
    let app2 = make_app(&dir, &[]);
    assert!(app2.queue.was_worked_today("K1ABC", "20M"));
    app2.shutdown();
}

#[test]
fn decode_log_is_capped() {
    let dir = TempDir::new().unwrap();
    let mut app = make_app(&dir, &[]);
    for _ in 0..40 {
        let msgs: Vec<(&str, i32, f32)> = (0..10).map(|_| ("CQ DL2DEF JO31", -5, 900.0)).collect();
        app.process_batch(batch(&msgs, false));
    }
    assert_eq!(app.decodes.len(), 300);
    app.shutdown();
}
