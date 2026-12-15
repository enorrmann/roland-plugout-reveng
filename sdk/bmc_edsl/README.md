# `bmc_edsl` — Rust eDSL + CP-SAT VLIW Compiler for the Roland BMC DSP

`bmc_edsl` compiles DSP kernels written in a typed Rust eDSL directly to certified BMC DSP VLIW microcode via:

```text
Rust eDSL (src/edsl.rs)
  -> Typed SSA IR + BMC RAW-domain interpreter (src/ir.rs, src/interp.rs)
  -> Register-pressure Belady remat/spill + ISA bridge lowering (src/sched_export.rs, isa_bridge.toml)
  -> OR-Tools CP-SAT VLIW scheduler (sched/cpsat_sched.py)
  -> Assembler + Cortex-M4F PokedImm relocation emitter (sched/emit_asm.py -> ../../asm/asm.py)
```

Every emitted instruction is validated against `../../asm/isa.json` with `quarantine = "off"` (certified `exact`/`measured` variants only, zero `raw` words).

## Prerequisites

- Rust toolchain (`cargo`)
- Python 3.10+ with `ortools` installed (e.g., `python3 -m venv .venv && .venv/bin/pip install ortools`, or set `BMC_EDSL_PYTHON=/path/to/python`).

## Running Tests

```bash
cd sdk/bmc_edsl
cargo test
```

This runs:
- `tests/bridge_and_examples.rs`: validates `isa_bridge.toml` against `../../asm/isa.json` (`quarantine="off"`) and builds/interprets the example kernels.
- `tests/end_to_end.rs`: runs the full Rust eDSL -> CP-SAT -> `asm.py` -> `disasm.py` round-trip pipeline on:
  - `examples/stereo_chorus_ladder.rs`
  - `examples/k845_comp.rs` (stock MC-101 DSP4 segment 845: **209 halfwords / 31 cycles**, vs stock 288 halfwords; verified bit-exact on live DSP4 silicon)
  - `examples/k1458_fx.rs` (stock MC-101 segment 1458: **1,217 halfwords / 134 cycles**, vs stock 1,316 halfwords / 148 cycles)
  - Register-pressure remat/spill and rolling-window CP-SAT scaling tests.
