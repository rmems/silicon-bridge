// SPDX-License-Identifier: MIT OR Apache-2.0
//! Optional host-tick capture shared by the two UART telemetry examples.

use silicon_bridge::StimulusResponse;
use std::io::{self, Write};
use std::num::NonZeroU64;

/// Quantize with the same signed codec used for the UART request.
pub(super) fn as_sent(v: f32) -> f32 {
    silicon_bridge::q88_signed_to_f32(silicon_bridge::encode_q88_signed(v))
}

/// One invocation, including all replay passes and failed ticks.
pub(super) struct Capture {
    interval: NonZeroU64,
    session: String,
}

impl Capture {
    pub(super) fn from_env() -> Result<Option<Self>, &'static str> {
        if std::env::var_os("EXPERIMENT_CONFIG").is_some() {
            return Self::new(None).map(Some);
        }
        if std::env::var("DUMP_FULL").as_deref() != Ok("1") {
            return Ok(None);
        }
        let raw = match std::env::var("DUMP_FULL_INTERVAL") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => return Err("DUMP_FULL_INTERVAL must be a positive integer"),
        };
        Self::new(raw.as_deref()).map(Some)
    }

    pub(super) fn new(interval: Option<&str>) -> Result<Self, &'static str> {
        let interval = interval
            .unwrap_or("1")
            .trim()
            .parse()
            .map_err(|_| "DUMP_FULL_INTERVAL must be a positive integer")?;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| "could not generate a capture session ID")?;
        let session = format!("{:032x}", u128::from_be_bytes(nonce));
        Ok(Self { interval, session })
    }
}

/// Aggregate the same decoded reply that is serialized in full mode.
pub(super) fn summary(response: &StimulusResponse) -> (usize, f32, f32) {
    let spikes = response.spikes.iter().filter(|bit| **bit).count();
    let min = response
        .potentials
        .iter()
        .copied()
        .reduce(f32::min)
        .unwrap_or(0.0);
    let max = response
        .potentials
        .iter()
        .copied()
        .reduce(f32::max)
        .unwrap_or(0.0);
    (spikes, min, max)
}

/// Exact wire values, including full-range manual HDL fixtures.
pub(super) fn write_sample(
    log: &mut impl Write,
    capture: Option<&Capture>,
    tick: u64,
    line: &str,
    stimuli: &[f32],
    response: &StimulusResponse,
) -> io::Result<()> {
    let Some(capture) = capture else {
        return writeln!(log, "{line}");
    };
    // Both examples supply a complete, compact JSON object. Append fields
    // without parsing and reformatting the original raw and summary values.
    let prefix = line.strip_suffix('}').expect("sample object");
    write!(log, "{prefix},\"session\":\"{}\"", capture.session)?;
    if tick.is_multiple_of(capture.interval.get()) {
        let sent: Vec<_> = stimuli.iter().map(|&value| f64::from(value)).collect();
        let potentials: Vec<_> = response.potentials.iter().copied().map(f64::from).collect();
        write!(log, ",\"sent\":")?;
        serde_json::to_writer(&mut *log, &sent)?;
        write!(log, ",\"resp\":")?;
        serde_json::to_writer(
            &mut *log,
            &serde_json::json!({
                "potentials": potentials,
                "spikes": response.spikes,
                "switches": response.switches,
            }),
        )?;
    }
    writeln!(log, "}}")
}

/// Persist gaps even when replay aborts immediately after a timeout.
pub(super) fn write_event(
    log: &mut impl Write,
    capture: Option<&Capture>,
    tick: u64,
    pass: Option<u64>,
    event: &str,
) -> io::Result<()> {
    write!(log, "{{\"tick\":{tick}")?;
    if let Some(pass) = pass {
        write!(log, ",\"pass\":{pass}")?;
    }
    if let Some(capture) = capture {
        write!(log, ",\"session\":\"{}\"", capture.session)?;
    }
    writeln!(log, ",\"event\":\"{event}\"}}")?;
    log.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use silicon_bridge::{DenseQ88Layout, decode_response};

    #[test]
    fn silent_frames_and_gaps_keep_host_tick_cadence() {
        let capture = Capture::new(Some("2")).unwrap();
        let response = decode_response(&DenseQ88Layout::silicon_bridge_v3(), &[0; 36]).unwrap();
        let mut log = Vec::new();
        write_sample(
            &mut log,
            Some(&capture),
            1,
            r#"{"tick":1,"spikes":0}"#,
            &[0.; 16],
            &response,
        )
        .unwrap();
        write_event(&mut log, Some(&capture), 2, None, "poll_fail").unwrap();
        write_sample(
            &mut log,
            Some(&capture),
            3,
            r#"{"tick":3,"spikes":0}"#,
            &[0.; 16],
            &response,
        )
        .unwrap();
        write_sample(
            &mut log,
            Some(&capture),
            4,
            r#"{"tick":4,"spikes":0}"#,
            &[0.; 16],
            &response,
        )
        .unwrap();
        write_event(&mut log, Some(&capture), 5, Some(2), "exchange_error").unwrap();
        let rows: Vec<serde_json::Value> = std::str::from_utf8(&log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 5);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row["tick"], index + 1);
            assert_eq!(row["session"], capture.session);
            assert_eq!(row.get("resp").is_some(), index == 3);
        }
        assert_eq!(rows[1]["event"], "poll_fail");
        assert_eq!(rows[4]["event"], "exchange_error");
        assert_eq!(rows[4]["pass"], 2);
        assert_eq!(
            rows[3]["resp"]["spikes"],
            serde_json::to_value([false; 16]).unwrap()
        );
        assert_eq!(rows[3]["resp"]["switches"], 0);
    }

    #[test]
    fn invalid_intervals_fail_before_opening_the_port() {
        for value in ["0", "-1", "", "abc"] {
            assert!(Capture::new(Some(value)).is_err());
        }
    }
}
