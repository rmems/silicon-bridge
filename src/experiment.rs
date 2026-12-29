// SPDX-License-Identifier: MIT OR Apache-2.0
//! Observation-only, 16-lane UART experiments. Host time never supplies a
//! consumed tick. Recorded fixtures and negotiated transports can supply one.

use crate::{DenseQ88Layout, crc16_ccitt_false, decode_response, decode_response_v4};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Error, ErrorKind::InvalidData};
use std::num::NonZeroU64;

/// Bytes retained from a single successful transaction.
#[derive(Debug, Serialize, Deserialize)]
pub struct Frames {
    /// Complete outbound frame, including sync.
    pub request: Vec<u8>,
    /// Complete inbound frame, including any envelope.
    pub response: Vec<u8>,
}

/// One recorded sample. Extra derived fields in an observed trace are
/// deliberately ignored on replay and recomputed from the frames.
#[derive(Debug, Serialize, Deserialize)]
pub struct Sample {
    /// Zero-based transaction number across the whole run.
    pub exchange_index: usize,
    /// Monotonic time since the host started the experiment.
    pub host_elapsed_us: u64,
    /// Last consumed fabric tick, if independently observed.
    pub consumed_tick: Option<u64>,
    /// Unmodified request and response bytes.
    #[serde(flatten)]
    pub frames: Frames,
}

/// Wire format of a recorded experiment. Neither format implies stepping.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Fixed-length Basys 3 frames, with no checksum.
    V3,
    /// CRC-protected frames with echoed request IDs.
    V4,
}

impl Protocol {
    fn payload(self, frames: &Frames) -> io::Result<&[u8]> {
        let layout = DenseQ88Layout::silicon_bridge_v3();
        let tx = &frames.request;
        let rx = &frames.response;
        match self {
            Self::V3 => {
                if tx.len() != crate::SILICON_BRIDGE_V3_TX_LEN || tx[0] != crate::DENSE_Q88_SYNC {
                    return Err(Error::new(InvalidData, "invalid v3 request length or sync"));
                }
                decode_response(&layout, rx).map_err(|e| Error::new(InvalidData, e))?;
                Ok(rx)
            }
            Self::V4 => {
                if tx.len() != crate::tx_frame_len_v4(&layout).unwrap()
                    || tx[..4] != [crate::UART_V4_SYNC, crate::UART_V4_VERSION, 0, 32]
                    || crc16_ccitt_false(&tx[1..tx.len() - 2]).to_be_bytes() != tx[tx.len() - 2..]
                {
                    return Err(Error::new(
                        InvalidData,
                        "invalid v4 request header or checksum",
                    ));
                }
                let id = u32::from_be_bytes(tx[4..8].try_into().unwrap());
                decode_response_v4(&layout, id, rx).map_err(|e| Error::new(InvalidData, e))?;
                Ok(&rx[crate::UART_V4_HEADER_BYTES..rx.len() - crate::UART_V4_CRC_BYTES])
            }
        }
    }
}

/// The shape consumed by silicon-hdl scripts/parity_compare.py.
#[derive(Debug, Serialize)]
struct Step {
    step: usize,
    #[serde(flatten)]
    sample: Sample,
    potentials: [i16; 16],
    spike_word: u16,
    aux_word: u16,
    inferred_gap_ticks: Option<u64>,
}

/// Plan shared by offline replay and live collection.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Wire format. The stock serial adapter only accepts v3.
    pub protocol: Protocol,
    /// Number of expected exchanges, including silent replies.
    pub frame_count: usize,
    /// Fabric period in microseconds, independent of host polling.
    pub nominal_tick_us: NonZeroU64,
    /// Exchange indices immediately following externally confirmed resets.
    pub reset_before: Vec<usize>,
    /// Expected distance between observed ticks (one for single stepping).
    pub ticks_per_frame: NonZeroU64,
    /// Optional exact consumed ticks, for schedules with multi-lane drains.
    /// Used for validation only, never copied into observations.
    #[serde(default)]
    pub expected_ticks: Option<Vec<u64>>,
}

/// A transport must negotiate with the peer before granting a step session.
/// The stock v3 bridge intentionally does not implement this interface.
pub trait StepTransport {
    /// Handle issued only after affirmative negotiation.
    type Session: StepSession;
    /// Return None when the peer cannot confirm explicit stepping.
    fn negotiate(&mut self) -> io::Result<Option<Self::Session>>;
}

/// A negotiated adapter for an experiment-1 implementation.
pub trait StepSession {
    /// Advance once and obtain the peer's tick and frames. Never retry.
    fn advance(&mut self, lanes: &[f32; 16]) -> io::Result<(u64, Frames)>;
}

