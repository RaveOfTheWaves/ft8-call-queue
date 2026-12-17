//! Ratatui TUI renderer for `ft8-tui`.
//!
//! Consumes an immutable [`UiSnapshot`] and renders a high-contrast ham-radio
//! transceiver layout that adapts gracefully to terminal sizes >= 80x24.

use std::time::Instant;

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Wrap,
};
use ratatui::Frame;

use crate::band::{freq_to_band, mode_name};
use crate::dsp::{WATERFALL_MAX_HZ, WATERFALL_MIN_HZ};
use crate::qso::{format_snr, TxSlot};
use crate::view::{DecodeKind, ModalState, Pane, UiSnapshot};

/// Render the full FT8/FT4 transceiver TUI for the given [`UiSnapshot`].
pub fn render(frame: &mut Frame, snap: &UiSnapshot) {
    let area = frame.area();
    if area.width < 10 || area.height < 8 {
        let msg = Paragraph::new("Terminal too small (need >= 80x24)")
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::Yellow));
        frame.render_widget(msg, area);
        return;
    }

    // Adapt vertical proportions gracefully between compact (80x24) and tall terminals.
    let waterfall_h = if area.height >= 28 { 6 } else { 5 };
    let log_h = if area.height >= 26 { 4 } else { 3 };

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),           // Top status bar + UTC slot gauge
            Constraint::Length(waterfall_h), // Waterfall / spectrum strip
            Constraint::Min(8),              // Main split: Band Activity | Right stack
            Constraint::Length(log_h),       // Rolling event log
            Constraint::Length(1),           // Footer / command line
        ])
        .split(area);

    render_top_bar(frame, root[0], snap);
    render_waterfall(frame, root[1], snap);
    render_main_area(frame, root[2], snap);
    render_event_log(frame, root[3], snap);
    render_footer(frame, root[4], snap);

    match &snap.modal {
        ModalState::None | ModalState::Command { .. } => {}
        ModalState::AddCall {
            call,
            note,
            band,
            mode,
            field_idx,
        } => render_add_call_modal(frame, area, call, note, band, mode, *field_idx),
        ModalState::Help => render_help_modal(frame, area),
    }
}

fn format_freq_mhz(hz: u64) -> String {
    let mhz = hz / 1_000_000;
    let khz = (hz % 1_000_000) / 1_000;
    let rem = hz % 1_000;
    format!("{mhz}.{khz:03}.{rem:03} MHz")
}

