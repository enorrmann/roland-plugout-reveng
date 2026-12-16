# `bmc_edsl` Programmer's Guide

A high-level guide to writing DSP segments in the `bmc_edsl` Rust eDSL (`src/edsl.rs`).

---

## 1. Minimal File Boilerplate

A DSP kernel is a normal Rust function returning a `Kernel` built inside `build_kernel`:

```rust
use bmc_edsl::prelude::*;

pub fn my_gain() -> Kernel {
    build_kernel("my_gain", |k| {
        // 1. Declare I/O, parameter, and state slots
        let in_l  = k.slot(0x2030);
        let out_l = k.slot(0x2032);
        let gain  = k.slot(0xc1f4);

        // 2. Describe sample-rate DSP math (builds an SSA graph at runtime)
        let y = (in_l.get() * gain.get()).round();

        // 3. Store outputs / updated state
        out_l.set(y);
    })
}
```

To compile and test a new kernel:
1. Place it in `examples/` (or a crate depending on `bmc_edsl`).
2. Wire a test in `tests/end_to_end.rs` (`export_kernel` → `sched/cpsat_sched.py` → `sched/emit_asm.py`), or run it on the host interpreter via `bmc_edsl::interp::run_kernel`.

---

## 2. Slots vs. Poked Immediates

| Concept | Where It Lives | DSP Access | ARM Host Access | When to Use |
|---|---|---|---|---|
| **Slot** (`Slot`, `Ring`) | Data memory banks (`DT0`, `DT1`, `IOMD`, `MXM`, `DPC`, `ENV`) | Read & write via `ld` / `st` (costs a `T` slot, bank port, and register) | `DPC` (Bank 5) & `ENV` (Bank 6) are ARM-writable; `DT0`/`DT1` (Banks 0/1) are **ARM read-only** | Persistent state (`DT0`), audio I/O (`DT1`/`MXM`/`IOMD`), and live ARM-updated parameters (`DPC`/`ENV`) |
| **Poked Immediate** (`Poked`) | Inline `#raw` constant inside **PRG RAM** instruction words | Read-only inline operand (zero `ld` cost, zero register pressure) | ARM patches PRG halfwords in-place using the `PokedImm` relocation table (`16`/`24`/`32`-bit BMC RAW) | Filter/polynomial/mix coefficients that are constant per sample but rewritten by ARM on patch/FX changes |

---

## 3. Developer-Visible API Reference (`src/edsl.rs`)

### Kernel Entry & Storage Declarations (`KernelBuilder`)
Symbolic allocation functions require `1 <= N <= 65535` and are resolved to disjoint bank addresses by `System::link()`.

| Function | Description | Constraints / Nuances |
|---|---|---|
| `build_kernel(name, f)` | Build and return a complete SSA `Kernel` from the closure `f(&mut KernelBuilder)`. | Panics if nested inside another `build_kernel` call; `Sig` handles cannot escape. |
| `k.slot(flat_addr)` | Bind a `Slot` to a fixed 16-bit DSP flat address (`bank<<13 \| offset`). | Use for 1:1 stock segment ports or fixed hardware endpoints (`0x0080`, `0x2030`, `0x6020`, `0xa000`, `0xc1f4`). |
| `k.bank0_ring(addrs)` | Bind a `Ring<N>` to `N` fixed Bank-0 (`DT0`) addresses. | Bank 0 hardware auto-shifts addresses by `+1` every 44.1 kHz sample tick. |
| `k.state(name)` | Declare 1 relocatable persistent state `Slot`. | Resolved by `System::link()`. |
| `k.state_array::<N>(name)` | Declare `N` contiguous relocatable persistent state `Slot`s. | `1 <= N <= 65535`. |
| `k.state_ring::<N>(name)` | Declare a relocatable `Ring<N>` in ring-shifted Bank-0 state memory. | `1 <= N <= 65535`; auto-shifts `+1` per sample. |
| `k.param(name)` | Declare 1 relocatable live parameter `Slot` (`DPC` / `ENV`). | ARM-writable at runtime. |
| `k.scratch(name)` | Declare 1 relocatable temporary scratch `Slot`. | For intra-frame scratch; not guaranteed across unrelated kernels. |
| `k.table::<N>(name)` | Declare `N` contiguous relocatable lookup-table `Slot`s. | `1 <= N <= 65535`. |
| `k.bus_in::<N>(name)` | Declare `N` relocatable input bus `Slot`s (e.g. stereo `N = 2`). | Bound by `System::add_instance` / `add_pair_instances`. |
| `k.bus_out::<N>(name)` | Declare `N` relocatable output bus `Slot`s. | Bound by `System::add_instance` / `add_pair_instances`. |
| `k.io_in(name)` | Shorthand for a single-channel `BusIn` input `Slot` (`bus_in::<1>(name)[0]`). | — |
| `k.io_out(name, val)` | Shorthand writing `val` to a single-channel `BusOut` `Slot`. | — |