/// Collect and validate an ordered, bounded observation. No method certifies
/// physical parity or infers fabric timestamps from host latency.
pub struct Runner {
    plan: Plan,
    steps: Vec<Step>,
}

fn order_error(domain: &str, expected: u64, actual: u64, previous: Option<u64>) -> io::Error {
    let kind = if previous == Some(actual) {
        "duplicate"
    } else if actual < expected {
        "out-of-order"
    } else {
        "missing"
    };
    Error::new(
        InvalidData,
        format!("{kind} {domain}: expected {expected}, got {actual}"),
    )
}

impl Runner {
    /// Validate reset boundaries and reject vacuous experiments.
    pub fn new(plan: Plan) -> io::Result<Self> {
        if let Some(ticks) = &plan.expected_ticks
            && (ticks.len() != plan.frame_count
                || ticks.windows(2).enumerate().any(|(i, pair)| {
                    pair[0] >= pair[1] && plan.reset_before.binary_search(&(i + 1)).is_err()
                }))
        {
            return Err(Error::new(InvalidData, "invalid expected tick schedule"));
        }
        if plan.frame_count == 0
            || plan
                .reset_before
                .last()
                .is_some_and(|&i| i >= plan.frame_count)
            || plan.reset_before.windows(2).any(|w| w[0] >= w[1])
        {
            return Err(Error::new(
                InvalidData,
                "empty experiment or invalid reset boundaries",
            ));
        }
        Ok(Self {
            plan,
            steps: Vec::new(),
        })
    }

    /// Next expected zero-based exchange.
    pub fn next_index(&self) -> usize {
        self.steps.len()
    }

    /// Whether the declared number of frames has arrived.
    pub fn complete(&self) -> bool {
        self.next_index() == self.plan.frame_count
    }

    /// Validate one observation without sorting, skipping or filling gaps.
    pub fn observe(&mut self, sample: Sample) -> io::Result<()> {
        let i = self.next_index();
        if sample.exchange_index != i {
            return Err(order_error(
                "exchange",
                i as u64,
                sample.exchange_index as u64,
                i.checked_sub(1).map(|n| n as u64),
            ));
        }
        if self.complete() {
            return Err(Error::new(
                InvalidData,
                format!("unexpected extra exchange {i}"),
            ));
        }
        let mut inferred_gap_ticks = None;
        if let Some(ticks) = &self.plan.expected_ticks {
            let observed = sample.consumed_tick.ok_or_else(|| {
                Error::new(InvalidData, format!("missing fabric tick at exchange {i}"))
            })?;
            if observed != ticks[i] {
                return Err(order_error(
                    "fabric tick",
                    ticks[i],
                    observed,
                    self.steps.last().and_then(|s| s.sample.consumed_tick),
                ));
            }
        }
        if let Some(prev) = self.steps.last() {
            let delta = sample
                .host_elapsed_us
                .checked_sub(prev.sample.host_elapsed_us)
                .ok_or_else(|| {
                    Error::new(InvalidData, format!("host time reversed at exchange {i}"))
                })?;
            if self.plan.reset_before.binary_search(&i).is_err() {
                match (prev.sample.consumed_tick, sample.consumed_tick) {
                    (Some(_), Some(_)) if self.plan.expected_ticks.is_some() => {}
                    (Some(last), Some(now)) => {
                        let expected = last
                            .checked_add(self.plan.ticks_per_frame.get())
                            .ok_or_else(|| Error::new(InvalidData, "fabric tick overflow"))?;
                        if now != expected {
                            return Err(order_error("fabric tick", expected, now, Some(last)));
                        }
                    }
                    (None, None) => {
                        inferred_gap_ticks =
                            Some((delta / self.plan.nominal_tick_us).saturating_sub(1));
                    }
                    _ => {
                        return Err(Error::new(
                            InvalidData,
                            format!("missing fabric tick at boundary of exchange {i}"),
                        ));
                    }
                }
            }
        }
        let payload = self
            .plan
            .protocol
            .payload(&sample.frames)
            .map_err(|e| Error::new(InvalidData, format!("exchange {i}: {e}")))?;
        let word = |n: usize| [payload[2 * n], payload[2 * n + 1]];
        self.steps.push(Step {
            step: i,
            potentials: std::array::from_fn(|n| i16::from_be_bytes(word(n))),
            spike_word: u16::from_be_bytes(word(16)),
            aux_word: u16::from_be_bytes(word(17)),
            inferred_gap_ticks,
            sample,
        });
        Ok(())
    }

