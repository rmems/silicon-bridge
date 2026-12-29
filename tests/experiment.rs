// SPDX-License-Identifier: MIT OR Apache-2.0
//! Offline observations only. No serial ports, board claims or host sleep.

use serde_json::{Value, json};
use silicon_bridge::experiment::{
    Frames, Plan, Runner, Sample, StepSession, StepTransport, replay,
};
use silicon_bridge::{DenseQ88Layout, crc16_ccitt_false, encode_request_v4};
use std::io;

const FIXTURE: &[u8] = include_bytes!("golden/uart/experiment.json");

fn trace() -> Value {
    serde_json::from_slice(FIXTURE).unwrap()
}

fn run(t: Value) -> io::Result<Value> {
    replay(serde_json::to_vec(&t)?.as_slice())
}

#[test]
fn recorded_frames_decode_to_comparator_words_and_replay_exactly() {
    let observed = replay(FIXTURE).unwrap();
    let steps = &observed["steps"];
    assert_eq!(steps[0]["potentials"][0], -256);
    assert_eq!(steps[0]["potentials"][1], 128);
    assert_eq!(steps[0]["spike_word"], 0x8001);
    assert_eq!(steps[0]["aux_word"], 165);
    assert_eq!(steps[1]["potentials"], json!(vec![0; 16]));
    assert_eq!(steps[1]["spike_word"], 0);
    assert_eq!(steps[1]["consumed_tick"], 2);
    assert!(steps[1]["inferred_gap_ticks"].is_null());
    assert_eq!(observed["manifest"]["switches"], json!([165, 0]));
    assert_eq!(observed["manifest"]["physical_parity"], "pending");
    assert_eq!(
        observed["manifest"]["provenance"]["evidence"],
        "offline_replay"
    );
    assert_eq!(run(observed.clone()).unwrap(), observed);
}

#[test]
fn free_running_host_time_never_becomes_a_fabric_tick() {
    let mut t = trace();
    for row in t["steps"].as_array_mut().unwrap() {
        row["consumed_tick"] = Value::Null;
    }
    let obs = run(t).unwrap();
    assert!(obs["steps"][1]["consumed_tick"].is_null());
    assert_eq!(obs["steps"][1]["inferred_gap_ticks"], 8);
}

#[test]
fn first_gap_precedes_later_frame_error_and_truncation_is_detected() {
    for (field, actual, kind) in [
        ("exchange_index", 2, "missing exchange"),
        ("exchange_index", 0, "duplicate exchange"),
        ("consumed_tick", 1, "duplicate fabric tick"),
        ("consumed_tick", 0, "out-of-order fabric tick"),
        ("consumed_tick", 3, "missing fabric tick"),
    ] {
        let mut t = trace();
        t["steps"][1][field] = json!(actual);
        t["steps"][1]["response"] = json!([]);
        assert!(run(t).unwrap_err().to_string().contains(kind));
    }
    let mut t = trace();
    t["steps"].as_array_mut().unwrap().pop();
    assert_eq!(run(t).unwrap_err().to_string(), "missing exchange 1");
}

#[test]
fn resets_and_multilane_schedules_are_explicit() {
    let mut t = trace();
    t["steps"][1]["consumed_tick"] = json!(0);
    t["manifest"]["plan"]["reset_before"] = json!([0, 1]);
    run(t).unwrap();
    let mut t = trace();
    t["manifest"]["plan"]["expected_ticks"] = json!([1, 10]);
    assert!(run(t.clone()).is_err());
    t["steps"][1]["consumed_tick"] = json!(10);
    run(t).unwrap();
}

#[test]
fn malformed_frames_or_changed_inputs_do_not_produce_a_trace() {
    for field in ["request", "response"] {
        let mut t = trace();
        t["steps"][0][field].as_array_mut().unwrap().pop();
        assert!(run(t).is_err());
    }
    let mut t = trace();
    t["steps"][0]["request"][1] = json!(1);
    assert!(run(t).unwrap_err().to_string().contains("digest"));
    let mut t = trace();
    t["manifest"]["schema"] = json!("future");
    assert!(run(t).is_err());
}

#[test]
fn v4_checks_both_crcs_and_echoed_id() {
    let mut t = trace();
    t["manifest"]["plan"]["protocol"] = json!("v4");
    let make = |id| {
        let mut response = vec![170, 4, 0, 36, 0, 0, 0, 7];
        response.resize(44, 0);
        response.extend(crc16_ccitt_false(&response[1..]).to_be_bytes());
        Frames {
            request: encode_request_v4(&DenseQ88Layout::silicon_bridge_v3(), id, &[0.; 16])
                .unwrap(),
            response,
        }
    };
    for case in 0..4 {
        let mut runner =
            Runner::new(serde_json::from_value(t["manifest"]["plan"].clone()).unwrap()).unwrap();
        let mut frames = make(if case == 1 { 8 } else { 7 });
        if case == 2 {
            frames.request[9] ^= 1;
        }
        if case == 3 {
            frames.response[9] ^= 1;
        }
        let result = runner.observe(Sample {
            exchange_index: 0,
            host_elapsed_us: 0,
            consumed_tick: None,
            frames,
        });
        assert_eq!(result.is_ok(), case == 0);
    }
}

struct Peer(bool);
struct Session(u64);

impl StepTransport for Peer {
    type Session = Session;
    fn negotiate(&mut self) -> io::Result<Option<Session>> {
        Ok(self.0.then_some(Session(0)))
    }
}
impl StepSession for Session {
    fn advance(&mut self, _: &[f32; 16]) -> io::Result<(u64, Frames)> {
        self.0 += 1;
        let mut request = vec![0; 33];
        request[0] = 170;
        Ok((
            self.0,
            Frames {
                request,
                response: vec![0; 36],
            },
        ))
    }
}

#[test]
fn no_peer_or_no_negotiation_cannot_complete_an_experiment() {
    let t = trace();
    let plan = || serde_json::from_value::<Plan>(t["manifest"]["plan"].clone()).unwrap();
    let mut runner = Runner::new(plan()).unwrap();
    let inputs = [[0.; 16]; 2];
    assert!(runner.run_stepped(&mut Peer(false), &inputs).is_err());
    assert_eq!(runner.next_index(), 0);
    let provenance = serde_json::from_value(t["manifest"]["provenance"].clone()).unwrap();
    assert!(runner.finish(&provenance).is_err());
    let mut runner = Runner::new(plan()).unwrap();
    runner.run_stepped(&mut Peer(true), &inputs).unwrap();
    let trace = runner.finish(&provenance).unwrap();
    assert_eq!(trace["steps"][1]["consumed_tick"], 2);
    assert_eq!(trace["manifest"]["physical_parity"], "pending");
}