### Slot & Ring Access (`Slot`, `Ring<N>`)

| Function | Description | Constraints / Nuances |
|---|---|---|
| `slot.mem_ref()` | Return the underlying `MemRef` (fixed or symbolic) of a `Slot`. | — |
| `slot.get()` | Load the current value of `slot` into a `Sig`. | Respects per-bank read limits (`<= 2`/cycle on Banks `0/1/3/6`, `<= 1`/cycle on Bank `5` `DPC`). |
| `slot.set(v)` | Store `v` into `slot`. | Respects per-bank write limits (`<= 2`/cycle); same-bundle `ALU \| st` stores the pre-instruction register value. |
| `slot.set_if(cond, v)` | Conditionally store `v` into `slot` when `cond` is true. | Lowers to a `cond`-unit skip mask; `cond` must come from a prior comparison. |
| `ring.tap(idx)` | Load element `idx` (`0..N`) from the delay ring. | Panics if `idx >= N`. |
| `ring.push(v)` | Write `v` into the ring head (`refs[0]`). | Hardware shifts Bank 0 by `+1` between samples. |
| `ring.push_if(cond, v)` | Conditionally write `v` into the ring head when `cond` is true. | Lowers to a `cond`-unit skip mask. |

### Constants, Immediates & Runtime-Poked Immediates
Plain `f64` literals convert automatically via `IntoSig`. BMC RAW format represents values in `[-16.0, +16.0)` across 4 exponent bands (`e = 0..3`).

| Function | Description | Constraints / Nuances |
|---|---|---|
| `imm16(v)` | Create a 16-bit BMC RAW immediate `Sig` nearest to `v`. | Truncates low 16 bits of 32-bit RAW; lowest precision, smallest encoding. |
| `imm24(v)` | Create a 24-bit BMC RAW immediate `Sig` nearest to `v`. | Truncates low 8 bits of 32-bit RAW. |
| `imm32(v)` | Create a full 32-bit BMC RAW immediate `Sig` nearest to `v`. | Largest encoding (4 extra bytes in bundle); cannot co-issue if bundle slot bytes overflow. |
| `word(raw)` | Create an exact 32-bit BMC RAW immediate from raw bit pattern `raw: u32`. | Preserves non-canonical ROM encodings. |
| `k.poked16(name, default)` | Declare a 16-bit runtime-poked immediate in PRG RAM. | Read-only to DSP; ARM patches PRG RAM via `PokedImm` relocation. |
| `k.poked24(name, default)` | Declare a 24-bit runtime-poked immediate in PRG RAM. | Read-only to DSP; ARM patches PRG RAM via `PokedImm` relocation. |
| `k.poked32(name, default)` | Declare a 32-bit runtime-poked immediate in PRG RAM. | Read-only to DSP; ARM patches PRG RAM via `PokedImm` relocation. |
| `k.poked(name, width, default, off)` | Declare a runtime-poked immediate with explicit `ImmWidth` and optional `stock_word_offset`. | Used when matching/lifting stock relocation offsets. |

