// SPDX-License-Identifier: MIT OR Apache-2.0
//! Replay a recorded live-telemetry JSONL log back through the flashed
//! `spikenaut_soc_basys3_top` array over SiliconBridge v3.0 UART.
//!
//! Each log line produced by `live_telemetry_loop` already stores the
//! gain-scaled, lane-rotated stimulus vector for channels 0-4 (channels
//! 5-15 were always zero), so replay is an exact reconstruction: the logged
//! `stim` array is re-sent verbatim through `FpgaBridge::exchange`. This
//! lets on-chip STDP train on a previously captured gameplay session
//! without the game (or any GPU load) running.
//!
//! Requires the `uart` feature, an explicit serial port, and an input log:
//!
//! ```text
//! SILICON_BRIDGE_PORT=COM3 REPLAY_LOG=live-fpga-log-kcd2.jsonl \
//!   cargo run --release --features uart --example replay_log
//! ```
//!
//! Environment: `SILICON_BRIDGE_PORT`, `SILICON_BRIDGE_BAUD`, `TICK_MS`
//! (inter-tick delay in ms, default 100), `REPLAY_LOG` (input JSONL,
//! required), `LIVE_LOG` (output log of replay responses, default
//! `replay-fpga-log.jsonl`), `REPLAY_LOOPS` (passes over the input,
//! default 1). An unparseable `SILICON_BRIDGE_BAUD`, `TICK_MS`, or
//! `REPLAY_LOOPS` is an error, not a silent fallback to the default.
//!
//! With EXPERIMENT_CONFIG, replay requires a new output log and accepts
//! contiguous JSONL samples or the HDL inputs.mem fixture. See examples/README.md.
//!
//! Default input handling: blank lines and `poll_fail` / `exchange_error` event
//! lines are skipped; any other line that fails to parse as a sample
//! (a truncated or malformed record) aborts the run before the serial
//! port opens. Captures written before the live loop logged `gain` are
//! replayed with a warning — their `stim` values were rounded to four
//! decimals, so the recorded wire precision cannot be recovered and the
//! replay is approximate.
//!
//! The output log is truncated on each run (never appended), and the run
//! refuses to start when `LIVE_LOG` resolves to the same file as
//! `REPLAY_LOG`. Output records carry the same fields as the live loop
//! (`stim`, `gain`, `spikes`, `pot_min`, `pot_max`) plus `pass`; `stim`
//! holds the Q8.8 values actually sent, at full precision, so a replay
//! log round-trips the exact wire values when used as input again.
//! `gain` is `null` when replaying legacy captures that predate the
//! field.
//!
//! Any exchange failure aborts the run: the UART protocol has no
//! sequence numbers, so a timed-out exchange leaves ambiguous FPGA
//! state — the stimulus may have been applied and a late reply could be
//! mis-paired with the next sample. The output log still records an
//! `exchange_error` event for the failed tick before exiting.
//!
//! Set DUMP_FULL=1 for every response, or also set DUMP_FULL_INTERVAL=N
//! to capture ticks divisible by positive N (default 1). Each session has
//! a unique ID. Full rows include sent (16 wire-quantized lanes) and resp
//! with potentials, spikes (booleans in neuron order, index 0 = bit 0) and
//! switches (bit 14 is SW14, the STDP enable). Silent responses count.
//! A tick is a host attempt. Multiple fabric ticks can elapse between
//! replies. Errors are event rows without a response.

#[cfg(feature = "uart")]
mod experiment_io;
#[cfg(feature = "uart")]
mod response_log;
#[cfg(feature = "uart")]
use response_log::{Capture, as_sent, write_event, write_sample};

#[cfg(not(feature = "uart"))]
fn main() {
    eprintln!(
        "replay_log requires the `uart` feature: \
         cargo run --release --features uart --example replay_log"
    );
    std::process::exit(2);
}

#[cfg(feature = "uart")]
fn main() {
    std::process::exit(run());
}