    /// Run one reset epoch through an explicitly negotiated single-step peer.
    pub fn run_stepped(
        &mut self,
        peer: &mut impl StepTransport,
        inputs: &[[f32; 16]],
    ) -> io::Result<()> {
        if !self.steps.is_empty()
            || inputs.len() != self.plan.frame_count
            || self.plan.ticks_per_frame.get() != 1
            || self.plan.reset_before.iter().any(|&i| i != 0)
        {
            return Err(Error::new(
                InvalidData,
                "expected one complete single-step epoch",
            ));
        }
        let mut session = peer.negotiate()?.ok_or_else(|| {
            Error::new(
                io::ErrorKind::Unsupported,
                "peer did not negotiate stepping",
            )
        })?;
        let start = std::time::Instant::now();
        for (exchange_index, lanes) in inputs.iter().enumerate() {
            let expected = crate::encode_stimuli(&DenseQ88Layout::silicon_bridge_v3(), lanes)
                .map_err(|e| Error::new(InvalidData, e))?;
            let (tick, frames) = session.advance(lanes)?;
            let offset = match self.plan.protocol {
                Protocol::V3 => 1,
                Protocol::V4 => crate::UART_V4_HEADER_BYTES,
            };
            if frames.request.get(offset..offset + 32) != Some(&expected[1..]) {
                return Err(Error::new(
                    InvalidData,
                    format!("wrong stimulus at exchange {exchange_index}"),
                ));
            }
            self.observe(Sample {
                exchange_index,
                host_elapsed_us: start.elapsed().as_micros() as u64,
                consumed_tick: Some(tick),
                frames,
            })?;
        }
        Ok(())
    }

    /// Emit a versioned manifest and comparator steps only for complete runs.
    /// Provenance describes the operator-supplied artifacts and evidence type.
    pub fn finish(self, provenance: &Provenance) -> io::Result<serde_json::Value> {
        if !self.complete() {
            return Err(Error::new(
                InvalidData,
                format!("missing exchange {}", self.next_index()),
            ));
        }
        let valid =
            |digest: &str| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        if provenance.bank_sha256.is_empty()
            || !provenance.bank_sha256.iter().all(|d| valid(d))
            || !valid(&provenance.bitstream_sha256)
            || !matches!(provenance.revision.len(), 40 | 64)
            || !provenance.revision.bytes().all(|b| b.is_ascii_hexdigit())
            || provenance.clock_source.trim().is_empty()
            || provenance.evidence.trim().is_empty()
        {
            return Err(Error::new(InvalidData, "invalid experiment provenance"));
        }
        let mut inputs = Sha256::new();
        for step in &self.steps {
            inputs.update(&step.sample.frames.request);
        }
        Ok(serde_json::json!({
            "manifest": {
                "schema": "silicon-bridge/experiment-v1",
                "mode": "observation",
                "physical_parity": "pending",
                "provenance": provenance,
                "input_sha256": inputs.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "plan": self.plan,
                "frame_order": "exchange_index ascending; lanes 0..15; big-endian",
                "switches": self.steps.iter().map(|s| s.aux_word).collect::<Vec<_>>(),
            },
            "ticks_per_frame": self.plan.ticks_per_frame,
            "frame_send_count": self.steps.len(),
            "steps": self.steps,
        }))
    }
}

/// Digests of exact input artifacts, independent of filesystem paths.
#[derive(Debug, Serialize, Deserialize)]
pub struct Provenance {
    /// Identification of the evidence (e.g. recorded fixture or serial).
    pub evidence: String,
    /// Clock driving the fabric.
    pub clock_source: String,
    /// Ordered bank files, each hashed separately.
    pub bank_sha256: Vec<String>,
    /// Bitstream artifact supplied by the operator.
    pub bitstream_sha256: String,
    /// Source revision digest(s) supplied by the operator.
    pub revision: String,
}

/// Re-decode a saved trace offline. Trust neither derived observables nor
/// claims that replay is new physical evidence.
pub fn replay(reader: impl io::Read) -> io::Result<serde_json::Value> {
    #[derive(Deserialize)]
    struct Trace {
        manifest: Manifest,
        steps: Vec<Sample>,
    }
    #[derive(Deserialize)]
    struct Manifest {
        schema: String,
        input_sha256: String,
        plan: Plan,
        provenance: Provenance,
    }
    let Trace { manifest, steps } = serde_json::from_reader(reader)?;
    if manifest.schema != "silicon-bridge/experiment-v1" {
        return Err(Error::new(InvalidData, "unsupported experiment schema"));
    }
    let mut runner = Runner::new(manifest.plan)?;
    for sample in steps {
        runner.observe(sample)?;
    }
    let mut provenance = manifest.provenance;
    provenance.evidence = "offline_replay".into();
    let observed = runner.finish(&provenance)?;
    if observed["manifest"]["input_sha256"] != manifest.input_sha256 {
        return Err(Error::new(InvalidData, "request digest mismatch"));
    }
    Ok(observed)
}