### Arithmetic & Multiply-Accumulate (`Sig`, `mac`, `mac_half`)
`Sig` implements `+`, `-`, `*`, and unary `-` (also with `f64`, `DspWord`, `Poked`), and intentionally omits `PartialEq`/`Eq` so `a == b` fails at compile time.

| Function | Description | Constraints / Nuances |
|---|---|---|
| `sig.round()` | Quantization/fusion barrier forcing writeback rounding before downstream ops. | Prevents adjacent `+`/`*` from fusing into a wider Q63.64 MAC tree. |
| `mac(p1, neg_p1, w, p2)` | Explicit MAC expression computing `(±p1 + w + p2)`. | Escape hatch when automatic fusion doesn't pick the desired MAC shape. |
| `mac_half(p1, neg_p1, w, p2)` | Explicit halved MAC expression computing `(±p1 + w + p2) * 0.5`. | Uses `D >= 8` `/2` product bus; currently requires `p2` (`op1 >= 4`) on hardware. |

### Unit B: Bounds, Shifts, Bitwise & Waveshaping (`Sig`)

| Function | Description | Constraints / Nuances |
|---|---|---|
| `sig.abs()` | Compute absolute value `\|sig\|`. | Lowers to `ph_abs` (1 cycle). |
| `sig.min(y)` | Compute minimum `min(sig, y)`. | `y` can be `Sig`, `f64`, or `Poked`. |
| `sig.max(y)` | Compute maximum `max(sig, y)`. | Automatically fuses `sig.abs().max(y)` into 1-cycle `absy`/`absyi` (`max(\|x\|, y)`). |
| `sig.clamp(lo, hi)` | Clamp `sig` to `[lo, hi]` via `max(lo).min(hi)`. | 2 ops (`max` + `min`); use `clamp_unit()` for `[-1, 1]` in 1 op. |
| `sig.shl(n)` | Scale `sig` by `2^n` (left shift). | Hardware shift range `0..=15`. |
| `sig.shr(n)` | Scale `sig` by `2^-n` (right shift). | Hardware shift range `0..=15`. |
| `sig.ldexp(exp)` | Scale `sig` by `2^trunc(exp)` using a runtime `Sig` exponent. | Exponent is truncated to integer. |
| `sig.bit_and(y)` | Bitwise AND of raw 32-bit BMC words (`sig & y`). | Operates on raw 32-bit representation, not IEEE-754. |
| `sig.bit_andn(y)` | Bitwise AND-NOT (`sig & !y`). | Operates on raw 32-bit representation. |
| `sig.bit_or(y)` | Bitwise OR (`sig \| y`). | Operates on raw 32-bit representation. |
| `sig.bit_orn(y)` | Bitwise OR-NOT (`sig \| !y`). | Operates on raw 32-bit representation. |
| `sig.bit_xor(y)` | Bitwise XOR (`sig ^ y`). | Operates on raw 32-bit representation. |
| `sig.bit_xnor(y)` | Bitwise XNOR (`!(sig ^ y)`). | Operates on raw 32-bit representation. |
| `sig.bic(y)` | Bit-clear / immediate-passthrough (`bic` hardware op). | Often used in stock code to load/mask constants. |
| `sig.clamp_unit()` | Phase-domain unit clamp `clamp(sig, -1.0, 1.0)` (`ph_clamp`). | 1 cycle; use instead of `.clamp(-1.0, 1.0)`. |
| `sig.wrap()` | Phase-domain sawtooth wrap into `[-1.0, 1.0)` (`ph_wrap`). | 1 cycle. |
| `sig.tri()` | Phase-domain triangle fold (`ph_tri`). | 1 cycle. |
| `sig.mod2()` | Phase-domain modulo-2 (`ph_mod2`). | 1 cycle. |
| `sig.floor()` | Round `sig` toward `-infinity` (`floor`). | 1 cycle. |
| `sig.ceil()` | Round `sig` toward `+infinity` (`ceil`). | 1 cycle. |
| `sig.sign()` | Extract sign of `sig` (`sign`). | 1 cycle. |

