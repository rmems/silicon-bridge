<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Consumer examples

These binaries use only the **public** `silicon-bridge` API. After Cargo
dependency resolution they run offline: no FPGA, no serial device, no private
paths, and no sibling checkouts — **except** `uart_host_smoke`,
`live_telemetry_loop`, and `replay_log`, which open a named serial port
when built with `--features uart` (maintainer Basys 3 evidence only; not
for default CI or casual `cargo run --example …`).

| Example | What it shows |
|---|---|
| `generic_mem_export` | Default **generic-dense-q88** path: 4×6 checked export, `write_generic`, negative weights, shape/non-finite/overflow errors |
| `dense_codec` | SiliconBridge v3 **example layout** and a host-only dense-8 frame (golden bytes, never opens a port) |
| `spikenaut_profile_export` | Opt-in synthetic 16-neuron bundle + signed readout under the historical `Spikenaut-v2` layout tag |
| `uart_host_smoke` | **Live UART** (`--features uart` only): one Basys 3 host-session exchange on an explicit port; see `scripts/smoke-hardware-uart.sh` |
| `live_telemetry_loop` | **Live UART** (`--features uart` only): continuous GPU telemetry → stimuli loop with JSONL logging; rotates one live lane per delivered sample (the SoC decodes only the lowest nonzero lane per frame); requires `SILICON_BRIDGE_PORT`, optional `STIMULUS_GAIN` |
| `replay_log` | **Live UART** (`--features uart` only): replays a recorded `live_telemetry_loop` JSONL capture back through the FPGA so on-chip STDP trains on a prior session; requires `SILICON_BRIDGE_PORT` and `REPLAY_LOG`, optional `REPLAY_LOOPS`, `TICK_MS` |
| `replay_experiment` | Offline validation and decoding of recorded UART frames into a silicon-hdl comparator trace |

```bash
cargo run --example generic_mem_export
cargo run --example dense_codec
cargo run --example spikenaut_profile_export
```

Do not pass `--features uart` to the offline examples above. Live UART is
limited to `uart_host_smoke`, `live_telemetry_loop`, `replay_log`, and the
maintainer smoke script documented in the README feature matrix.
The `ping()` method sends a real 16-channel stimulus and is not part of
these examples.

## Capture every live or replay response

Set `DUMP_FULL=1` for either UART example. Each successful host tick adds
`sent` (all 16 signed Q8.8 lane values), `resp.potentials`, `resp.spikes`
and `resp.switches` to the existing JSONL row. The lane values and potentials
are scaled JSON numbers. Wire word `0x0100` appears as `1.0`. The five-value `stim` array
remains the replay input. Count the true bits in `resp.spikes` to recover
the top-level `spikes` count. Index 0 corresponds to neuron 0. A silent
response has 16 false bits. Check `resp.switches & 0x4000` on each response
to see whether SW14 enabled learning at that observation.

Each invocation gets a `session` ID. Replay records the one-based `pass`
and keeps counting host ticks across passes. With `DUMP_FULL_INTERVAL=10`,
ticks 10, 20, … include the full response when successful. Other successes
retain the summary and session ID. A failed tick emits `poll_fail` or
`exchange_error` without a response. Full capture ends after an exchange failure because
SiliconBridge v3 replies have no request ID. The board can advance several fabric
ticks between replies. Capture uses the existing exchange and adds no UART
traffic. Leave `DUMP_FULL` unset for the original compact output.

## Bounded experiments (RM-2942)

Replay the two-frame synthetic fixture (the v3 golden transaction followed
by silence) without a board or UART feature. The test bank and bitstream
digests cover the ASCII strings `fixture bank` and `fixture bitstream`.

```bash
cargo run --example replay_experiment -- tests/golden/uart/experiment.json > observed.json
cargo test --test experiment
```

The offline reader checks the declared count, order, reset epochs, request
digest, wire framing and v4 CRCs and echoed IDs. It decodes the raw bytes
again and labels the result `offline_replay`. A v3 response has no integrity
field. A correctly sized stale or corrupt v3 reply may be indistinguishable
from a valid one.

### Record on a matching v3 board

Select the correct device and verify the programmed design and learning
switch (SW14 off) before sending stimuli. Configure `experiment.json` with
the actual bank files in order, bitstream, full HDL Git commit and a fresh
output path. Paths resolve from the working directory. The artifact hashes
document operator-supplied files. They cannot identify a flashed image.

```json
{
  "bank": ["parameters.mem", "parameters_weights.mem", "parameters_decay.mem", "parameters_output_weights.mem"],
  "bitstream": "spikenaut_soc.bit",
  "revision": "<full HDL commit digest>",
  "clock_source": "Basys 3 free-running divider",
  "output": "run-01.json",
  "plan": {
    "protocol": "v3", "frame_count": 16, "nominal_tick_us": 1000,
    "ticks_per_frame": 7, "reset_before": []
  }
}
```

```bash
EXPERIMENT_CONFIG=experiment.json REPLAY_LOG=inputs.mem LIVE_LOG=run-01.jsonl \
  cargo run --release --features uart --example replay_log -- COM3
```

For the [manual HDL fixture](https://github.com/rmems/silicon-hdl/blob/main/docs/supervisor-parity.md),
the operator controls reset and first-frame alignment. Each group of 16
hex words goes out exactly, including `7FFF`. The host waits at least
500 us before each request, after the previous reply. Scheduling and
logging overhead can change the cadence. No reset or step command is sent.
Use `reset_before: [0]` only for a confirmed reset immediately before the
first exchange. Serial capture accepts a single epoch.

Alternatively set `REPLAY_LOG` to a single JSONL session with contiguous
one-based host ticks. Experiment replay rejects event rows and gaps and
uses all 16 `sent` lanes when available. Otherwise it pads `stim` with
eleven zeros. Set `frame_count` to the total across all passes. For live
GPU input use `live_telemetry_loop` with the same configuration and a new
`LIVE_LOG`. It stops after `frame_count` successful exchanges. Both paths
force full JSONL logging, require fresh output paths and keep the trace
in memory until complete. A failed exchange ends capture without retry.
An interrupted experiment can leave a partial log. Only a completed trace
is published at the requested path.

### Interpret the trace

The `silicon-bridge/experiment-v1` manifest hashes the ordered concatenation
of raw requests with SHA-256. Each zero-based `exchange_index` maps to one
`steps` entry in [parity_compare.py](https://github.com/rmems/silicon-hdl/blob/main/scripts/parity_compare.py)
format. Potentials are signed raw Q8.8 words, bit 0 of `spike_word` is
neuron 0, and `aux_word` contains the returned switches. The LED-only
output class is unobserved.

`host_elapsed_us` is monotonic host time. With no board tick counter,
`consumed_tick` is null and `inferred_gap_ticks` estimates intervening periods
from successive host arrivals, including transport delay. Physical parity
stays pending. For independently ticked fixtures, `ticks_per_frame` checks
the stride within each epoch. An optional `plan.expected_ticks` array
checks variable schedules such as multi-lane drains. It never supplies
missing observations. Only an adapter that successfully negotiates
[`StepTransport`](https://github.com/rmems/silicon-hdl/issues/121) can run
explicit steps. The stock serial examples remain free-running.