/// One parsed input sample: the five recorded stimulus lanes plus the
/// `gain` field the live loop writes. `legacy` marks records with no
/// `gain` key at all — captures from before the field existed, which
/// also logged `stim` rounded to four decimals and so replay
/// approximately, not exactly. A `gain: null` record is *not* legacy:
/// this example emits that form, and its `stim` is already the exact
/// wire values.
#[cfg(feature = "uart")]
struct ReplaySample {
    stim: [f32; 5],
    words: Option<[i16; 16]>,
    gain: Option<f32>,
    legacy: bool,
}

/// Find `key` (a JSON field name like `"stim":[`) only at a real key
/// boundary — the preceding non-whitespace byte must be `{` or `,` — so
/// a same-named field nested elsewhere in the line cannot match.
#[cfg(feature = "uart")]
fn find_key(line: &str, key: &str) -> Option<usize> {
    let mut offset = 0;
    loop {
        let pos = line[offset..].find(key)? + offset;
        if line[..pos]
            .bytes()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| b == b'{' || b == b',')
        {
            return Some(pos);
        }
        offset = pos + key.len();
    }
}

/// Extract one recorded sample from a JSONL line. Accepts lines shaped
/// like `{"tick":N,"stim":[v0..v4],...}` and returns `None` for event
/// lines or anything unparseable — no serde dependency. Non-finite
/// stimulus values (`NaN`, `inf`) are rejected: `f32::parse` accepts
/// them but `encode_stimuli` would refuse them at exchange time.
#[cfg(feature = "uart")]
fn parse_stim_line(line: &str) -> Option<ReplaySample> {
    let key = "\"stim\":[";
    let start = find_key(line, key)? + key.len();
    let end = line[start..].find(']')? + start;
    let mut stim = [0.0_f32; 5];
    let mut count = 0;
    for part in line[start..end].split(',') {
        if count == 5 {
            return None;
        }
        let v: f32 = part.trim().parse().ok()?;
        if !v.is_finite() {
            return None;
        }
        stim[count] = v;
        count += 1;
    }
    if count != 5 {
        return None;
    }
    Some(ReplaySample {
        stim,
        words: None,
        gain: parse_gain_field(line),
        legacy: find_key(line, "\"gain\":").is_none(),
    })
}

/// Parse the `gain` field of a sample line, when present and finite.
/// `null` (emitted by this example for legacy inputs) parses as absent.
#[cfg(feature = "uart")]
fn parse_gain_field(line: &str) -> Option<f32> {
    let key = "\"gain\":";
    let start = find_key(line, key)? + key.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end]
        .trim()
        .parse()
        .ok()
        .filter(|v: &f32| v.is_finite())
}

/// Event records (`poll_fail`, `exchange_error`) carry no stimulus and
/// are skipped during input loading.
#[cfg(feature = "uart")]
fn is_event_line(line: &str) -> bool {
    find_key(line, "\"event\":").is_some()
}

/// Format one replay output record: the live-loop sample fields plus
/// `pass`, with `stim` written at full precision so a replay log
/// re-parses to the exact wire values. `gain` is `null` for legacy
/// captures that predate the field.
#[cfg(feature = "uart")]
fn replay_line(
    tick: u64,
    pass: u64,
    stimuli: &[f32],
    gain: Option<f32>,
    n_spikes: usize,
    pot_min: f32,
    pot_max: f32,
) -> String {
    let gain = gain.map_or_else(|| "null".to_string(), |g| format!("{g}"));
    format!(
        "{{\"tick\":{tick},\"pass\":{pass},\"stim\":[{},{},{},{},{}],\"gain\":{gain},\"spikes\":{n_spikes},\"pot_min\":{pot_min:.4},\"pot_max\":{pot_max:.4}}}",
        stimuli.first().copied().unwrap_or(0.0),
        stimuli.get(1).copied().unwrap_or(0.0),
        stimuli.get(2).copied().unwrap_or(0.0),
        stimuli.get(3).copied().unwrap_or(0.0),
        stimuli.get(4).copied().unwrap_or(0.0),
    )
}

