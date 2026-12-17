# `ft8-tui` — Standalone Rust FT8/FT4 TUI Transceiver

`ft8-tui` is a standalone, terminal-based FT8/FT4 transceiver written in Rust (`ratatui` + `ft8-queue-engine`) with an integrated **FT8 Call Queue**, **TCI-first** SDR control, **Hamlib `rigctld` + local soundcard** support, and a built-in **RF simulator** for offline testing.

> **Rules of Use:** Stay attended at the radio. The FT8 Call Queue defaults to **DISARMED** and requires explicit operator action to arm or enable TX. Press `H` (or `Esc`) at any time to immediately halt TX.

---

## Features

- **Standalone FT8 & FT4 DSP**: Built-in real-time UTC slot clock, background FT8/FT4 decoder, TX waveform generator, and live FFT waterfall (`200–3000 Hz`, 72 bins) with RX (`▼`) and TX (`▲`) frequency markers.
- **Automatic QSO Sequencer (`Tx1`–`Tx6`)**: Standard WSJT-X-style 6-slot TX sequencer with Auto-Seq, Hold TX Freq, Even/Odd parity management, and automatic ADIF QSO logging.
- **FT8 Call Queue**:
  - **Per-band / per-mode queues** (`20M/FT8`, `40M/FT8`, `20M/FT4`, or wildcard `ANY/ANY`).
  - **CQ priority levers** (weighted CQ directives such as `DX=50`, `POTA=30`).
  - **Callback pickup**: Automatically stays with a station that answers your call until logged.
  - **Watchdogs**: Configurable TX-turn limit (`--tx-turns`) and silence timeout (`--silence-timeout`) with skip cooldowns.
  - **Worked-before (`[B4]`)**: Loads and appends standard ADIF logs (`--adif`) and tracks once-per-UTC-day worked-before marks per band.
  - **State persistence**: Automatically saves and restores queues, levers, and worked-before history (`--state-file`).
- **Three Radio Backends**:
  1. **TCI (default)**: WebSocket CAT + RX/TX audio stream for ExpertSDR3 / SunSDR2 / Thetis (`ws://127.0.0.1:50001`).
  2. **Hamlib (`rigctld`) + Soundcard**: TCP CAT/PTT via `rigctld` (`127.0.0.1:4532`) paired with local `cpal` audio I/O.
  3. **RF Simulator (`sim`)**: Synthesizes live FT8/FT4 CQs and responds to your calls with no radio hardware required.

---

## Quick Start

### 1. TCI (Default — ExpertSDR3 / SunSDR2 / Thetis)

Enable the TCI server in ExpertSDR3 / Thetis (default `ws://127.0.0.1:50001`), then launch:

```bash
cargo run --release -- \
  --call W1AW \
  --grid FN31 \
  --radio tci \
  --tci-url ws://127.0.0.1:50001 \
  --tci-trx 0 \
  --band 20m \
  --mode ft8
```

### 2. Hamlib (`rigctld` + Local Soundcard)

First list available audio input/output devices to find your rig's USB audio interface:

```bash
cargo run --release -- --list-audio
```

Start `rigctld` for your transceiver (e.g. `rigctld -m 3073 -r /dev/ttyUSB0 -s 19200`), then run `ft8-tui`:

```bash
cargo run --release -- \
  --call W1AW \
  --grid FN31 \
  --radio hamlib \
  --rigctld 127.0.0.1:4532 \
  --audio-in "USB Audio" \
  --audio-out "USB Audio" \
  --band 20m \
  --mode ft8
```

### 3. Built-in RF Simulator (No Radio Hardware Needed)

Try the full decoder, waterfall, QSO sequencer, and call queue offline:

```bash
cargo run --release -- \
  --call W1AW \
  --grid FN31 \
  --radio sim \
  --band 20m \
  --mode ft8
```

---

## CLI Options

| Flag | Default | Description |
|------|---------|-------------|
| `--call <CALL>` | `N0CALL` | Your station callsign (e.g. `W1AW`) |
| `--grid <GRID>` | `EM00` | Your 4-character Maidenhead grid square (e.g. `FN31`) |
| `--radio <BACKEND>` | `tci` | Radio backend: `tci`, `hamlib`, or `sim` |
| `--tci-url <URL>` | `ws://127.0.0.1:50001` | TCI WebSocket URL (`--radio tci`) |
| `--tci-trx <N>` | `0` | TCI transceiver index (`0` = RX1/TX1, `1` = RX2) |
| `--tci-sample-rate <HZ>` | `48000` | TCI audio sample rate (`12000`, `24000`, or `48000`) |
| `--rigctld <HOST:PORT>` | `127.0.0.1:4532` | Hamlib `rigctld` TCP address (`--radio hamlib`) |
| `--audio-in <SUBSTR>` | system default | Soundcard input device name substring (`--radio hamlib`) |
| `--audio-out <SUBSTR>` | system default | Soundcard output device name substring (`--radio hamlib`) |
| `--list-audio` | `false` | List available local soundcard input/output devices and exit |
| `--mode <MODE>` | `ft8` | Initial digital mode: `ft8` or `ft4` |
| `--freq <HZ>` | *(from band/mode)* | Initial dial frequency in Hz (e.g. `14074000`); overrides `--band` |
| `--band <BAND>` | `20m` | Initial band preset (`160m`..`2m`) |
| `--tx-freq <HZ>` | `1500.0` | Initial TX audio offset in Hz (`200..2800`) |
| `--rx-freq <HZ>` | `1500.0` | Initial RX audio offset in Hz (`200..2800`) |
| `--tx-gain <GAIN>` | `0.5` | TX audio output gain (`0.05..1.0`) |
| `--power <PCT>` (alias `--drive`) | *(radio default)* | Initial radio RF power / drive level in percent (`0..100`) |
| `--depth <1\|2\|3>` | `2` | Decoder depth (`1` = fast, `2` = normal, `3` = deep) |
| `--state-file <PATH>` | `ft8-queue-state.json` | Queue state JSON persistence path |
| `--adif <PATH>` | `ft8-tui.adi` | ADIF log file path (loaded for B4 + appended on QSO log) |
| `--bands <CSV>` | *(all)* | Optional comma-separated bands to watch (e.g. `20m,40m`) |
| `--modes <CSV>` | *(all)* | Optional comma-separated modes to watch (e.g. `FT8,FT4`) |
| `--call-b4` | `false` | Allow calling stations already worked today on the same band |
| `--tx-turns <N>` | `3` | TX-turn watchdog limit before halting/rotating (`0` = off) |
| `--silence-timeout <SEC>` | `90` | Silence watchdog seconds before rotating active station (`0` = off) |
| `--cq-ttl <SEC>` | `600` | Recent CQ TTL in seconds (`0` = never expire) |
| `--arm` | `false` | Start with the FT8 call queue armed |

