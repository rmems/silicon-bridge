// SPDX-License-Identifier: MIT OR Apache-2.0
//! File-backed experiment configuration shared by the UART examples.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use silicon_bridge::experiment::{Frames, Plan, Protocol, Provenance, Runner, Sample};
use std::fs;
use std::io::{self, Error, ErrorKind::InvalidInput, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    plan: Plan,
    bank: Vec<PathBuf>,
    bitstream: PathBuf,
    revision: String,
    clock_source: String,
    output: PathBuf,
}

fn digest(path: PathBuf) -> io::Result<String> {
    let bytes = fs::read(&path)?;
    if bytes.is_empty() {
        return Err(Error::new(
            InvalidInput,
            format!("empty artifact {}", path.display()),
        ));
    }
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn destination(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::new(InvalidInput, "missing file name"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent.canonicalize()?.join(name))
}

/// Publish the trace only after every frame and the complete JSON are written.
pub(super) struct Capture {
    pub(super) runner: Runner,
    provenance: Provenance,
    start: Instant,
    output: PathBuf,
    staging: tempfile::NamedTempFile,
}

impl Capture {
    pub(super) fn from_env(expected: Option<u64>, log: &str) -> io::Result<Option<Self>> {
        let Some(path) = std::env::var_os("EXPERIMENT_CONFIG") else {
            return Ok(None);
        };
        let config: Config = serde_json::from_slice(&fs::read(path)?)?;
        Self::open(config, expected, log).map(Some)
    }

    fn open(config: Config, expected: Option<u64>, log: &str) -> io::Result<Self> {
        if !matches!(config.plan.protocol, Protocol::V3)
            || config.plan.expected_ticks.is_some()
            || config.plan.reset_before.iter().any(|&i| i != 0)
            || expected.is_some_and(|count| count != config.plan.frame_count as u64)
        {
            return Err(Error::new(
                InvalidInput,
                "serial capture requires v3, no mid-run resets and matching frame_count",
            ));
        }
        if config.bank.is_empty()
            || config.clock_source.trim().is_empty()
            || !matches!(config.revision.len(), 40 | 64)
            || !config.revision.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::new(
                InvalidInput,
                "expected bank files, clock_source and full revision digest",
            ));
        }
        let runner = Runner::new(config.plan)?;
        let provenance = Provenance {
            evidence: "serial".into(),
            clock_source: config.clock_source,
            bank_sha256: config
                .bank
                .into_iter()
                .map(digest)
                .collect::<io::Result<_>>()?,
            bitstream_sha256: digest(config.bitstream)?,
            revision: config.revision,
        };
        let output = destination(&config.output)?;
        let log = destination(Path::new(log))?;
        if output == log
            || (cfg!(windows) && output.as_os_str().eq_ignore_ascii_case(log.as_os_str()))
        {
            return Err(Error::new(
                InvalidInput,
                "experiment output aliases LIVE_LOG",
            ));
        }
        if output.try_exists()? || log.try_exists()? {
            return Err(Error::new(
                io::ErrorKind::AlreadyExists,
                "experiment requires fresh trace and log paths",
            ));
        }
        let staging = tempfile::NamedTempFile::new_in(output.parent().unwrap())?;
        Ok(Self {
            runner,
            provenance,
            output,
            staging,
            start: Instant::now(),
        })
    }

    pub(super) fn record(&mut self, frames: Frames) -> io::Result<()> {
        self.runner.observe(Sample {
            exchange_index: self.runner.next_index(),
            host_elapsed_us: self.start.elapsed().as_micros() as u64,
            consumed_tick: None,
            frames,
        })
    }

    pub(super) fn save(mut self) -> io::Result<()> {
        let trace = self.runner.finish(&self.provenance)?;
        serde_json::to_writer(&mut self.staging, &trace)?;
        self.staging.flush()?;
        self.staging.persist_noclobber(self.output)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_capture_hashes_artifacts_and_offline_replay_keeps_ticks_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let bank = dir.path().join("bank.mem");
        let bitstream = dir.path().join("fixture.bit");
        let output = dir.path().join("observed.json");
        fs::write(&bank, b"fixture bank").unwrap();
        fs::write(&bitstream, b"fixture bitstream").unwrap();
        let config = || {
            serde_json::from_value(serde_json::json!({
                "bank":[bank], "bitstream":bitstream, "output":output,
                "revision":"a".repeat(40), "clock_source":"fixture",
                "plan":{"protocol":"v3", "frame_count":1, "nominal_tick_us":1000,
                        "reset_before":[], "ticks_per_frame":1}
            }))
            .unwrap()
        };
        let log = dir.path().join("other.jsonl");
        let log = log.to_str().unwrap();
        assert!(Capture::open(config(), Some(1), output.to_str().unwrap()).is_err());
        assert!(!output.exists());
        drop(Capture::open(config(), Some(1), log).unwrap());
        assert!(!output.exists());
        let mut capture = Capture::open(config(), Some(1), log).unwrap();
        let mut request = vec![0; 33];
        request[0] = 170;
        capture
            .record(Frames {
                request,
                response: vec![0; 36],
            })
            .unwrap();
        capture.save().unwrap();
        assert!(Capture::open(config(), Some(1), log).is_err());
        let observed = silicon_bridge::experiment::replay(fs::File::open(output).unwrap()).unwrap();
        let provenance = &observed["manifest"]["provenance"];
        assert_eq!(
            provenance["bank_sha256"][0],
            "001794b3d3cdd97012ef80c1e46ea9f688286ece5e89ed910c5ff003ec24110b"
        );
        assert_eq!(
            provenance["bitstream_sha256"],
            "67a24ff58d1564f4c2a90cd474390b5125662ef192f373dfe447db53b045341f"
        );
        assert!(observed["steps"][0]["consumed_tick"].is_null());
    }
}
