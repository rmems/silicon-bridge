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