fn format_utc_hms(utc_secs_of_day: f64) -> String {
    let total = (utc_secs_of_day.max(0.0) as u64) % 86_400;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn render_top_bar(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    // Line 0: Station call/grid, Radio connection badge, Dial freq, Band, RF mode, Digital mode, S-meter/RX RMS
    let band = freq_to_band(snap.radio.dial_freq_hz);
    let digi_mode = mode_name(snap.digital_mode);
    let dial_str = format_freq_mhz(snap.radio.dial_freq_hz);

    let (conn_label, conn_style) = if snap.radio.connected {
        let name = if snap.radio.backend_name.is_empty() {
            "RADIO"
        } else {
            snap.radio.backend_name.as_str()
        };
        let label = if name.eq_ignore_ascii_case("TCI") {
            " TCI Connected ".to_string()
        } else {
            format!(" {name} ")
        };
        (
            label,
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            " Offline ".to_string(),
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    };

    let meter_str = match snap.radio.s_meter_dbm {
        Some(dbm) => format!("S:{dbm:+.0}dBm RX:{:+.0}dB", snap.rx_rms_db),
        None => format!("RX:{:+.0}dB", snap.rx_rms_db),
    };

    let line0 = Line::from(vec![
        Span::styled(
            format!(" {} [{}] ", snap.my_call, snap.my_grid),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(conn_label, conn_style),
        Span::raw("  "),
        Span::styled(
            dial_str,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{band}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            snap.radio.rf_mode.clone(),
            Style::default().fg(Color::Gray),
        ),
        Span::raw(" "),
        Span::styled(
            digi_mode,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(meter_str, Style::default().fg(Color::Gray)),
    ]);
    frame.render_widget(
        Paragraph::new(line0).style(Style::default().bg(Color::Black)),
        rows[0],
    );

    // Line 1: Prominent status pills ([TX], [TX EN], [ARMED]/[DISARMED]) + optional TX power/SWR + status_msg
    let mut pills: Vec<Span> = Vec::new();
    pills.push(Span::raw(" "));

    if snap.radio.ptt {
        pills.push(Span::styled(
            "[TX]",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        pills.push(Span::styled(
            "[RX]",
            Style::default().fg(Color::DarkGray),
        ));
    }
    pills.push(Span::raw(" "));

    if snap.tx_enabled {
        pills.push(Span::styled(
            "[TX EN]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        pills.push(Span::styled(
            "[TX OFF]",
            Style::default().fg(Color::DarkGray),
        ));
    }
    pills.push(Span::raw(" "));

    if snap.armed {
        pills.push(Span::styled(
            "[ARMED]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        pills.push(Span::styled(
            "[DISARMED]",
            Style::default().fg(Color::DarkGray),
        ));
    }

    if snap.auto_seq {
        pills.push(Span::raw(" "));
        pills.push(Span::styled(
            "[AUTO]",
            Style::default().fg(Color::Cyan),
        ));
    }
    if snap.hold_tx_freq {
        pills.push(Span::raw(" "));
        pills.push(Span::styled(
            "[HOLD]",
            Style::default().fg(Color::Yellow),
        ));
    }

    if let Some(drv) = snap.radio.tx_drive_pct {
        pills.push(Span::styled(
            format!("  DRV:{drv}%"),
            Style::default().fg(Color::Cyan),
        ));
    }
    if snap.radio.ptt {
        let pwr_str = snap
            .radio
            .tx_power_w
            .map(|w| format!("{w:.1}W"))
            .unwrap_or_else(|| "--W".to_string());
        pills.push(Span::raw("  "));
        pills.push(Span::styled(
            format!(" OUT:{pwr_str} "),
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(swr) = snap.radio.tx_swr {
            let (swr_bg, swr_fg, alert) = if swr >= 2.5 {
                (Color::Red, Color::White, " HIGH SWR!")
            } else if swr >= 1.8 {
                (Color::Yellow, Color::Black, "")
            } else {
                (Color::Green, Color::Black, "")
            };
            pills.push(Span::raw(" "));
            pills.push(Span::styled(
                format!(" SWR:{swr:.2}:1{alert} "),
                Style::default()
                    .fg(swr_fg)
                    .bg(swr_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    } else {
        if let Some(w) = snap.radio.tx_power_w {
            pills.push(Span::styled(
                format!("  OUT:{w:.1}W"),
                Style::default().fg(Color::Gray),
            ));
        }
        if let Some(swr) = snap.radio.tx_swr {
            let swr_color = if swr >= 2.5 {
                Color::Red
            } else if swr >= 1.8 {
                Color::Yellow
            } else {
                Color::Green
            };
            pills.push(Span::styled(
                format!(" SWR:{swr:.2}"),
                Style::default().fg(swr_color),
            ));
        }
    }

    if let Some(ref err) = snap.radio.last_error {
        pills.push(Span::raw("  "));
        pills.push(Span::styled(
            format!("ERR: {err}"),
            Style::default().fg(Color::LightRed),
        ));
    } else if let Some(ref msg) = snap.status_msg {
        pills.push(Span::raw("  "));
        pills.push(Span::styled(
            msg.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(pills)).style(Style::default().bg(Color::Black)),
        rows[1],
    );

    // Line 2: Live UTC clock + EVEN/ODD badge + Slot progress Gauge
    let clock_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(22), Constraint::Min(10)])
        .split(rows[2]);

    let parity_str = if snap.clock.is_even { "EVEN" } else { "ODD " };
    let parity_style = if snap.clock.is_even {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Magenta)
            .add_modifier(Modifier::BOLD)
    };

    let clock_line = Line::from(vec![
        Span::styled(
            format!(" {} ", format_utc_hms(snap.clock.utc_secs_of_day)),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {parity_str} "), parity_style),
        Span::raw(" "),
    ]);
    frame.render_widget(Paragraph::new(clock_line), clock_cols[0]);

    let ratio = snap.clock.progress_ratio();
    let gauge_label = format!("{:.1}s / {:.1}s", snap.clock.elapsed_s, snap.clock.period_s);
    let gauge_color = if snap.radio.ptt {
        Color::Red
    } else if snap.tx_enabled && (snap.clock.is_even == snap.tx_even) {
        Color::Yellow
    } else {
        Color::Cyan
    };
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(gauge_color).bg(Color::DarkGray))
        .ratio(ratio)
        .label(gauge_label);
    frame.render_widget(gauge, clock_cols[1]);
}

fn freq_to_col(freq_hz: f32, width: usize) -> usize {
    if width <= 1 {
        return 0;
    }
    let span = (WATERFALL_MAX_HZ - WATERFALL_MIN_HZ).max(1.0);
    let norm = ((freq_hz - WATERFALL_MIN_HZ) / span).clamp(0.0, 1.0);
    (norm * (width - 1) as f32).round() as usize
}

fn waterfall_cell(intensity: u8) -> (char, Color) {
    match intensity {
        0..=20 => (' ', Color::DarkGray),
        21..=65 => ('░', Color::DarkGray),
        66..=115 => ('░', Color::Blue),
        116..=165 => ('▒', Color::Cyan),
        166..=215 => ('▓', Color::Yellow),
        _ => ('█', Color::Red),
    }
}

fn render_waterfall(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let title = format!(
        " Waterfall ({:.0}-{:.0} Hz)  RX:{:.0}Hz  TX:{:.0}Hz ",
        WATERFALL_MIN_HZ, WATERFALL_MAX_HZ, snap.rx_freq_hz, snap.tx_freq_hz
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let w = inner.width as usize;
    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);

    // Row 0: Frequency axis ticks (500, 1000, 1500, 2000, 2500 Hz) + RX/TX markers
    let mut axis_chars: Vec<char> = vec![' '; w];
    for tick_hz in [500.0f32, 1000.0, 1500.0, 2000.0, 2500.0] {
        let col = freq_to_col(tick_hz, w);
        let label = format!("{:.0}", tick_hz);
        let start = col.saturating_sub(label.len() / 2);
        for (i, ch) in label.chars().enumerate() {
            if start + i < w {
                axis_chars[start + i] = ch;
            }
        }
    }

    let rx_col = freq_to_col(snap.rx_freq_hz, w);
    let tx_col = freq_to_col(snap.tx_freq_hz, w);

    if inner.height >= 2 {
        // Dedicated axis line + dedicated marker strip so ticks and markers never collide
        let axis_str: String = axis_chars.into_iter().collect();
        lines.push(Line::from(Span::styled(
            axis_str,
            Style::default().fg(Color::Gray),
        )));

        let mut marker_spans: Vec<Span> = Vec::with_capacity(w);
        for x in 0..w {
            if x == rx_col && x == tx_col {
                marker_spans.push(Span::styled(
                    "◆",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else if x == rx_col {
                marker_spans.push(Span::styled(
                    "▼",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
            } else if x == tx_col {
                marker_spans.push(Span::styled(
                    "▲",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                marker_spans.push(Span::styled("─", Style::default().fg(Color::DarkGray)));
            }
        }
        lines.push(Line::from(marker_spans));
    } else {
        // Ultra-compact fallback: overlay markers directly onto axis line
        let mut spans: Vec<Span> = Vec::with_capacity(w);
        for (x, ch) in axis_chars.into_iter().enumerate() {
            if x == rx_col {
                spans.push(Span::styled(
                    "▼",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
            } else if x == tx_col {
                spans.push(Span::styled(
                    "▲",
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    ch.to_string(),
                    Style::default().fg(Color::Gray),
                ));
            }
        }
        lines.push(Line::from(spans));
    }

    // Remaining inner lines: scrolling waterfall rows (newest at top)
    let wf_rows = inner.height.saturating_sub(lines.len() as u16) as usize;
    for row_idx in 0..wf_rows {
        let mut spans: Vec<Span> = Vec::with_capacity(w);
        if let Some(bins) = snap.waterfall.get(row_idx) {
            let n_bins = bins.len();
            if n_bins > 0 {
                for x in 0..w {
                    let bin_idx = (x * n_bins / w).min(n_bins - 1);
                    let (ch, color) = waterfall_cell(bins[bin_idx]);
                    spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
                }
            }
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_main_area(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(area);

    render_band_activity(frame, cols[0], snap);

    let tx_h = if cols[1].height >= 21 {
        Constraint::Length(9)
    } else {
        Constraint::Percentage(38)
    };
    let right_stack = Layout::default()
        .direction(Direction::Vertical)
        .constraints([tx_h, Constraint::Percentage(32), Constraint::Min(4)])
        .split(cols[1]);

    render_tx_panel(frame, right_stack[0], snap);
    render_queue_panel(frame, right_stack[1], snap);
    render_recent_cqs_panel(frame, right_stack[2], snap);
}

fn pane_block(title: String, focused: bool) -> Block<'static> {
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Span::styled(title, title_style))
}

fn decode_row_style(kind: DecodeKind) -> Style {
    match kind {
        DecodeKind::Cq => Style::default().fg(Color::Green),
        DecodeKind::QueuedMatch => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        DecodeKind::DirectedToMe => Style::default()
            .fg(Color::LightRed)
            .add_modifier(Modifier::BOLD),
        DecodeKind::MyTx => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        DecodeKind::WorkedBefore => Style::default().fg(Color::DarkGray),
        DecodeKind::Normal => Style::default().fg(Color::White),
    }
}

fn render_band_activity(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let focused = snap.focused == Pane::BandActivity;
    let block = pane_block(format!(" Band Activity ({}) ", snap.decodes.len()), focused);

    let header = Row::new(vec![
        Cell::from("UTC"),
        Cell::from("dB"),
        Cell::from("DT"),
        Cell::from("Freq"),
        Cell::from("Message"),
    ])
    .style(
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = snap
        .decodes
        .iter()
        .map(|d| {
            Row::new(vec![
                Cell::from(d.utc_hhmmss.clone()),
                Cell::from(format!("{:+3}", d.snr_db)),
                Cell::from(format!("{:4.1}", d.dt_s)),
                Cell::from(format!("{:4.0}", d.freq_hz)),
                Cell::from(d.message.clone()),
            ])
            .style(decode_row_style(d.kind))
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Min(12),
        ],
    )
    .header(header)
    .block(block)
    .row_highlight_style(
        Style::default()
            .bg(if focused {
                Color::DarkGray
            } else {
                Color::Black
            })
            .add_modifier(Modifier::REVERSED),
    );

    let mut state = TableState::default();
    if !snap.decodes.is_empty() {
        let sel = snap.decode_sel.min(snap.decodes.len() - 1);
        state.select(Some(sel));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_tx_panel(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let focused = snap.focused == Pane::TxMessages;
    let block = pane_block(" Active QSO & TX Sequencer ".to_string(), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);

    let dx_call = if snap.dx_call.is_empty() {
        "---"
    } else {
        snap.dx_call.as_str()
    };
    let dx_grid = if snap.dx_grid.is_empty() {
        "----"
    } else {
        snap.dx_grid.as_str()
    };
    let sent = format_snr(snap.rst_sent);
    let rcvd = snap
        .rst_rcvd
        .map(format_snr)
        .unwrap_or_else(|| "---".to_string());
    let slot_str = if snap.tx_even { "EVEN" } else { "ODD" };
    let hold_str = if snap.hold_tx_freq { " [HOLD]" } else { "" };

    let header_line = Line::from(vec![
        Span::styled("DX: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{dx_call} [{dx_grid}]"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled("Stage: ", Style::default().fg(Color::Gray)),
        Span::styled(
            snap.stage.label(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!("Sent: {sent} Rcvd: {rcvd}"),
            Style::default().fg(Color::White),
        ),
        Span::raw("  "),
        Span::styled(
            format!("Slot: {slot_str}  TX: {:.0}Hz{hold_str}", snap.tx_freq_hz),
            Style::default().fg(Color::Gray),
        ),
    ]);
    frame.render_widget(Paragraph::new(header_line), chunks[0]);

    let items: Vec<ListItem> = TxSlot::ALL
        .iter()
        .map(|slot| {
            let is_active = *slot == snap.active_tx;
            let radio = if is_active { "(*)" } else { "( )" };
            let msg = &snap.tx_messages[slot.index()];
            let style = if is_active && snap.tx_enabled {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if is_active {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{radio} {} ", slot.label()), style),
                Span::styled(msg.clone(), style),
            ]))
        })
        .collect();

    let list = List::new(items).highlight_style(
        Style::default()
            .bg(if focused {
                Color::DarkGray
            } else {
                Color::Black
            })
            .add_modifier(Modifier::REVERSED),
    );
    let mut state = ListState::default();
    state.select(Some(snap.tx_sel.min(5)));
    frame.render_stateful_widget(list, chunks[1], &mut state);
}

fn render_queue_panel(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let focused = snap.focused == Pane::Queue;

    let mut title = format!(" FT8 Call Queue ({})", snap.queue_entries.len());
    if let Some(ref active) = snap.active_queue_call {
        if snap.tx_turn_limit > 0 {
            title.push_str(&format!(
                " | Active: {} {}/{}",
                active, snap.active_tx_turns, snap.tx_turn_limit
            ));
        } else {
            title.push_str(&format!(" | Active: {}", active));
        }
    }
    if !snap.levers.is_empty() {
        let levers_str: Vec<String> = snap
            .levers
            .iter()
            .map(|(k, w)| format!("{k}={w}"))
            .collect();
        title.push_str(&format!(" | Levers: {}", levers_str.join(" ")));
    }
    title.push(' ');

    let block = pane_block(title, focused);

    if snap.queue_entries.is_empty() {
        let empty = Paragraph::new(" (queue empty — press 'a' to add call or :add CALL)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = snap
        .queue_entries
        .iter()
        .map(|(key, entry)| {
            let is_active = snap.active_queue_call.as_deref() == Some(entry.call.as_str());
            let note_part = if entry.note.is_empty() {
                String::new()
            } else {
                format!(" ({})", entry.note)
            };
            let call_style = if is_active {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("[{}] ", key.label()),
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled(entry.call.clone(), call_style),
                Span::styled(note_part, Style::default().fg(Color::Gray)),
                Span::styled(
                    format!(" [{}]", entry.attempts),
                    Style::default().fg(Color::DarkGray),
                ),
            ]))
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(if focused {
                Color::DarkGray
            } else {
                Color::Black
            })
            .add_modifier(Modifier::REVERSED),
    );
    let mut state = ListState::default();
    state.select(Some(snap.queue_sel.min(snap.queue_entries.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_recent_cqs_panel(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let focused = snap.focused == Pane::RecentCqs;
    let block = pane_block(format!(" Recent CQs ({}) ", snap.recent_cqs.len()), focused);

    if snap.recent_cqs.is_empty() {
        let empty = Paragraph::new(" (no CQs heard yet)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let now = Instant::now();
    let items: Vec<ListItem> = snap
        .recent_cqs
        .iter()
        .map(|cq| {
            let grid = cq.grid.as_deref().unwrap_or("----");
            let age_s = now.saturating_duration_since(cq.last_seen).as_secs();
            let age_str = format_age(age_s);
            let base_style = if cq.worked_today {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default().fg(Color::Green)
            };
            let mut spans = vec![
                Span::styled(
                    format!("{:<10}", cq.call),
                    base_style.add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {:<4}", grid), Style::default().fg(Color::Gray)),
                Span::styled(
                    format!(" {:+3}dB", cq.snr),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!(" {:4.0}Hz", cq.df),
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled(format!(" {:>5}", age_str), Style::default().fg(Color::Gray)),
            ];
            if cq.worked_today {
                spans.push(Span::styled(
                    " [B4]",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(if focused {
                Color::DarkGray
            } else {
                Color::Black
            })
            .add_modifier(Modifier::REVERSED),
    );
    let mut state = ListState::default();
    state.select(Some(snap.cq_sel.min(snap.recent_cqs.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_event_log(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(" Event Log ", Style::default().fg(Color::Gray)));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 {
        return;
    }

    let max_lines = inner.height as usize;
    let start = snap.event_log.len().saturating_sub(max_lines);
    let lines: Vec<Line> = snap.event_log[start..]
        .iter()
        .map(|s| Line::from(Span::styled(s.clone(), Style::default().fg(Color::Gray))))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_footer(frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
    match &snap.modal {
        ModalState::Command { input } => {
            let line = Line::from(vec![
                Span::styled(
                    ": ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(input.clone(), Style::default().fg(Color::White)),
                Span::styled(
                    "_",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);
            frame.render_widget(
                Paragraph::new(line).style(Style::default().bg(Color::Blue)),
                area,
            );
        }
        _ => {
            let hints = Line::from(vec![
                Span::styled(" Tab", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":Pane "),
                Span::styled("A", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
                Span::raw(":Arm "),
                Span::styled("T", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
                Span::raw(":TxEn "),
                Span::styled("H", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                Span::raw(":Halt "),
                Span::styled("C", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":CQ "),
                Span::styled("a", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":Add "),
                Span::styled("S", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":Skip "),
                Span::styled("M", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":Mode "),
                Span::styled(":", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
                Span::raw(":Cmd "),
                Span::styled("?", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(":Help "),
                Span::styled("q", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                Span::raw(":Quit"),
            ]);
            frame.render_widget(
                Paragraph::new(hints).style(Style::default().fg(Color::Gray)),
                area,
            );
        }
    }
}

fn centered_rect(max_w: u16, max_h: u16, area: Rect) -> Rect {
    let w = max_w.min(area.width.saturating_sub(2)).max(10);
    let h = max_h.min(area.height.saturating_sub(2)).max(6);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

fn render_add_call_modal(
    frame: &mut Frame,
    area: Rect,
    call: &str,
    note: &str,
    band: &str,
    mode: &str,
    field_idx: usize,
) {
    let popup = centered_rect(54, 11, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            " Add Call to Queue ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let fields = [
        ("Callsign", call),
        ("Note    ", note),
        ("Band    ", band),
        ("Mode    ", mode),
    ];

    let mut lines: Vec<Line> = Vec::with_capacity(8);
    lines.push(Line::from(""));
    for (idx, (label, val)) in fields.iter().enumerate() {
        let active = idx == field_idx;
        let prefix = if active { " > " } else { "   " };
        let cursor = if active { "_" } else { "" };
        let label_style = if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let val_style = if active {
            Style::default()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{prefix}{label}: "), label_style),
            Span::styled(format!(" {val}{cursor} "), val_style),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "   [Enter] Add  [Tab] Next  [Esc] Cancel",
        Style::default().fg(Color::Cyan),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help_modal(frame: &mut Frame, area: Rect) {
    let popup = centered_rect(76, 22, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            " ft8-tui Help — Keybindings & Commands (Esc / ? to close) ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let help_lines = vec![
        Line::from(Span::styled(
            "Navigation & Global Controls",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  Tab / Shift-Tab   Cycle focus pane (Activity / Queue / CQs / TX)"),
        Line::from("  Up/Down or j/k    Move selection in focused pane"),
        Line::from("  Enter             Call selected decode/CQ/queued entry, or pick TX slot"),
        Line::from("  A                 Toggle FT8 Call Queue Arm / Disarm"),
        Line::from("  T or Space / H    Toggle TX Enable  |  Halt TX + Disarm (Esc: Halt)"),
        Line::from("  C / S             Call CQ (Tx6)     |  Skip active queued target"),
        Line::from("  a / d (or Del)    Add call modal    |  Remove selected queue entry"),
        Line::from("  [ or K / ] or J   Move selected queue entry up / down"),
        Line::from("  M / E / f         Toggle FT8/FT4    |  Even/Odd slot | Hold TX freq"),
        Line::from("  < / >             Adjust TX audio offset (-50 / +50 Hz)"),
        Line::from("  - / +             Adjust radio RF power / drive (-5% / +5%)"),
        Line::from("  : / ? / q         Command bar       |  Toggle help   | Quit"),
        Line::from(""),
        Line::from(Span::styled(
            "Command Bar (:) Reference",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  :add CALL [--band B] [--mode M] [note]  Queue callsign"),
        Line::from("  :del CALL | :up/:down CALL | :clear [B/M]"),
        Line::from("  :lever DIR [WEIGHT] | :unlever DIR      CQ directive priority"),
        Line::from("  :freq <Hz|kHz|MHz> | :band 20m | :mode ft8|ft4"),
        Line::from("  :tx-freq HZ | :rx-freq HZ | :tx-gain 0.05..1.0 | :power 0..100 | :tx-turns N"),
        Line::from("  :silence-timeout S | :cq-ttl S | :arm | :disarm | :halt | :skip | :cq [DIR] | :quit"),
    ];

    frame.render_widget(Paragraph::new(help_lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::{SlotClock, WATERFALL_BINS};
    use crate::qso::QsoStage;
    use crate::queue::{QueueEntry, QueueKey, RecentCq};
    use crate::radio::RadioState;
    use crate::view::DecodeRow;
    use ft8_queue_engine::Mode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sample_snapshot(modal: ModalState) -> UiSnapshot {
        let mut wf_row = vec![0u8; WATERFALL_BINS];
        wf_row[10] = 40;
        wf_row[25] = 130;
        wf_row[40] = 200;
        wf_row[55] = 250;

        UiSnapshot {
            my_call: "W1AW".to_string(),
            my_grid: "FN31".to_string(),
            digital_mode: Mode::Ft8,
            radio: RadioState {
                backend_name: "TCI".to_string(),
                connected: true,
                device_info: "SunSDR2DX".to_string(),
                dial_freq_hz: 14_074_000,
                rf_mode: "DIGU".to_string(),
                ptt: false,
                s_meter_dbm: Some(-88.0),
                tx_drive_pct: Some(50),
                tx_power_w: Some(25.0),
                tx_swr: Some(1.2),
                audio_sample_rate: 48_000,
                last_error: None,
            },
            clock: SlotClock::from_utc_secs(37.5, Mode::Ft8),
            rx_rms_db: -34.0,
            waterfall: vec![wf_row.clone(), wf_row],
            spectrum: vec![0u8; WATERFALL_BINS],
            dx_call: "K1ABC".to_string(),
            dx_grid: "FN42".to_string(),
            rst_sent: -8,
            rst_rcvd: Some(-11),
            stage: QsoStage::Calling,
            active_tx: TxSlot::Tx1,
            tx_messages: [
                "K1ABC W1AW FN31".to_string(),
                "K1ABC W1AW -08".to_string(),
                "K1ABC W1AW R-08".to_string(),
                "K1ABC W1AW RR73".to_string(),
                "K1ABC W1AW 73".to_string(),
                "CQ W1AW FN31".to_string(),
            ],
            tx_enabled: true,
            tx_even: false,
            tx_freq_hz: 1500.0,
            rx_freq_hz: 1200.0,
            hold_tx_freq: true,
            auto_seq: true,
            tx_gain: 0.5,
            armed: true,
            active_queue_call: Some("K1ABC".to_string()),
            active_tx_turns: 1,
            tx_turn_limit: 3,
            silence_timeout_s: 90,
            queue_entries: vec![(
                QueueKey::new("20M", "FT8"),
                QueueEntry {
                    call: "K1ABC".to_string(),
                    note: "rare".to_string(),
                    attempts: 1,
                },
            )],
            levers: vec![("DX".to_string(), 50), ("POTA".to_string(), 30)],
            recent_cqs: vec![RecentCq {
                call: "JA1XYZ".to_string(),
                grid: Some("PM95".to_string()),
                directive: Some("DX".to_string()),
                message: "CQ DX JA1XYZ PM95".to_string(),
                snr: -12,
                dt: 0.1,
                df: 1800.0,
                band: "20M".to_string(),
                mode: "FT8".to_string(),
                is_even: true,
                last_seen: Instant::now(),
                worked_today: false,
            }],
            decodes: vec![
                DecodeRow {
                    utc_hhmmss: "000030".to_string(),
                    snr_db: -8,
                    dt_s: 0.1,
                    freq_hz: 1200.0,
                    message: "CQ K1ABC FN42".to_string(),
                    kind: DecodeKind::QueuedMatch,
                    is_even: true,
                    call: Some("K1ABC".to_string()),
                    grid: Some("FN42".to_string()),
                },
                DecodeRow {
                    utc_hhmmss: "000030".to_string(),
                    snr_db: -12,
                    dt_s: 0.2,
                    freq_hz: 1800.0,
                    message: "CQ DX JA1XYZ PM95".to_string(),
                    kind: DecodeKind::Cq,
                    is_even: true,
                    call: Some("JA1XYZ".to_string()),
                    grid: Some("PM95".to_string()),
                },
            ],
            event_log: vec!["TCI connected to SunSDR2DX".to_string()],
            focused: Pane::BandActivity,
            decode_sel: 0,
            queue_sel: 0,
            cq_sel: 0,
            tx_sel: 0,
            modal,
            status_msg: None,
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn render_normal_view_at_120x32_and_80x24() {
        for (w, h) in [(120, 32), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let snap = sample_snapshot(ModalState::None);
            terminal.draw(|f| render(f, &snap)).unwrap();
            let text = buffer_text(&terminal);
            assert!(text.contains("W1AW [FN31]"), "missing station call/grid");
            assert!(text.contains("14.074.000 MHz"), "missing dial freq");
            assert!(text.contains("TCI Connected"), "missing TCI connected badge");
            assert!(text.contains("[ARMED]"), "missing ARMED pill");
            assert!(text.contains("[TX EN]"), "missing TX EN pill");
            assert!(text.contains("CQ K1ABC FN42"), "missing band activity decode");
            assert!(text.contains("JA1XYZ"), "missing recent CQ");
            assert!(text.contains("K1ABC"), "missing queued call");
        }
    }

    #[test]
    fn render_command_modal() {
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        let snap = sample_snapshot(ModalState::Command {
            input: "lever DX 50".to_string(),
        });
        terminal.draw(|f| render(f, &snap)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains(": lever DX 50_"), "missing command prompt");
    }

    #[test]
    fn render_add_call_modal() {
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        let snap = sample_snapshot(ModalState::AddCall {
            call: "N2XYZ".to_string(),
            note: "pota".to_string(),
            band: "20M".to_string(),
            mode: "FT8".to_string(),
            field_idx: 0,
        });
        terminal.draw(|f| render(f, &snap)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("Add Call to Queue"), "missing modal title");
        assert!(text.contains("N2XYZ_"), "missing active callsign field");
        assert!(text.contains("[Enter] Add"), "missing modal hint");
    }

    #[test]
    fn render_help_modal() {
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        let snap = sample_snapshot(ModalState::Help);
        terminal.draw(|f| render(f, &snap)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("Keybindings & Commands"), "missing help title");
        assert!(text.contains(":lever DIR [WEIGHT]"), "missing lever command help");
        assert!(text.contains(":power 0..100"), "missing power command help");
    }

    #[test]
    fn render_live_tx_power_and_high_swr_feedback() {
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut snap = sample_snapshot(ModalState::None);
        snap.radio.ptt = true;
        snap.radio.tx_drive_pct = Some(45);
        snap.radio.tx_power_w = Some(42.5);
        snap.radio.tx_swr = Some(2.85);
        terminal.draw(|f| render(f, &snap)).unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("DRV:45%"), "missing drive percent");
        assert!(text.contains("OUT:42.5W"), "missing live TX output power");
        assert!(text.contains("SWR:2.85:1 HIGH SWR!"), "missing high SWR alert");
    }
}