/// Canonicalize `path`; when it does not exist yet, canonicalize the
/// parent and re-attach the file name so a not-yet-created output log
/// still compares correctly against the input path.
#[cfg(feature = "uart")]
fn resolved_path(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(p) = std::fs::canonicalize(parent)
    {
        return p.join(name);
    }
    path.to_path_buf()
}

/// HDL supervisor fixture, sixteen big-endian Q8.8 words per request.
#[cfg(feature = "uart")]
fn load_mem(input: impl std::io::BufRead) -> Result<Vec<ReplaySample>, String> {
    let mut samples = Vec::new();
    let mut lanes = [0i16; 16];
    let mut next = 0;
    for (line, row) in input.lines().enumerate() {
        let row = row.map_err(|e| e.to_string())?;
        for word in row.split("//").next().unwrap().split_whitespace() {
            let invalid = || format!("invalid Q8.8 word at line {}", line + 1);
            if word.len() != 4 || !word.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            let raw = u16::from_str_radix(word, 16).map_err(|_| invalid())? as i16;
            lanes[next] = raw;
            next += 1;
            if next == 16 {
                samples.push(ReplaySample {
                    stim: std::array::from_fn(|i| silicon_bridge::q88_signed_to_f32(lanes[i])),
                    words: Some(lanes),
                    gain: None,
                    legacy: false,
                });
                next = 0;
            }
        }
    }
    if next != 0 {
        return Err(format!("truncated frame at exchange {}", samples.len()));
    }
    Ok(samples)
}

/// Read replay samples and count skipped gaps before opening the serial port.
#[cfg(feature = "uart")]
fn load_samples(
    input: impl std::io::BufRead,
    input_path: &str,
    strict: bool,
) -> Result<(Vec<ReplaySample>, u64), String> {
    let mut samples: Vec<ReplaySample> = Vec::new();
    let mut skipped: u64 = 0;
    for (idx, line) in input.lines().enumerate() {
        let lineno = idx + 1;
        let l = line.map_err(|e| format!("read error in {input_path}:{lineno}: {e}"))?;
        if strict {
            #[derive(serde::Deserialize)]
            struct Row {
                tick: u64,
                stim: [f32; 5],
                gain: Option<f32>,
                sent: Option<[f32; 16]>,
                event: Option<String>,
            }
            let row: Row = serde_json::from_str(&l).map_err(|e| {
                format!("missing or malformed sample at {input_path}:{lineno}: {e}")
            })?;
            if row.event.is_some() {
                return Err(format!("unexpected event at {input_path}:{lineno}"));
            }
            let expected = lineno as u64;
            if row.tick != expected {
                let kind = if row.tick > expected {
                    "missing"
                } else if expected > 1 && row.tick == expected - 1 {
                    "duplicate"
                } else {
                    "out-of-order"
                };
                return Err(format!(
                    "{kind} host sample: expected {expected}, got {}",
                    row.tick
                ));
            }
            let mut words = None;
            if let Some(sent) = row.sent {
                if sent[..5] != row.stim
                    || sent.iter().any(|&v| {
                        silicon_bridge::q88_signed_to_f32(silicon_bridge::encode_q88_signed_full(v))
                            != v
                    })
                {
                    return Err(format!("inconsistent sent lanes at {input_path}:{lineno}"));
                }
                words = Some(sent.map(silicon_bridge::encode_q88_signed_full));
            }
            samples.push(ReplaySample {
                stim: row.stim,
                words,
                gain: row.gain,
                legacy: false,
            });
            continue;
        }
        if l.trim().is_empty() || is_event_line(&l) {
            skipped += 1;
            continue;
        }
        match parse_stim_line(&l) {
            Some(s) => samples.push(s),
            None => {
                return Err(format!(
                    "malformed sample line in {input_path}:{lineno}: {l}"
                ));
            }
        }
    }
    Ok((samples, skipped))
}