### Division, Splits & DSP6-Only Special Function Units (`Sig`, `KernelBuilder`)
All `recip_seed`, `sqrt_split`, `exp_split`, `log2_split`, and `dsp6_env_*` ops require **DSP6 (`DSPM`)** and will fail `System::link()` if placed on `DSP0..5`.

| Function | Description | Constraints / Nuances |
|---|---|---|
| `sig.frexp()` | Split `sig` into `(mantissa, exponent)` (`frexp`). | 2 outputs (`rD`, `rD+1`). |
| `sig.div_seed(den)` | Initial reciprocal seed step for division (`divseed`), returning `(d, d1, y)`. | 3 outputs; pair with 3× `Sig::newton` for full precision. |
| `Sig::newton(d, d1, y)` | One Newton-Raphson refinement step (`newton`), returning `(d*d1, 2 - d1*y, d1*y)`. | 3 outputs; consumes both multipliers (`mul_units = 2`). |
| `sig.div(den)` | Full 4-instruction hardware division (`div_seed` + 3× `Sig::newton`). | Costs 4 cycles sequentially; avoid inside tight inner loops if `recip_seed` (DSP6) or pre-inverted params work. |
| `sig.recip_seed()` | Hardware reciprocal seed (`recipseed`), returning 3 split values. | **DSP6 only**; both `rD` and `rD+1` ready at `delta = 1`, 1/cycle pipelined. |
| `sig.sqrt_split()` | Hardware square-root split (`sqrtsplit`), returning 3 split values. | **DSP6 only**; ready at `delta = 1`, 1/cycle pipelined. |
| `sig.exp_split()` | Hardware base-2 exponential split (`expsplit`), returning 2 split values. | **DSP6 only**; ready at `delta = 1`, 1/cycle pipelined. |
| `sig.log2_split()` | Hardware base-2 logarithm split (`log2split`), returning 2 split values. | **DSP6 only**; ready at `delta = 1`, 1/cycle pipelined. |
| `k.dsp6_env_write(ch, reg, v)` | Write `v` to DSP6 envelope hardware channel `ch` register `reg`. | **DSP6 only**; side-effecting peripheral write. |
| `k.dsp6_env_write_if(cond, ch, reg, v)` | Conditionally write `v` to DSP6 envelope channel `ch` register `reg`. | **DSP6 only**; predicated via `cond` unit. |

### Delay Taps, Biquad Helpers & Opaque Escape Hatches

| Function | Description | Constraints / Nuances |
|---|---|---|
| `k.delay_tap1(hreg, addr)` | Request 1-word IDM/EDM delay-memory tap via `hreg` at `addr` and return it. | Uses Bank-2 `ldb2_8a` load; `hreg` (`H4..H7`) is set before `tapreq`. |
| `k.delay_tap3(hreg, addr)` | Request 3-word interpolated delay-memory tap `(s0, s1, frac)` via `hreg` at `addr`. | Uses 3 Bank-2 `ldb2_8a` loads (`4000..4002`). |
| `BiquadState::at(k, addrs)` | Bind a Direct-Form-I biquad state `[x1, x2, y1, y2]` to 4 fixed addresses. | — |
| `BiquadState::alloc(k, prefix)` | Allocate 4 symbolic Bank-0 state slots for a Direct-Form-I biquad. | Resolved by `System::link()`. |
| `biquad.step_df1(x, &coeffs)` | Compute 1 Direct-Form-I biquad step `b0*x + b1*x1 + b2*x2 + a1*y1 + a2*y2` and update state. | Leaves output unfused (call `.round()` if quantizing before next stage). |
| `k.opaque(tag, raw_words, inputs, n_out)` | Emit unbridged raw instruction words returning `n_out` `Sig` outputs. | Escape hatch only; disables fusion/scheduling freedom. |
| `k.opaque_void_if(cond, tag, raw_words, inputs)` | Conditionally emit a side-effecting raw instruction with `0` outputs. | `n_out` is fixed at 0 so SSA values cannot be uninitialized. |