---

## Keybindings

Press `?` inside the TUI at any time to open the in-app help overlay.

| Key | Action |
|-----|--------|
| `Tab` / `Shift-Tab` | Cycle focus between **Band Activity**, **FT8 Call Queue**, **Recent CQs**, and **Active QSO & TX** |
| `Up`/`Down` or `k`/`j` | Move selection within the focused pane |
| `Enter` | Call selected decode / Recent CQ / queued station, or select active TX slot (`Tx1`–`Tx6`) |
| `a` | Open **Add Call** modal (`Callsign`, `Note`, `Band`, `Mode`) prefilled from selection |
| `A` | Toggle FT8 Call Queue **ARMED** / **DISARMED** |
| `T` / `Space` | Toggle **TX Enable** |
| `H` | **Halt TX** immediately and disarm queue |
| `Esc` | **Halt TX** immediately and clear active target |
| `C` | Start calling **CQ** (`Tx6`) |
| `S` | **Skip** active queued target (sets cooldown and rotates) |
| `d` / `Delete` | Remove selected entry from the queue |
| `[` / `K` and `]` / `J` | Move selected queue entry up / down in priority |
| `M` | Toggle digital mode (`FT8` / `FT4`) |
| `E` | Toggle TX slot parity (`EVEN` / `ODD`) |
| `f` | Toggle **Hold TX Freq** |
| `<` / `>` | Nudge TX audio offset (`-50 Hz` / `+50 Hz`) |
| `-` / `+` | Step radio RF power / drive down or up by `5%` |
| `:` | Open bottom command bar |
| `?` | Toggle help overlay (`Esc`, `?`, or `q` closes) |
| `q` / `Ctrl-C` | Cleanly drop PTT, save queue state, and quit |

---

## Command Bar (`:`) Reference

Press `:` to enter a command, `Enter` to run, `Esc` to cancel:

| Command | Description |
|---------|-------------|
| `:add <CALL> [--band B] [--mode M] [note]` | Add a callsign to a queue (defaults to `ANY/ANY` if omitted) |
| `:del <CALL>` (aliases `rm`, `remove`) | Remove a callsign from the queue |
| `:up <CALL>` / `:down <CALL>` | Move a queued callsign up or down in priority |
| `:clear [BAND/MODE]` | Clear one `BAND/MODE` queue, or all queues if omitted |
| `:lever <DIR> [WEIGHT]` | Set a CQ directive priority lever (default weight `100`, e.g. `:lever DX 50`) |
| `:unlever <DIR>` | Remove a CQ priority lever |
| `:arm` / `:disarm` | Arm or disarm automatic queue replies |
| `:halt` | Immediately abort TX and clear active target |
| `:skip` | Skip the active queued station and rotate |
| `:cq [DIRECTIVE]` | Start calling CQ (optional directive, e.g. `:cq DX` or `:cq POTA`) |
| `:freq <Hz\|kHz\|MHz>` | QSY dial frequency (auto-detects MHz/kHz/Hz, e.g. `:freq 14.074` or `:freq 14074000`) |
| `:band <BAND>` | QSY to a band preset (e.g. `:band 40m`) |
| `:mode <ft8\|ft4>` | Switch digital mode (`ft8` or `ft4`) |
| `:tx-freq <HZ>` / `:rx-freq <HZ>` | Set TX or RX audio offset in Hz (`200..2800`) |
| `:tx-gain <GAIN>` | Set TX audio gain (`0.05..1.0`) |
| `:power [0..100]` (aliases `:drive`, `:pwr`) | Set radio RF power / drive % (or show current drive, TX watts, and SWR) |
| `:tx-turns <N>` | Set TX-turn watchdog limit (`0` = off) |
| `:silence-timeout <SEC>` | Set silence watchdog timeout in seconds (`0` = off) |
| `:cq-ttl <SEC>` | Set Recent CQ expiration TTL in seconds (`0` = never) |
| `:quit` (alias `exit`) | Exit `ft8-tui` |

---

## Build & Test

From `/home/trave/orca/workspaces/ft8-call-queue/cunner/ft8-tui` (or the `ft8-tui/` directory):

```bash
# Run all unit and integration tests (including Ratatui TestBackend UI tests)
cargo test

# Build optimized release binary
cargo build --release
```