#[cfg(feature = "uart")]
fn run() -> i32 {
    use silicon_bridge::{DenseQ88Layout, FpgaBridge};
    use std::io::Write;
    use std::time::{Duration, Instant};

    let capture = match Capture::from_env() {
        Ok(capture) => capture,
        Err(error) => {
            eprintln!("==> {error}");
            return 2;
        }
    };
    let port = std::env::args()
        .nth(1)
        .filter(|p| !p.trim().is_empty())
        .or_else(|| {
            std::env::var("SILICON_BRIDGE_PORT")
                .ok()
                .filter(|p| !p.trim().is_empty())
        });
    let port = match port {
        Some(p) => p,
        None => {
            eprintln!("==> no serial port provided (pass an argument or set SILICON_BRIDGE_PORT)");
            return 2;
        }
    };
    let baud = match std::env::var("SILICON_BRIDGE_BAUD") {
        Ok(b) => match b.trim().parse::<u32>() {
            Ok(v) if v > 0 => v,
            _ => {
                eprintln!("==> invalid SILICON_BRIDGE_BAUD={b:?}");
                return 2;
            }
        },
        Err(_) => silicon_bridge::DEFAULT_BAUD_RATE,
    };
    let tick_ms: u64 = match std::env::var("TICK_MS") {
        Ok(t) => match t.trim().parse::<u64>() {
            Ok(v) if v > 0 => v.max(20),
            _ => {
                eprintln!("==> invalid TICK_MS={t:?}");
                return 2;
            }
        },
        Err(_) => 100,
    };
    let loops: u64 = match std::env::var("REPLAY_LOOPS") {
        Ok(t) => match t.trim().parse::<u64>() {
            Ok(v) if v > 0 => v,
            _ => {
                eprintln!("==> invalid REPLAY_LOOPS={t:?}");
                return 2;
            }
        },
        Err(_) => 1,
    };
    let input_path = match std::env::var("REPLAY_LOG") {
        Ok(p) if !p.trim().is_empty() => p,
        _ => {
            eprintln!("==> REPLAY_LOG (input JSONL) is required");
            return 2;
        }
    };
    let log_path = std::env::var("LIVE_LOG").unwrap_or_else(|_| "replay-fpga-log.jsonl".into());

    if resolved_path(std::path::Path::new(&input_path))
        == resolved_path(std::path::Path::new(&log_path))
    {
        eprintln!(
            "==> LIVE_LOG={log_path} resolves to the same file as REPLAY_LOG={input_path}; \
             replay output would corrupt the input capture"
        );
        return 2;
    }

    // Load the recorded stimuli up front so a truncated/unreadable input
    // fails before we touch the serial port. Blank lines and known event
    // records are skipped; anything else that fails to parse aborts.
    let input = match std::fs::File::open(&input_path) {
        Ok(f) => std::io::BufReader::new(f),
        Err(e) => {
            eprintln!("==> cannot open {input_path}: {e}");
            return 1;
        }
    };
    let strict = std::env::var_os("EXPERIMENT_CONFIG").is_some();
    let manual = strict && input_path.ends_with(".mem");
    let loaded = if manual {
        load_mem(input).map(|samples| (samples, 0))
    } else {
        load_samples(input, &input_path, strict)
    };
    let (samples, skipped) = match loaded {
        Ok(result) => result,
        Err(error) => {
            eprintln!("==> {error}");
            return 1;
        }
    };
    if samples.is_empty() {
        eprintln!("==> no stimulus samples found in {input_path}");
        return 1;
    }
    let legacy = samples.iter().filter(|s| s.legacy).count();
    if legacy > 0 {
        eprintln!(
            "==> warning: {legacy}/{} samples carry no `gain` field (capture predates the \
             gain/full-precision schema); their rounded stim values replay approximately \
             and events below one Q8.8 step may be lost",
            samples.len()
        );
    }
    eprintln!(
        "==> replay log: port={port} baud={baud} tick={tick_ms}ms \
         input={input_path} samples={} skipped={skipped} loops={loops} out={log_path}",
        samples.len()
    );

    let mut experiment = match experiment_io::Capture::from_env(
        Some((samples.len() as u64).saturating_mul(loops)),
        &log_path,
    ) {
        Ok(capture) => capture,
        Err(e) => {
            eprintln!("==> invalid experiment: {e}");
            return 2;
        }
    };
    let mut bridge = match FpgaBridge::builder(&port).baud_rate(baud).open() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("==> open failed: {e}");
            return 1;
        }
    };
    if let Err(e) = bridge.recover() {
        eprintln!("==> initial RX drain failed: {e}");
        return 1;
    }

    let mut log = match std::fs::OpenOptions::new()
        .create(true)
        .create_new(experiment.is_some())
        .truncate(true)
        .write(true)
        .open(&log_path)
    {
        Ok(f) => std::io::BufWriter::new(f),
        Err(e) => {
            eprintln!("==> cannot open {log_path}: {e}");
            return 1;
        }
    };

    let layout = DenseQ88Layout::silicon_bridge_v3();
    if layout.input_channels() < 5 {
        eprintln!(
            "==> layout has {} input channels, need at least 5 to replay",
            layout.input_channels()
        );
        return 1;
    }
    let mut tick: u64 = 0;
    let mut delivered: u64 = 0;
    for pass in 1..=loops {
        for sample in &samples {
            let start = Instant::now();
            tick += 1;
            let mut stimuli = vec![0.0_f32; layout.input_channels()];
            stimuli[..5].copy_from_slice(&sample.stim);

            if manual {
                std::thread::sleep(Duration::from_micros(500));
            }

            let exchange = if let Some(words) = sample.words {
                stimuli.copy_from_slice(&words.map(silicon_bridge::q88_signed_to_f32));
                bridge.exchange_words_v3(&words)
            } else {
                stimuli.iter_mut().for_each(|v| *v = as_sent(*v));
                bridge.exchange_captured(&layout, &stimuli)
            };
            match exchange {
                Ok((frames, resp)) => {
                    if let Some(run) = &mut experiment
                        && let Err(e) = run.record(frames)
                    {
                        eprintln!("==> experiment failed at tick {tick}: {e}");
                        return 1;
                    }
                    delivered += 1;
                    let (n_spikes, pot_min, pot_max) = response_log::summary(&resp);
                    let line = replay_line(
                        tick,
                        pass,
                        &stimuli,
                        sample.gain,
                        n_spikes,
                        pot_min,
                        pot_max,
                    );
                    if let Err(e) =
                        write_sample(&mut log, capture.as_ref(), tick, &line, &stimuli, &resp)
                    {
                        eprintln!("==> log write failed at tick {tick}: {e}");
                        return 1;
                    }
                    if tick.is_multiple_of(500) {
                        eprintln!("==> tick {tick} (pass {pass}/{loops}): spikes={n_spikes}");
                    }
                }
                Err(e) => {
                    eprintln!("==> exchange failed at tick {tick}: {e}");
                    if let Err(we) = write_event(
                        &mut log,
                        capture.as_ref(),
                        tick,
                        Some(pass),
                        "exchange_error",
                    ) {
                        eprintln!("==> log write failed at tick {tick}: {we}");
                        return 1;
                    }
                    if bridge.needs_recovery()
                        && let Err(re) = bridge.recover()
                    {
                        eprintln!("==> recover failed: {re}");
                        return 1;
                    }
                    // The UART protocol has no sequence numbers, so a
                    // failed exchange is ambiguous: the FPGA may have
                    // applied the stimulus, and a late reply would be
                    // consumed as the next sample's response. Continuing
                    // would silently mis-pair responses and diverge the
                    // on-chip training state — abort instead.
                    eprintln!(
                        "==> aborting replay at tick {tick}: exchange state is \
                         ambiguous; restart to resynchronize"
                    );
                    return 1;
                }
            }
            if let Err(e) = log.flush() {
                eprintln!("==> log flush failed at tick {tick}: {e}");
                return 1;
            }

            let elapsed = start.elapsed();
            if !manual && elapsed < Duration::from_millis(tick_ms) {
                std::thread::sleep(Duration::from_millis(tick_ms) - elapsed);
            }
        }
    }
    if let Some(run) = experiment
        && let Err(e) = run.save()
    {
        eprintln!("==> experiment failed: {e}");
        return 1;
    }
    eprintln!("==> replay complete: {delivered} delivered, {tick} ticks over {loops} pass(es)");
    if delivered == 0 {
        eprintln!("==> no successful FPGA exchanges");
        return 1;
    }
    0
}