### Comparisons, Predication & Control Flow (`Cond`, `select`, `branch`)

| Function | Description | Constraints / Nuances |
|---|---|---|
| `sig.cmp_in(y, group, cc)` | Compare `sig` against `y` (`cmp` + `setflags`), returning a `Cond` on `group`/`cc`. | Mutates hardware condition flags (`FlagGroup::G0..G3`). |
| `sig.gt(y)` | Compare `sig > y` on `FlagGroup::G1`, returning `Cond`. | Same flag-group mutation rules as `cmp_in`. |
| `sig.ge(y)` | Compare `sig >= y` on `FlagGroup::G1`, returning `Cond`. | Same flag-group mutation rules as `cmp_in`. |
| `sig.lt(y)` | Compare `sig < y` on `FlagGroup::G1`, returning `Cond`. | Same flag-group mutation rules as `cmp_in`. |
| `sig.le(y)` | Compare `sig <= y` on `FlagGroup::G1`, returning `Cond`. | Same flag-group mutation rules as `cmp_in`. |
| `sig.eq(y)` | Compare `sig == y` on `FlagGroup::G1`, returning `Cond`. | Same flag-group mutation rules as `cmp_in`. |
| `cond.not()` | Invert a `Cond` predicate without re-running `cmp`. | Free (encoded in `cond` unit polarity). |
| `select(cond, on_true, on_false)` | Branchless conditional selection returning `on_true` or `on_false`. | Evaluates both inputs; prefer over `branch_val` when arms have no side effects. |
| `k.branch(cond, on_true, on_false)` | Emit a multi-block void CFG branch (`jmp` + merge block). | Closures must be `'static` (use `move` with `Copy` handles: `Sig`, `Slot`, `Ring`, `Poked`). |
| `k.branch_val(cond, on_true, on_false)` | Emit a value-returning multi-block CFG branch merged via an SSA block parameter. | Closures must be `'static`; use when arms have side effects (`set`, `push`, etc.). |

---

## 4. How Rust Translates to Scheduled Microcode

1. **Lazy expression fusion:** Writing `a * c0 + b * c1 + acc` builds an expression DAG. Without `.round()`, `edsl.rs` fuses sum-of-products into single `mac_p1` / `mac_p1w*` / `mac_p1p2*` / `mad` / `ymacd` instructions (in full Q63.64 internal precision). Calling `.round()` inserts an `Expr::Barrier`, forcing a rounded register result at that point.
2. **Register pressure & spilling (`src/sched_export.rs`):** The BMC DSP has 8 general registers (`r0..r7`). If live values exceed 8, Belady rematerialization/spilling automatically recomputes cheap constants/loads or spills to scratch before scheduling.
3. **VLIW packing (`sched/cpsat_sched.py` → `sched/emit_asm.py`):** CP-SAT packs independent ops into multi-unit bundles (`M, A, B, T, C`) subject to hardware constraints:
   - Shared **2-multiplier budget** across `M` and `A` (`sum(mul_units) <= 2` per cycle: 2-product MACs cannot co-issue with `mul`/`mad`/`ymacd`).
   - Per-bank transfer port limits: `<= 2` reads and `<= 2` writes per cycle on Banks `0/1/3/6`, and `<= 1` read per cycle on Bank `5` (`DPC`).
   - Slot-array byte-start limits and `asm.py` assembly using `quarantine = "off"` (`exact`/`measured` variants only).