#[cfg(all(test, feature = "uart"))]
mod tests {
    use super::*;

    #[test]
    fn manual_fixture_requires_exact_complete_frames() {
        let input = format!("// lanes\n7FFF\n{}FF00\n", "0000\n".repeat(14));
        let samples = load_mem(input.as_bytes()).unwrap();
        assert_eq!(samples[0].words.unwrap()[15], -256);
        assert_eq!(samples[0].words.unwrap()[0], i16::MAX);
        for bad in ["0100", "ZZZZ", "12345", "00"] {
            assert!(load_mem(bad.as_bytes()).is_err());
        }
    }

    #[test]
    fn strict_replay_preserves_all_lanes_and_rejects_the_first_gap() {
        let line = r#"{"tick":1,"stim":[0,0,0,0,0],"sent":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1]}"#;
        let (samples, _) = load_samples(line.as_bytes(), "fixture", true).unwrap();
        assert_eq!(samples[0].words.unwrap()[15], 256);
        for (tick, expected) in [(3, "missing"), (1, "duplicate"), (0, "out-of-order")] {
            let text = format!(
                "{line}\n{}\ninvalid",
                line.replacen(":1", &format!(":{tick}"), 1)
            );
            assert!(
                load_samples(text.as_bytes(), "fixture", true)
                    .err()
                    .unwrap()
                    .contains(expected)
            );
        }
    }

    #[test]
    fn full_replay_rows_round_trip_without_replaying_error_events() {
        let capture = Capture::new(Some("1")).unwrap();
        let response = silicon_bridge::decode_response(
            &silicon_bridge::DenseQ88Layout::silicon_bridge_v3(),
            &[0; 36],
        )
        .unwrap();
        let mut stimuli = [0.; 16];
        stimuli[4] = -1.0 / 256.0;
        let line = replay_line(7, 2, &stimuli, None, 0, 0., 0.);
        let mut log = Vec::new();
        write_sample(&mut log, Some(&capture), 7, &line, &stimuli, &response).unwrap();
        write_event(&mut log, Some(&capture), 8, Some(2), "exchange_error").unwrap();
        let mut rows = std::str::from_utf8(&log).unwrap().lines();
        let sample = rows.next().unwrap();
        assert_eq!(parse_stim_line(sample).unwrap().stim, stimuli[..5]);
        let row: serde_json::Value = serde_json::from_str(sample).unwrap();
        assert_eq!(row["pass"], 2);
        assert_eq!(row["tick"], 7);
        assert_eq!(row["sent"][4], -1.0 / 256.0);
        assert_eq!(row["resp"]["potentials"].as_array().unwrap().len(), 16);
        assert!(is_event_line(rows.next().unwrap()));
        assert!(rows.next().is_none());
        let (samples, skipped) = load_samples(log.as_slice(), "synthetic.jsonl", false).unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].stim, stimuli[..5]);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn parses_live_loop_sample_line() {
        let line = "{\"tick\":82310,\"stim\":[0.6946,0.0000,0.0000,0.0000,0.0000],\"gain\":2.50,\"spikes\":0,\"pot_min\":-1.0000,\"pot_max\":1.2344}";
        let s = parse_stim_line(line).unwrap();
        assert!((s.stim[0] - 0.6946).abs() < 1e-6);
        assert_eq!(s.stim[1..], [0.0; 4]);
        assert_eq!(s.gain, Some(2.5));
    }

    #[test]
    fn parses_rotated_lane() {
        let line =
            "{\"tick\":82312,\"stim\":[0.0000,1.4467,0.0000,0.5,0.125],\"gain\":2.50,\"spikes\":2}";
        let s = parse_stim_line(line).unwrap();
        assert_eq!(s.stim[0], 0.0);
        assert!((s.stim[1] - 1.4467).abs() < 1e-6);
        assert_eq!(s.stim[3], 0.5);
        assert_eq!(s.stim[4], 0.125);
    }

    #[test]
    fn rejects_event_and_malformed_lines() {
        assert!(parse_stim_line("{\"tick\":5,\"event\":\"poll_fail\"}").is_none());
        assert!(parse_stim_line("{\"stim\":[1.0,2.0]}").is_none());
        assert!(parse_stim_line("{\"stim\":[a,0,0,0,0]}").is_none());
        assert!(parse_stim_line("").is_none());
        // non-finite values are rejected before they reach exchange
        assert!(parse_stim_line("{\"stim\":[NaN,0,0,0,0]}").is_none());
        assert!(parse_stim_line("{\"stim\":[inf,0,0,0,0]}").is_none());
        // a key boundary is required: a quoted name ending in `stim` is not one
        assert!(parse_stim_line("{\"last_stim\":[1,2,3,4,5]}").is_none());
    }

    #[test]
    fn event_lines_are_detected() {
        assert!(is_event_line("{\"tick\":5,\"event\":\"poll_fail\"}"));
        assert!(is_event_line(
            "{\"tick\":6,\"pass\":2,\"event\":\"exchange_error\"}"
        ));
        assert!(!is_event_line("{\"tick\":5,\"stim\":[0,0,0,0,0]}"));
    }

    #[test]
    fn legacy_sample_without_gain_parses_as_legacy() {
        let s = parse_stim_line("{\"tick\":1,\"stim\":[0.7003,1.0,1.0,0.9476,1.0],\"spikes\":0}")
            .unwrap();
        assert_eq!(s.gain, None);
        assert!(s.legacy);
        assert!((s.stim[0] - 0.7003).abs() < 1e-6);
    }

    #[test]
    fn replay_output_replays_identical_wire_values() {
        // the smallest nonzero Q8.8 step must survive format -> parse -> encode
        let stim = [1.0 / 256.0, 0.0, 2.5, 0.0, 0.0];
        let line = replay_line(9, 2, &stim, Some(2.5), 3, -0.9492, 0.668);
        let s = parse_stim_line(&line).unwrap();
        assert_eq!(s.stim[0], as_sent(stim[0]));
        assert_eq!(s.stim[2], as_sent(2.5));
        assert_eq!(s.gain, Some(2.5));
        assert_eq!(silicon_bridge::encode_q88_signed(s.stim[0]), 1);
    }

    #[test]
    fn replay_line_emits_null_gain_for_legacy_input() {
        let line = replay_line(1, 1, &[0.5, 0.0, 0.0, 0.0, 0.0], None, 0, 0.0, 0.0);
        assert!(line.contains("\"gain\":null"));
        let s = parse_stim_line(&line).unwrap();
        assert_eq!(s.gain, None);
        // a replay output's `gain: null` is a known full-precision record,
        // not a legacy capture, so re-replay must not warn about rounding
        assert!(!s.legacy);
    }
}