---

## 5. What Must Be Avoided

- **No Rust `if`/`for`/`while` on `Sig` values:** Rust control flow runs on the host while *building* the kernel, not on the DSP. Use `select`, `set_if`, `k.branch`, or `k.branch_val` for runtime conditions. (Static Rust `for` loops over fixed arrays/channels *are* fine and unroll cleanly.)
- **Don't omit `.round()` on stage boundaries:** Fusing across a rounding point changes intermediate precision; keep `.round()` wherever the algorithm (or stock kernel) quantizes before clamping, multiplying, or storing.
- **Don't hoard >8 live `Sig`s unnecessarily:** Keeping many intermediate values live across unrelated stages forces spills/remats and hurts bundle density.
- **Don't use DSP6-only ops on DSP0–5:** `recip_seed`, `sqrt_split`, `exp_split`, `log2_split`, and `dsp6_env_write` only exist on DSP6 (`System::link()` checks core capabilities).
- **Avoid `k.opaque(...)` for normal code:** Only use it as a temporary escape hatch for unbridged hardware ops; it blocks optimization and scheduling freedom.

---

## 6. Worked Optimization Example: Stereo Direct-Form-I Biquad

A stereo Direct-Form-I biquad computes $y = b_0 x + b_1 x_1 + b_2 x_2 + a_1 y_1 + a_2 y_2$ per channel. Below is the **exact** measured difference between a naive eDSL implementation and an optimized one targeting DSP4.

### Naive Implementation (52 ops, 11 cycles, 97 halfwords, peak live 5)

```rust
let (in_l, in_r) = (k.slot(0x2030), k.slot(0x2031));
let (out_l, out_r) = (k.slot(0x2032), k.slot(0x2033));
let (b0, b1, b2, a1, a2) = (k.slot(0xc000), k.slot(0xc001), k.slot(0xc002), k.slot(0xc003), k.slot(0xc004));
let (lx1, lx2, ly1, ly2) = (k.slot(0x0080), k.slot(0x0081), k.slot(0x0082), k.slot(0x0083));
let (rx1, rx2, ry1, ry2) = (k.slot(0x0084), k.slot(0x0085), k.slot(0x0086), k.slot(0x0087));

let xl = in_l.get();
let l_p0 = (xl * b0.get()).round();
let l_p1 = (lx1.get() * b1.get()).round();
let l_p2 = (lx2.get() * b2.get()).round();
let l_p3 = (ly1.get() * a1.get()).round();
let l_p4 = (ly2.get() * a2.get()).round();
let yl = ((((l_p0 + l_p1).round() + l_p2).round() + l_p3).round() + l_p4).round();
lx2.set(lx1.get()); lx1.set(xl); ly2.set(ly1.get()); ly1.set(yl); out_l.set(yl);
// ...same pattern repeated for right channel...
```

**Why it packs poorly (actual emitted schedule):**
```text
 0: ld r1, [2031]@0 | ld r7, [c000]@1 | ld r6, [0084]@2 | ld r0, [c001]@3 | ld r5, [0084]@4
 1: mul r4, r1, r7 | mul r6, r6, r0 | ld r7, [c000]@0 | ld r2, [0080]@1 | ld r3, [0085]@2 | ld r0, [c002]@3 | st r1, [0084]@4
 2: addxy r5, r4, r6 | mul r1, r3, r0 | ld r0, [2030]@0 | ld r6, [c001]@1 | ld r4, [0081]@2 | ld r3, [0080]@3 | st r5, [0085]@4
 3: mul r6, r0, r7 | mul r3, r2, r6 | ld r7, [c002]@0 | st r3, [0081]@1 | st r0, [0080]@2 | ld r0, [0086]@3 | ld r2, [c003]@4
 ... (8 more cycles of separate `mul`, `addxy`, and `ld [c00x]`/`ld [008x]`) ...
10: st r4, [0082]@0 | st r4, [2032]@1 | st r6, [0086]@2 | st r6, [2033]@3
```
1. **Over-rounding blocks MAC fusion:** Calling `.round()` after every `*` and `+` forces **10 `mul` + 8 `addxy`** instructions instead of 2-product MACs.
2. **Coefficients in `ENV` slots (`c000..c004`):** Forces **10 `ld [c00x]`** loads across both channels (throttled by Bank 6's `<= 2` reads/cycle cap).
3. **Duplicate `.get()` calls:** Re-calling `lx1.get()` / `ly1.get()` for the delay-line shift emits redundant Bank-0 loads (`ld r6, [0084] | ld r5, [0084]` in cycle 0).

---

### Optimized Implementation (26 ops, 8 cycles, 78 halfwords, peak live 6)

```rust
let (in_l, in_r) = (k.slot(0x2030), k.slot(0x2031));
let (out_l, out_r) = (k.slot(0x2032), k.slot(0x2033));
let c = BiquadCoeffs {
    b: [k.poked32("b0", 1.0), k.poked32("b1", 0.0), k.poked32("b2", 0.0)],
    a: [k.poked32("a1", 0.0), k.poked32("a2", 0.0)],
};
let st_l = BiquadState::at(k, [0x0080, 0x0081, 0x0082, 0x0083]);
let st_r = BiquadState::at(k, [0x0084, 0x0085, 0x0086, 0x0087]);

let yl = st_l.step_df1(in_l.get(), &c).round();
let yr = st_r.step_df1(in_r.get(), &c).round();
out_l.set(yl);
out_r.set(yr);
```

**Emitted VLIW schedule (8 cycles total, −50% IR ops, −27% cycles, −20% code size):**
```text
 0: ld r6, [2030]@0 | ld r5, [0080]@1 | ld r4, [2031]@2 | ld r3, [0084]@3
 1: mac_p1wc3 r0, r4, #raw.30000000@10:32, #raw.00000000@6:32, r3 | ld r1, [0085]@1 | ld r2, [0086]@2
 2: mac_p1p2c3 r0, r1, #raw.00000000@10:32, #raw.00000000@6:32, r2, r0 | st r6, [0080]@1 | st r3, [0085]@2
 3: ld r3, [0081]@0 | st r4, [0084]@1
 4: mac_p1wc3 r1, r6, #raw.30000000@10:32, #raw.00000000@6:32, r5 | ld r4, [0082]@1 | st r5, [0081]@2
 5: mac_p1p2c3 r7, r3, #raw.00000000@10:32, #raw.00000000@6:32, r4, r1 | ld r3, [0083]@1 | ld r1, [0087]@2
 6: mad r7, r3, #raw.00000000@4:32 | mad r0, r1, #raw.00000000@8:32 | st r4, [0083]@0 | st r2, [0087]@1
 7: st r7, [0082]@0 | st r0, [0086]@1 | st r7, [2032]@2 | st r0, [2033]@3
```
1. **Expression fusion:** Leaving out intermediate `.round()` lets each 5-tap biquad collapse into **3 instructions**: `mac_p1wc3` (`b0*x + b1*x1`) → `mac_p1p2c3` (`acc + b2*x2 + a1*y1`) → `mad` (`acc + a2*y2`), with a single `.round()` at the output.
2. **Poked immediates (`k.poked32`):** Zero coefficient `ld`s and zero registers spent on coefficients, while remaining ARM-patchable in PRG RAM.
3. **Dense multi-unit interleaving:** `BiquadState::step_df1` reads each state cell once (`<= 2` Bank-0 reads/cycle), overlaps state shifts (`st`) with MACs, packs both channels' final `mad`s (`1 + 1 = 2` multipliers) in cycle 6, and retires all 4 final stores (`2` Bank-0 + `2` Bank-1) in cycle 7.

