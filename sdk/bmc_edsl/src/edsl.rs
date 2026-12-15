use std::cell::RefCell;
use std::ops::{Add, Mul, Neg, Sub};

use crate::ir::{
    BitOp, Block, BlockId, CondCode, CondPred, CoreKind, FlagGroup, HReg, Inst, InstId,
    JumpTarget, Kernel, MacTerm, MemAddr, MemBank, MemRef, Op, Operand, PokedDecl, PokedId,
    RingShift, SlotRole, SymSlotDecl, SymSlotId, TapWidth, Terminator, ValueId,
};
use crate::numfmt::{DspWord, ImmWidth};

// Condition-code IDs passed to `HardwareHooks::eval_cond` (replace with your
// measured `re/dspcsweep.py` 5-bit `cc` indices for FlagGroup::G1).
pub const CC_G1_GT: CondCode = CondCode(1);
pub const CC_G1_GE: CondCode = CondCode(2);
pub const CC_G1_LT: CondCode = CondCode(3);
pub const CC_G1_LE: CondCode = CondCode(4);
pub const CC_G1_EQ: CondCode = CondCode(5);

thread_local! {
    static CTX: RefCell<Option<BuilderState>> = const { RefCell::new(None) };
}

fn with_ctx<R>(f: impl FnOnce(&mut BuilderState) -> R) -> R {
    CTX.with(|cell| {
        let mut guard = cell.borrow_mut();
        f(guard.as_mut().expect("bmc_edsl ops must run inside `build_kernel`"))
    })
}

struct CtxGuard;
impl Drop for CtxGuard {
    fn drop(&mut self) {
        CTX.with(|cell| *cell.borrow_mut() = None);
    }
}

/// Build, canonically lower, and validate a BMC-IR `Kernel`.
pub fn build_kernel(name: &str, f: impl FnOnce(&mut KernelBuilder)) -> Kernel {
    let state = BuilderState::new(name);
    CTX.with(|cell| {
        assert!(cell.borrow().is_none(), "nested `build_kernel` calls are not supported");
        *cell.borrow_mut() = Some(state);
    });
    let _guard = CtxGuard;
    let mut kb = KernelBuilder;
    f(&mut kb);
    let state = CTX.with(|cell| cell.borrow_mut().take().unwrap());
    Lowerer::new(state).lower()
}

// =============================================================================
// Standard DSP Combinators (Plain Rust Functions Over `Sig` / `Slot` / `Poked`)
// =============================================================================

/// Runtime-poked Direct-Form-I biquad coefficients (`b0, b1, b2`, `a1, a2`).
#[derive(Copy, Clone, Debug)]
pub struct BiquadCoeffs {
    pub b: [Poked; 3],
    pub a: [Poked; 2],
}

/// Direct-Form-I biquad state (`[x1, x2, y1, y2]`) stored in 4 slots.
#[derive(Copy, Clone, Debug)]
pub struct BiquadState {
    pub x1: Slot,
    pub x2: Slot,
    pub y1: Slot,
    pub y2: Slot,
}

impl BiquadState {
    /// Bind a biquad state to 4 fixed flat addresses `[x1, x2, y1, y2]`.
    pub fn at(k: &mut KernelBuilder, addrs: [u16; 4]) -> Self {
        Self {
            x1: k.slot(addrs[0]),
            x2: k.slot(addrs[1]),
            y1: k.slot(addrs[2]),
            y2: k.slot(addrs[3]),
        }
    }

    /// Allocate 4 symbolic Bank-0 state slots for a clean-slate biquad.
    pub fn alloc(k: &mut KernelBuilder, prefix: &str) -> Self {
        let s = k.state_array::<4>(prefix);
        Self { x1: s[0], x2: s[1], y1: s[2], y2: s[3] }
    }

    /// Direct-Form-I step: `y = b0*x + b1*x1 + b2*x2 + a1*y1 + a2*y2`.
    pub fn step_df1(&self, x: Sig, c: &BiquadCoeffs) -> Sig {
        let x1 = self.x1.get();
        let x2 = self.x2.get();
        let y1 = self.y1.get();
        let y2 = self.y2.get();
        let y = x * c.b[0] + x1 * c.b[1] + x2 * c.b[2] + y1 * c.a[0] + y2 * c.a[1];
        self.x2.set(x1);
        self.x1.set(x);
        self.y2.set(y1);
        self.y1.set(y);
        y
    }
}

pub mod prelude {
    pub use super::{
        BiquadCoeffs, BiquadState, Cond, IntoSig, KernelBuilder, MacArg, Poked, Ring, Sig, Slot,
        build_kernel, imm16, imm24, imm32, mac, mac_half, select, word,
    };
    pub use crate::ir::{FlagGroup, HReg, Kernel, MemBank};
    pub use crate::numfmt::{DspWord, ImmWidth};
}

// =============================================================================
// Public Handle Types & Helpers
// =============================================================================

/// Symbolic DSP signal handle. Intentionally does NOT implement `PartialEq`/`Eq`
/// so `a == b` fails at compile time instead of comparing arena IDs at host time.
#[must_use = "DSP signal expression is unused; wire it to a store, output, or downstream op"]
#[derive(Copy, Clone, Debug)]
pub struct Sig(u32);

impl Sig {
    /// Pre-seeded node 0 (`0.0`) and node 1 (`1.0`) in every `BuilderState`.
    pub const ZERO: Self = Self(0);
    pub const ONE: Self = Self(1);
}

#[must_use = "runtime-poked immediate handle is unused"]
#[derive(Copy, Clone, Debug)]
pub struct Poked(PokedId);

#[must_use = "memory slot handle is unused"]
#[derive(Copy, Clone, Debug)]
pub struct Slot(MemRef);

#[must_use = "Bank-0 ring buffer handle is unused"]
#[derive(Copy, Clone, Debug)]
pub struct Ring<const N: usize> {
    refs: [MemRef; N],
}

/// Hardware condition predicate. Intentionally does NOT implement `PartialEq`/`Eq`.
#[must_use = "condition predicate is unused; pass to `select`, `set_if`, or `branch`"]
#[derive(Copy, Clone, Debug)]
pub struct Cond(CondPred);

impl Cond {
    pub fn not(self) -> Self {
        Self(CondPred { cc: self.0.cc, negate: !self.0.negate })
    }
}

/// Term argument for explicit `mac` / `mac_half` escape hatches.
#[derive(Copy, Clone, Debug)]
pub enum MacArg {
    None,
    Single(Sig),
    Prod(Sig, Sig),
}

pub trait IntoSig {
    fn into_sig(self) -> Sig;
}

impl IntoSig for Sig {
    fn into_sig(self) -> Sig { self }
}
impl IntoSig for f64 {
    fn into_sig(self) -> Sig { imm32(self) }
}
impl IntoSig for DspWord {
    fn into_sig(self) -> Sig { with_ctx(|c| c.expr(Expr::Imm(self, ImmWidth::Imm32))) }
}
impl IntoSig for Poked {
    fn into_sig(self) -> Sig { with_ctx(|c| c.expr(Expr::Poked(self.0))) }
}

pub fn imm16(v: f64) -> Sig {
    with_ctx(|c| c.expr(Expr::Imm(DspWord::from_f64_nearest(v), ImmWidth::Imm16)))
}
pub fn imm24(v: f64) -> Sig {
    with_ctx(|c| c.expr(Expr::Imm(DspWord::from_f64_nearest(v), ImmWidth::Imm24)))
}
pub fn imm32(v: f64) -> Sig {
    with_ctx(|c| c.expr(Expr::Imm(DspWord::from_f64_nearest(v), ImmWidth::Imm32)))
}
/// Exact 32-bit raw ROM word literal (preserves non-canonical encodings).
pub fn word(raw: u32) -> Sig {
    with_ctx(|c| c.expr(Expr::Imm(DspWord::from_raw(raw), ImmWidth::Imm32)))
}

pub fn select(cond: Cond, on_true: impl IntoSig, on_false: impl IntoSig) -> Sig {
    let (t, f) = (on_true.into_sig(), on_false.into_sig());
    with_ctx(|c| c.expr(Expr::Select(cond.0, t, f)))
}

/// Explicit MAC escape hatch (`(±p1 + w + p2)`).
pub fn mac(p1: MacArg, neg_p1: bool, w: Option<Sig>, p2: MacArg) -> Sig {
    with_ctx(|c| c.expr(Expr::Mac { p1, neg_p1, w, p2, half: false }))
}

/// Explicit halved MAC escape hatch (`D >= 8` `/2` product bus).
pub fn mac_half(p1: MacArg, neg_p1: bool, w: Option<Sig>, p2: MacArg) -> Sig {
    with_ctx(|c| c.expr(Expr::Mac { p1, neg_p1, w, p2, half: true }))
}

impl Slot {
    pub fn mem_ref(self) -> MemRef { self.0 }

    pub fn get(self) -> Sig {
        with_ctx(|c| c.stmt_val(StmtOp::LoadDirect(self.0)))
    }

    pub fn set(self, v: impl IntoSig) {
        let s = v.into_sig();
        with_ctx(|c| {
            c.note_store_target(self.0);
            c.stmt_void(None, StmtOp::StoreDirect(self.0, s));
        });
    }

    /// Hardware-predicated store (lowers to `cond` unit-skip mask).
    pub fn set_if(self, cond: Cond, v: impl IntoSig) {
        let s = v.into_sig();
        with_ctx(|c| {
            c.note_store_target(self.0);
            c.stmt_void(Some(cond.0), StmtOp::StoreDirect(self.0, s));
        });
    }
}

impl<const N: usize> Ring<N> {
    pub fn tap(self, idx: usize) -> Sig {
        let target = self.refs[idx];
        with_ctx(|c| c.stmt_val(StmtOp::LoadDirect(target)))
    }

    pub fn push(self, v: impl IntoSig) {
        let target = self.refs[0];
        let s = v.into_sig();
        with_ctx(|c| c.stmt_void(None, StmtOp::StoreDirect(target, s)));
    }

    /// Hardware-predicated write to the ring head.
    pub fn push_if(self, cond: Cond, v: impl IntoSig) {
        let target = self.refs[0];
        let s = v.into_sig();
        with_ctx(|c| c.stmt_void(Some(cond.0), StmtOp::StoreDirect(target, s)));
    }
}

// =============================================================================
// `Sig` Methods & Operator Overloads
// =============================================================================

impl Sig {
    /// Fusion barrier: forces writeback rounding before downstream ops.
    pub fn round(self) -> Sig { with_ctx(|c| c.expr(Expr::Barrier(self))) }

    pub fn abs(self) -> Sig { with_ctx(|c| c.expr(Expr::Abs(self))) }
    pub fn min(self, y: impl IntoSig) -> Sig { let y = y.into_sig(); with_ctx(|c| c.expr(Expr::Min(self, y))) }
    pub fn max(self, y: impl IntoSig) -> Sig { let y = y.into_sig(); with_ctx(|c| c.expr(Expr::Max(self, y))) }
    pub fn clamp(self, lo: impl IntoSig, hi: impl IntoSig) -> Sig { self.max(lo).min(hi) }
    pub fn shl(self, n: i8) -> Sig { with_ctx(|c| c.expr(Expr::ScalePow2(self, n))) }
    pub fn shr(self, n: i8) -> Sig { with_ctx(|c| c.expr(Expr::ScalePow2(self, -n))) }
    pub fn ldexp(self, exp: Sig) -> Sig { with_ctx(|c| c.expr(Expr::Ldexp(self, exp))) }

    pub fn bit_and(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::And, y) }
    pub fn bit_andn(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::AndN, y) }
    pub fn bit_or(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::Or, y) }
    pub fn bit_orn(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::OrN, y) }
    pub fn bit_xor(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::Xor, y) }
    pub fn bit_xnor(self, y: impl IntoSig) -> Sig { self.bitwise(BitOp::Xnor, y) }
    pub fn bic(self, y: impl IntoSig) -> Sig { let y = y.into_sig(); with_ctx(|c| c.expr(Expr::Bic(self, y))) }
    fn bitwise(self, op: BitOp, y: impl IntoSig) -> Sig {
        let y = y.into_sig();
        with_ctx(|c| c.expr(Expr::Bitwise(op, self, y)))
    }

    pub fn clamp_unit(self) -> Sig { with_ctx(|c| c.expr(Expr::PhClamp(self))) }
    pub fn wrap(self) -> Sig { with_ctx(|c| c.expr(Expr::PhWrap(self))) }
    pub fn tri(self) -> Sig { with_ctx(|c| c.expr(Expr::PhTri(self))) }
    pub fn mod2(self) -> Sig { with_ctx(|c| c.expr(Expr::PhMod2(self))) }

    pub fn floor(self) -> Sig { with_ctx(|c| c.expr(Expr::Floor(self))) }
    pub fn ceil(self) -> Sig { with_ctx(|c| c.expr(Expr::Ceil(self))) }
    pub fn sign(self) -> Sig { with_ctx(|c| c.expr(Expr::Sign(self))) }

    pub fn frexp(self) -> (Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::Frexp(self), 2));
        (o[0], o[1])
    }
    pub fn div_seed(self, den: Sig) -> (Sig, Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::DivSeed(self, den), 3));
        (o[0], o[1], o[2])
    }
    pub fn newton(d: Sig, d1: Sig, y: Sig) -> (Sig, Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::Newton(d, d1, y), 3));
        (o[0], o[1], o[2])
    }
    /// Hardware 4-op division (`divseed` + 3x `newton`).
    pub fn div(self, den: Sig) -> Sig {
        let (mut d, mut d1, mut y) = self.div_seed(den);
        for _ in 0..3 {
            (d, d1, y) = Sig::newton(d, d1, y);
        }
        d
    }
    pub fn recip_seed(self) -> (Sig, Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::RecipSeed(self), 3));
        (o[0], o[1], o[2])
    }
    pub fn sqrt_split(self) -> (Sig, Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::SqrtSplit(self), 3));
        (o[0], o[1], o[2])
    }
    pub fn exp_split(self) -> (Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::ExpSplit(self), 2));
        (o[0], o[1])
    }
    pub fn log2_split(self) -> (Sig, Sig) {
        let o = with_ctx(|c| c.stmt_multi(StmtOp::Log2Split(self), 2));
        (o[0], o[1])
    }

    pub fn cmp_in(self, y: impl IntoSig, group: FlagGroup, cc: CondCode) -> Cond {
        let neg_y = -y.into_sig();
        with_ctx(|c| {
            c.stmt_void(None, StmtOp::Cmp(self, neg_y));
            c.stmt_void(None, StmtOp::SetFlags(group));
        });
        Cond(CondPred { cc, negate: false })
    }
    pub fn gt(self, y: impl IntoSig) -> Cond { self.cmp_in(y, FlagGroup::G1, CC_G1_GT) }
    pub fn ge(self, y: impl IntoSig) -> Cond { self.cmp_in(y, FlagGroup::G1, CC_G1_GE) }
    pub fn lt(self, y: impl IntoSig) -> Cond { self.cmp_in(y, FlagGroup::G1, CC_G1_LT) }
    pub fn le(self, y: impl IntoSig) -> Cond { self.cmp_in(y, FlagGroup::G1, CC_G1_LE) }
    pub fn eq(self, y: impl IntoSig) -> Cond { self.cmp_in(y, FlagGroup::G1, CC_G1_EQ) }
}

impl<R: IntoSig> Add<R> for Sig {
    type Output = Sig;
    fn add(self, rhs: R) -> Sig { let r = rhs.into_sig(); with_ctx(|c| c.expr(Expr::Add(self, r))) }
}
impl<R: IntoSig> Sub<R> for Sig {
    type Output = Sig;
    fn sub(self, rhs: R) -> Sig { let r = rhs.into_sig(); with_ctx(|c| c.expr(Expr::Sub(self, r))) }
}
impl<R: IntoSig> Mul<R> for Sig {
    type Output = Sig;
    fn mul(self, rhs: R) -> Sig { let r = rhs.into_sig(); with_ctx(|c| c.expr(Expr::Mul(self, r))) }
}
impl Neg for Sig {
    type Output = Sig;
    fn neg(self) -> Sig { with_ctx(|c| c.expr(Expr::Neg(self))) }
}
impl Neg for Poked {
    type Output = Sig;
    fn neg(self) -> Sig { -self.into_sig() }
}

macro_rules! impl_lhs_ops {
    ($($t:ty),*) => {$(
        impl Add<Sig> for $t { type Output = Sig; fn add(self, r: Sig) -> Sig { self.into_sig() + r } }
        impl Sub<Sig> for $t { type Output = Sig; fn sub(self, r: Sig) -> Sig { self.into_sig() - r } }
        impl Mul<Sig> for $t { type Output = Sig; fn mul(self, r: Sig) -> Sig { self.into_sig() * r } }
    )*};
}
impl_lhs_ops!(f64, DspWord, Poked);

// =============================================================================
// KernelBuilder (Fixed & Symbolic Storage, Hardware Peripherals, CFG Branches)
// =============================================================================

pub struct KernelBuilder;

impl KernelBuilder {
    // --- Fixed addresses (for lifted stock segments & fixed hardware endpoints) ---

    pub fn slot(&mut self, flat_addr: u16) -> Slot {
        Slot(MemRef::Fixed(MemAddr::from_flat(flat_addr)))
    }

    pub fn bank0_ring<const N: usize>(&mut self, addrs: [u16; N]) -> Ring<N> {
        with_ctx(|c| {
            c.ring_shifts.push(RingShift { bank: MemBank::Bank0, addrs: addrs.to_vec() });
        });
        Ring { refs: addrs.map(|off| MemRef::Fixed(MemAddr { bank: MemBank::Bank0, offset: off })) }
    }

    // --- Relocatable symbolic declarations (resolved by `DspSystem::link`) ---

    pub fn state(&mut self, name: &str) -> Slot {
        self.sym_slice::<1>(name, SlotRole::State, false)[0]
    }

    pub fn state_array<const N: usize>(&mut self, name: &str) -> [Slot; N] {
        self.sym_slice(name, SlotRole::State, false)
    }

    pub fn state_ring<const N: usize>(&mut self, name: &str) -> Ring<N> {
        let slots = self.sym_slice::<N>(name, SlotRole::State, true);
        Ring { refs: slots.map(Slot::mem_ref) }
    }

    pub fn param(&mut self, name: &str) -> Slot {
        self.sym_slice::<1>(name, SlotRole::Param, false)[0]
    }

    pub fn scratch(&mut self, name: &str) -> Slot {
        self.sym_slice::<1>(name, SlotRole::Scratch, false)[0]
    }

    pub fn table<const N: usize>(&mut self, name: &str) -> [Slot; N] {
        self.sym_slice(name, SlotRole::Table, false)
    }

    pub fn bus_in<const N: usize>(&mut self, name: &str) -> [Slot; N] {
        self.sym_slice(name, SlotRole::BusIn, false)
    }

    pub fn bus_out<const N: usize>(&mut self, name: &str) -> [Slot; N] {
        self.sym_slice(name, SlotRole::BusOut, false)
    }

    /// Shorthand for a single-channel `BusIn` slot (`k.bus_in::<1>(name)[0]`).
    pub fn io_in(&mut self, name: &str) -> Slot {
        self.bus_in::<1>(name)[0]
    }

    /// Shorthand for a single-channel `BusOut` slot write (`k.bus_out::<1>(name)[0].set(val)`).
    pub fn io_out(&mut self, name: &str, val: impl IntoSig) {
        let slot = self.bus_out::<1>(name)[0];
        slot.set(val);
    }

    fn sym_slice<const N: usize>(&mut self, name: &str, role: SlotRole, ring_shift: bool) -> [Slot; N] {
        assert!(N > 0 && N <= u16::MAX as usize);
        let id = with_ctx(|c| {
            let id = SymSlotId(c.sym_slots.len() as u32);
            c.sym_slots.push(SymSlotDecl {
                id,
                name: name.into(),
                role,
                count: N as u16,
                ring_shift,
            });
            id
        });
        core::array::from_fn(|i| Slot(MemRef::Sym { id, elem: i as u16 }))
    }

    // --- Runtime-poked immediates ---

    pub fn poked16(&mut self, name: &str, default: f64) -> Poked { self.poked(name, ImmWidth::Imm16, default, None) }
    pub fn poked24(&mut self, name: &str, default: f64) -> Poked { self.poked(name, ImmWidth::Imm24, default, None) }
    pub fn poked32(&mut self, name: &str, default: f64) -> Poked { self.poked(name, ImmWidth::Imm32, default, None) }
    pub fn poked(&mut self, name: &str, width: ImmWidth, default: f64, stock_word_offset: Option<u32>) -> Poked {
        with_ctx(|c| {
            let id = PokedId(c.poked_imms.len() as u32);
            c.poked_imms.push(PokedDecl {
                id,
                name: name.into(),
                width,
                default: width.truncate(DspWord::from_f64_nearest(default)),
                stock_word_offset,
            });
            Poked(id)
        })
    }

    // --- Hardware peripherals & escape hatches ---

    pub fn delay_tap1(&mut self, hreg: HReg, addr: Sig) -> Sig {
        with_ctx(|c| {
            c.stmt_void(None, StmtOp::SetHReg(hreg, Sig::ZERO));
            c.stmt_void(None, StmtOp::TapRequest(addr, hreg, TapWidth::OneWord));
            c.stmt_val(StmtOp::LoadDirect(MemRef::Fixed(MemAddr { bank: MemBank::Bank2, offset: 0 })))
        })
    }

    pub fn delay_tap3(&mut self, hreg: HReg, addr: Sig) -> (Sig, Sig, Sig) {
        with_ctx(|c| {
            c.stmt_void(None, StmtOp::SetHReg(hreg, Sig::ZERO));
            c.stmt_void(None, StmtOp::TapRequest(addr, hreg, TapWidth::ThreeWord));
            let s0 = c.stmt_val(StmtOp::LoadDirect(MemRef::Fixed(MemAddr { bank: MemBank::Bank2, offset: 0 })));
            let s1 = c.stmt_val(StmtOp::LoadDirect(MemRef::Fixed(MemAddr { bank: MemBank::Bank2, offset: 1 })));
            let frac = c.stmt_val(StmtOp::LoadDirect(MemRef::Fixed(MemAddr { bank: MemBank::Bank2, offset: 2 })));
            (s0, s1, frac)
        })
    }

    pub fn dsp6_env_write(&mut self, ch: u8, reg: u8, v: impl IntoSig) {
        let s = v.into_sig();
        with_ctx(|c| {
            c.required_core = CoreKind::Dspm;
            c.stmt_void(None, StmtOp::Dsp6EnvWrite(ch, reg, s));
        });
    }

    pub fn dsp6_env_write_if(&mut self, cond: Cond, ch: u8, reg: u8, v: impl IntoSig) {
        let s = v.into_sig();
        with_ctx(|c| {
            c.required_core = CoreKind::Dspm;
            c.stmt_void(Some(cond.0), StmtOp::Dsp6EnvWrite(ch, reg, s));
        });
    }

    pub fn opaque(&mut self, tag: &str, raw_words: &[u16], inputs: &[Sig], n_out: u8) -> Vec<Sig> {
        with_ctx(|c| c.stmt_multi(StmtOp::Opaque(tag.into(), raw_words.to_vec(), inputs.to_vec()), n_out))
    }

    /// Predicated void opaque op (forbids `n_out > 0` so no SSA `ValueId` can stay uninitialized).
    pub fn opaque_void_if(&mut self, cond: Cond, tag: &str, raw_words: &[u16], inputs: &[Sig]) {
        with_ctx(|c| {
            c.stmt_void(Some(cond.0), StmtOp::Opaque(tag.into(), raw_words.to_vec(), inputs.to_vec()));
        });
    }

    // --- Real multi-block CFG branches (`+ 'static` prevents capturing outer `&mut`) ---

    /// Emit a void multi-block CFG branch (`Terminator::Branch` + merge block).
    /// Closures are `'static`: capture `Copy` handles (`Sig`, `Slot`, `Ring`, `Poked`) with `move`.
    pub fn branch(
        &mut self,
        cond: Cond,
        on_true: impl FnOnce(&mut KernelBuilder) + 'static,
        on_false: impl FnOnce(&mut KernelBuilder) + 'static,
    ) {
        let (else_b, merge_b) = with_ctx(|c| {
            let cur = c.cur_block;
            let (tb, eb, mb) = (c.new_block(), c.new_block(), c.new_block());
            c.blocks[cur.0 as usize].term = EdslTerm::Branch(cond.0, tb, eb);
            c.cur_block = tb;
            (eb, mb)
        });
        on_true(self);
        with_ctx(|c| {
            let end_t = c.cur_block;
            c.blocks[end_t.0 as usize].term = EdslTerm::Jump(merge_b, Vec::new());
            c.cur_block = else_b;
        });
        on_false(self);
        with_ctx(|c| {
            let end_f = c.cur_block;
            c.blocks[end_f.0 as usize].term = EdslTerm::Jump(merge_b, Vec::new());
            c.cur_block = merge_b;
        });
    }

    /// Emit a value-returning multi-block CFG branch merged via an SSA block parameter.
    /// Prefer `select(cond, a, b)` for branchless pure values; use `branch_val` when arms have effects.
    pub fn branch_val<T: IntoSig, F: IntoSig>(
        &mut self,
        cond: Cond,
        on_true: impl FnOnce(&mut KernelBuilder) -> T + 'static,
        on_false: impl FnOnce(&mut KernelBuilder) -> F + 'static,
    ) -> Sig {
        let (else_b, merge_b, merged_sig) = with_ctx(|c| {
            let cur = c.cur_block;
            let (tb, eb, mb) = (c.new_block(), c.new_block(), c.new_block());
            let merged_sig = c.add_block_param(mb);
            c.blocks[cur.0 as usize].term = EdslTerm::Branch(cond.0, tb, eb);
            c.cur_block = tb;
            (eb, mb, merged_sig)
        });
        let t_val = on_true(self).into_sig();
        with_ctx(|c| {
            let end_t = c.cur_block;
            c.blocks[end_t.0 as usize].term = EdslTerm::Jump(merge_b, vec![t_val]);
            c.cur_block = else_b;
        });
        let f_val = on_false(self).into_sig();
        with_ctx(|c| {
            let end_f = c.cur_block;
            c.blocks[end_f.0 as usize].term = EdslTerm::Jump(merge_b, vec![f_val]);
            c.cur_block = merge_b;
        });
        merged_sig
    }
}

// =============================================================================
// Internal Expression Graph & Ordered Statements
// =============================================================================

struct ExprNode {
    home: BlockId,
    kind: Expr,
}

enum Expr {
    Imm(DspWord, ImmWidth),
    Poked(PokedId),
    BlockParam(BlockId, u16),
    StmtOut(usize, usize, u8),
    Barrier(Sig),
    Neg(Sig),
    Add(Sig, Sig),
    Sub(Sig, Sig),
    Mul(Sig, Sig),
    Mac { p1: MacArg, neg_p1: bool, w: Option<Sig>, p2: MacArg, half: bool },
    Min(Sig, Sig),
    Max(Sig, Sig),
    Abs(Sig),
    ScalePow2(Sig, i8),
    Ldexp(Sig, Sig),
    Bitwise(BitOp, Sig, Sig),
    Bic(Sig, Sig),
    PhClamp(Sig),
    PhWrap(Sig),
    PhTri(Sig),
    PhMod2(Sig),
    Floor(Sig),
    Ceil(Sig),
    Sign(Sig),
    Select(CondPred, Sig, Sig),
}

enum StmtOp {
    LoadDirect(MemRef),
    StoreDirect(MemRef, Sig),
    LoadIndexed(MemBank, HReg, u8),
    SetHReg(HReg, Sig),
    TapRequest(Sig, HReg, TapWidth),
    Dsp6EnvWrite(u8, u8, Sig),
    Cmp(Sig, Sig),
    SetFlags(FlagGroup),
    Frexp(Sig),
    DivSeed(Sig, Sig),
    Newton(Sig, Sig, Sig),
    RecipSeed(Sig),
    SqrtSplit(Sig),
    ExpSplit(Sig),
    Log2Split(Sig),
    Opaque(String, Vec<u16>, Vec<Sig>),
}

struct Stmt {
    pred: Option<CondPred>,
    results: Vec<Sig>,
    op: StmtOp,
}

enum EdslTerm {
    Return,
    Jump(BlockId, Vec<Sig>),
    Branch(CondPred, BlockId, BlockId),
}

struct EdslBlock {
    params: Vec<Sig>,
    created: Vec<Sig>,
    stmts: Vec<Stmt>,
    term: EdslTerm,
}

struct BuilderState {
    name: String,
    required_core: CoreKind,
    exprs: Vec<ExprNode>,
    blocks: Vec<EdslBlock>,
    cur_block: BlockId,
    sym_slots: Vec<SymSlotDecl>,
    poked_imms: Vec<PokedDecl>,
    ring_shifts: Vec<RingShift>,
}

impl BuilderState {
    fn new(name: &str) -> Self {
        let mut s = Self {
            name: name.into(),
            required_core: CoreKind::Standard,
            exprs: Vec::new(),
            blocks: vec![EdslBlock {
                params: Vec::new(),
                created: Vec::new(),
                stmts: Vec::new(),
                term: EdslTerm::Return,
            }],
            cur_block: BlockId(0),
            sym_slots: Vec::new(),
            poked_imms: Vec::new(),
            ring_shifts: Vec::new(),
        };
        let z = s.expr(Expr::Imm(DspWord::ZERO, ImmWidth::Imm16));
        let o = s.expr(Expr::Imm(DspWord::ONE, ImmWidth::Imm16));
        debug_assert_eq!((z.0, o.0), (Sig::ZERO.0, Sig::ONE.0));
        s
    }

    fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(EdslBlock {
            params: Vec::new(),
            created: Vec::new(),
            stmts: Vec::new(),
            term: EdslTerm::Return,
        });
        id
    }

    fn add_block_param(&mut self, block: BlockId) -> Sig {
        let b = block.0 as usize;
        let idx = self.blocks[b].params.len() as u16;
        let sig = Sig(self.exprs.len() as u32);
        self.exprs.push(ExprNode { home: block, kind: Expr::BlockParam(block, idx) });
        self.blocks[b].params.push(sig);
        sig
    }

    fn note_store_target(&mut self, target: MemRef) {
        if let MemRef::Fixed(addr) = target {
            if addr.bank == MemBank::Bank7 {
                self.required_core = CoreKind::Dspm;
            }
        }
    }

    fn expr(&mut self, kind: Expr) -> Sig {
        let sig = Sig(self.exprs.len() as u32);
        let home = self.cur_block;
        self.exprs.push(ExprNode { home, kind });
        self.blocks[home.0 as usize].created.push(sig);
        sig
    }

    fn stmt_void(&mut self, pred: Option<CondPred>, op: StmtOp) {
        let b = self.cur_block.0 as usize;
        self.blocks[b].stmts.push(Stmt { pred, results: Vec::new(), op });
    }

    fn stmt_val(&mut self, op: StmtOp) -> Sig {
        self.stmt_multi(op, 1)[0]
    }

    fn stmt_multi(&mut self, op: StmtOp, n: u8) -> Vec<Sig> {
        let b = self.cur_block.0 as usize;
        let stmt_idx = self.blocks[b].stmts.len();
        let results: Vec<Sig> = (0..n).map(|k| self.expr(Expr::StmtOut(b, stmt_idx, k))).collect();
        self.blocks[b].stmts.push(Stmt { pred: None, results: results.clone(), op });
        results
    }
}

// =============================================================================
// Deterministic Canonical Lowering (`ExprGraph` -> validated `ir::Kernel`)
// =============================================================================

struct Lowerer {
    st: BuilderState,
    uses: Vec<u32>,
    cross_block: Vec<bool>,
    cache: Vec<Option<ValueId>>,
    out_blocks: Vec<Block>,
    cur_blk: usize,
    next_val: u32,
    next_inst: u32,
}

impl Lowerer {
    fn new(st: BuilderState) -> Self {
        let n = st.exprs.len();
        let out_blocks = (0..st.blocks.len())
            .map(|i| Block { id: BlockId(i as u32), params: Vec::new(), insts: Vec::new(), term: Terminator::Return })
            .collect();
        Self {
            st,
            uses: vec![0; n],
            cross_block: vec![false; n],
            cache: vec![None; n],
            out_blocks,
            cur_blk: 0,
            next_val: 0,
            next_inst: 0,
        }
    }

    fn lower(mut self) -> Kernel {
        // Pre-allocate SSA ValueIds for all block parameters so every block sees them.
        for b in 0..self.st.blocks.len() {
            let param_sigs = self.st.blocks[b].params.clone();
            for sig in param_sigs {
                let vid = ValueId(self.next_val);
                self.next_val += 1;
                self.out_blocks[b].params.push(vid);
                self.cache[sig.0 as usize] = Some(vid);
            }
        }

        self.analyze_uses();

        for b in 0..self.st.blocks.len() {
            self.cur_blk = b;
            for si in 0..self.st.blocks[b].stmts.len() {
                self.lower_stmt(b, si);
            }
            // Pin any expression created in this block that is consumed by a child block.
            for ci in 0..self.st.blocks[b].created.len() {
                let sig = self.st.blocks[b].created[ci];
                if self.cross_block[sig.0 as usize]
                    && !matches!(
                        self.st.exprs[sig.0 as usize].kind,
                        Expr::Imm(..) | Expr::Poked(..) | Expr::BlockParam(..)
                    )
                {
                    self.lower_val(sig);
                }
            }
            let term = match &self.st.blocks[b].term {
                EdslTerm::Return => Terminator::Return,
                EdslTerm::Jump(t, arg_sigs) => {
                    let target = *t;
                    let sigs = arg_sigs.clone();
                    let args = sigs.into_iter().map(|s| self.lower_val(s)).collect();
                    Terminator::Jump(JumpTarget { block: target, args })
                }
                EdslTerm::Branch(cond, t, f) => Terminator::Branch {
                    cond: *cond,
                    if_true: JumpTarget { block: *t, args: Vec::new() },
                    if_false: JumpTarget { block: *f, args: Vec::new() },
                },
            };
            self.out_blocks[b].term = term;
        }

        let kernel = Kernel {
            name: self.st.name,
            required_core: self.st.required_core,
            entry: BlockId(0),
            blocks: self.out_blocks,
            sym_slots: self.st.sym_slots,
            poked_imms: self.st.poked_imms,
            ring_shifts: self.st.ring_shifts,
            num_values: self.next_val,
        };
        kernel.validate().expect("eDSL lowering produced invalid BMC-IR");
        kernel
    }

    fn analyze_uses(&mut self) {
        let mut mark = |use_blk: BlockId, s: Sig| {
            self.uses[s.0 as usize] += 1;
            if self.st.exprs[s.0 as usize].home != use_blk {
                self.cross_block[s.0 as usize] = true;
            }
        };
        for node in &self.st.exprs {
            let b = node.home;
            match &node.kind {
                Expr::Barrier(x) | Expr::Neg(x) | Expr::Abs(x) | Expr::ScalePow2(x, _)
                | Expr::PhClamp(x) | Expr::PhWrap(x) | Expr::PhTri(x) | Expr::PhMod2(x)
                | Expr::Floor(x) | Expr::Ceil(x) | Expr::Sign(x) => mark(b, *x),
                Expr::Add(x, y) | Expr::Sub(x, y) | Expr::Mul(x, y) | Expr::Min(x, y)
                | Expr::Max(x, y) | Expr::Ldexp(x, y) | Expr::Bitwise(_, x, y) | Expr::Bic(x, y)
                | Expr::Select(_, x, y) => { mark(b, *x); mark(b, *y); }
                Expr::Mac { p1, w, p2, .. } => {
                    for t in [p1, p2] {
                        match *t {
                            MacArg::Single(x) => mark(b, x),
                            MacArg::Prod(x, y) => { mark(b, x); mark(b, y); }
                            MacArg::None => {}
                        }
                    }
                    if let Some(w) = *w { mark(b, w); }
                }
                Expr::Imm(..) | Expr::Poked(..) | Expr::BlockParam(..) | Expr::StmtOut(..) => {}
            }
        }
        for (bi, blk) in self.st.blocks.iter().enumerate() {
            let b = BlockId(bi as u32);
            for st in &blk.stmts {
                match &st.op {
                    StmtOp::StoreDirect(_, x) | StmtOp::SetHReg(_, x) | StmtOp::TapRequest(x, _, _)
                    | StmtOp::Dsp6EnvWrite(_, _, x) | StmtOp::Frexp(x) | StmtOp::RecipSeed(x)
                    | StmtOp::SqrtSplit(x) | StmtOp::ExpSplit(x) | StmtOp::Log2Split(x) => mark(b, *x),
                    StmtOp::Cmp(x, y) | StmtOp::DivSeed(x, y) => { mark(b, *x); mark(b, *y); }
                    StmtOp::Newton(d, d1, y) => { mark(b, *d); mark(b, *d1); mark(b, *y); }
                    StmtOp::Opaque(_, _, xs) => for &x in xs { mark(b, x); },
                    StmtOp::LoadDirect(_) | StmtOp::LoadIndexed(..) | StmtOp::SetFlags(_) => {}
                }
            }
            if let EdslTerm::Jump(_, args) = &blk.term {
                for &x in args {
                    mark(b, x);
                }
            }
        }
    }

    fn emit(&mut self, pred: Option<CondPred>, op: Op) -> Vec<ValueId> {
        let n = op.num_results();
        let results: Vec<ValueId> = (0..n).map(|_| { let v = ValueId(self.next_val); self.next_val += 1; v }).collect();
        let id = InstId(self.next_inst);
        self.next_inst += 1;
        self.out_blocks[self.cur_blk].insts.push(Inst { id, results: results.clone(), pred, op, origin: None });
        results
    }

    fn lower_stmt(&mut self, b: usize, si: usize) {
        let pred = self.st.blocks[b].stmts[si].pred;
        let op = match &self.st.blocks[b].stmts[si].op {
            StmtOp::LoadDirect(r) => Op::LoadDirect(*r),
            StmtOp::StoreDirect(r, v) => { let (r, v) = (*r, *v); Op::StoreDirect { addr: r, val: self.lower_operand(v) } }
            StmtOp::LoadIndexed(bk, h, o) => Op::LoadIndexed { bank: *bk, hreg: *h, offset: *o },
            StmtOp::SetHReg(h, v) => { let (h, v) = (*h, *v); Op::SetHReg { hreg: h, val: self.lower_operand(v) } }
            StmtOp::TapRequest(a, h, w) => { let (a, h, w) = (*a, *h, *w); Op::TapRequest { addr: self.lower_val(a), dest_hreg: h, width: w, aux: 0 } }
            StmtOp::Dsp6EnvWrite(ch, r, v) => { let (ch, r, v) = (*ch, *r, *v); Op::Dsp6EnvWrite { channel: ch, reg: r, val: self.lower_operand(v) } }
            StmtOp::Cmp(a, b) => { let (a, b) = (*a, *b); Op::Cmp(self.lower_val(a), self.lower_operand(b)) }
            StmtOp::SetFlags(g) => Op::SetFlags { group: *g, src: None },
            StmtOp::Frexp(x) => { let x = *x; Op::Frexp(self.lower_val(x)) }
            StmtOp::DivSeed(n, d) => { let (n, d) = (*n, *d); Op::DivSeed { num: self.lower_val(n), den: self.lower_val(d) } }
            StmtOp::Newton(d, d1, y) => { let (d, d1, y) = (*d, *d1, *y); Op::Newton { d: self.lower_val(d), d1: self.lower_val(d1), y: self.lower_val(y) } }
            StmtOp::RecipSeed(x) => { let x = *x; Op::RecipSeed(self.lower_val(x)) }
            StmtOp::SqrtSplit(x) => { let x = *x; Op::SqrtSplit(self.lower_val(x)) }
            StmtOp::ExpSplit(x) => { let x = *x; Op::ExpSplit(self.lower_val(x)) }
            StmtOp::Log2Split(x) => { let x = *x; Op::Log2Split(self.lower_val(x)) }
            StmtOp::Opaque(tag, words, ins) => {
                let (tag, words, ins) = (tag.clone(), words.clone(), ins.clone());
                let n = self.st.blocks[b].stmts[si].results.len() as u8;
                let inputs = ins.into_iter().map(|s| self.lower_operand(s)).collect();
                Op::Opaque { tag, raw_words: words, inputs, num_outputs: n }
            }
        };
        let outs = self.emit(pred, op);
        for (sig, vid) in self.st.blocks[b].stmts[si].results.clone().into_iter().zip(outs) {
            self.cache[sig.0 as usize] = Some(vid);
        }
    }

    fn is_fusible(&self, s: Sig) -> bool {
        self.uses[s.0 as usize] <= 1 && !self.cross_block[s.0 as usize] && self.cache[s.0 as usize].is_none()
    }

    fn neg_operand(&mut self, op: Operand) -> Operand {
        match op {
            Operand::Val(v) => Operand::NegVal(v),
            Operand::NegVal(v) => Operand::Val(v),
            Operand::Imm(w, width) => Operand::Imm(w.negate(), width),
            Operand::Poked(p) => Operand::NegVal(self.emit(None, Op::Mov(Operand::Poked(p)))[0]),
        }
    }

    fn lower_operand(&mut self, sig: Sig) -> Operand {
        if let Some(v) = self.cache[sig.0 as usize] {
            return Operand::Val(v);
        }
        match self.st.exprs[sig.0 as usize].kind {
            Expr::Imm(w, width) => Operand::Imm(w, width),
            Expr::Poked(p) => Operand::Poked(p),
            Expr::Neg(x) if self.is_fusible(sig) => {
                let inner = self.lower_operand(x);
                self.neg_operand(inner)
            }
            _ => Operand::Val(self.lower_val(sig)),
        }
    }

    fn lower_val(&mut self, sig: Sig) -> ValueId {
        if let Some(v) = self.cache[sig.0 as usize] {
            return v;
        }
        // Never cache `Imm` / `Poked` in `self.cache`: materializing in `cur_blk`
        // keeps dominance valid when `Sig::ZERO`/`Sig::ONE` are passed in sibling branches.
        match self.st.exprs[sig.0 as usize].kind {
            Expr::Imm(w, width) => return self.emit(None, Op::Mov(Operand::Imm(w, width)))[0],
            Expr::Poked(p) => return self.emit(None, Op::Mov(Operand::Poked(p)))[0],
            _ => {}
        }

        let v = match self.st.exprs[sig.0 as usize].kind {
            Expr::Imm(..) | Expr::Poked(..) => unreachable!(),
            Expr::BlockParam(..) => unreachable!("block parameters are pre-cached before lowering"),
            Expr::StmtOut(..) => unreachable!("ordered statement must be lowered before use"),
            Expr::Barrier(x) => self.lower_val(x),
            Expr::Neg(x) => {
                let op = self.lower_operand(x);
                let neg = self.neg_operand(op);
                self.emit(None, Op::Mov(neg))[0]
            }
            Expr::Add(..) | Expr::Sub(..) => self.lower_sum_tree(sig),
            Expr::Mul(x, y) => {
                let (a, b) = (self.lower_operand(x), self.lower_operand(y));
                self.emit(None, Op::Mul(a, b))[0]
            }
            Expr::Mac { p1, neg_p1, w, p2, half } => {
                let p1 = self.lower_mac_arg(p1);
                let w = w.map(|s| self.lower_operand(s));
                let p2 = self.lower_mac_arg(p2);
                self.emit(None, Op::Mac { p1, neg_p1, w, p2, half })[0]
            }
            Expr::Min(x, y) => {
                let (a, b) = (self.lower_operand(x), self.lower_operand(y));
                self.emit(None, Op::Min(a, b))[0]
            }
            Expr::Max(x, y) => {
                if let Expr::Abs(inner) = self.st.exprs[x.0 as usize].kind {
                    if self.is_fusible(x) {
                        let (a, b) = (self.lower_val(inner), self.lower_operand(y));
                        let v = self.emit(None, Op::MaxAbs(a, b))[0];
                        self.cache[sig.0 as usize] = Some(v);
                        return v;
                    }
                }
                let (a, b) = (self.lower_operand(x), self.lower_operand(y));
                self.emit(None, Op::Max(a, b))[0]
            }
            Expr::Abs(x) => { let a = self.lower_val(x); self.emit(None, Op::PhAbs(a))[0] }
            Expr::ScalePow2(x, sh) => { let a = self.lower_val(x); self.emit(None, Op::ScalePow2 { x: a, shift: sh })[0] }
            Expr::Ldexp(x, e) => { let (a, b) = (self.lower_val(x), self.lower_val(e)); self.emit(None, Op::Ldexp { x: a, exp: b })[0] }
            Expr::Bitwise(op, x, y) => { let (a, b) = (self.lower_val(x), self.lower_operand(y)); self.emit(None, Op::Bitwise { op, x: a, y: b })[0] }
            Expr::Bic(x, y) => { let (a, b) = (self.lower_val(x), self.lower_operand(y)); self.emit(None, Op::Bic { x: a, y: b })[0] }
            Expr::PhClamp(x) => {
                // Hardware `ph_clamp rD, r3, -rY` (Y >= 8) computes `clamp(+rY, -1, 1)`;
                // bit 3 (`-rY` in asm syntax) is the opcode selector vs `ph_abs`, not negation.
                let a = self.lower_val(x);
                self.emit(None, Op::PhClamp(a))[0]
            }
            Expr::PhWrap(x) => { let a = self.lower_val(x); self.emit(None, Op::PhWrap(a))[0] }
            Expr::PhTri(x) => { let a = self.lower_val(x); self.emit(None, Op::PhTri(a))[0] }
            Expr::PhMod2(x) => { let a = self.lower_val(x); self.emit(None, Op::PhMod2(a))[0] }
            Expr::Floor(x) => { let a = self.lower_val(x); self.emit(None, Op::Floor(a))[0] }
            Expr::Ceil(x) => { let a = self.lower_val(x); self.emit(None, Op::Ceil(a))[0] }
            Expr::Sign(x) => { let a = self.lower_val(x); self.emit(None, Op::Sign(a))[0] }
            Expr::Select(cond, t, f) => {
                let (a, b) = (self.lower_operand(t), self.lower_operand(f));
                self.emit(None, Op::Select { cond, on_true: a, on_false: b })[0]
            }
        };
        self.cache[sig.0 as usize] = Some(v);
        v
    }

    fn lower_mac_arg(&mut self, arg: MacArg) -> Option<MacTerm> {
        match arg {
            MacArg::None => None,
            MacArg::Single(s) => Some(MacTerm::Single(self.lower_operand(s))),
            MacArg::Prod(a, b) => Some(MacTerm::Product(self.lower_operand(a), self.lower_operand(b))),
        }
    }

    /// Flatten a single-use `Add`/`Sub` tree (stopping at `.round()` barriers) and
    /// greedily lower into dual-product `Mac`, `Mad`, `Add3`, `AbsAdd`/`SubAbs`, or `Add`.
    fn lower_sum_tree(&mut self, root: Sig) -> ValueId {
        let mut prods: Vec<(bool, Sig, Sig)> = Vec::new();
        let mut scalars: Vec<(bool, Sig)> = Vec::new();
        self.collect_terms(root, false, true, &mut prods, &mut scalars);

        let mut acc: Option<Operand> = None;
        let mut p_idx = 0;
        let mut s_idx = 0;

        while prods.len() - p_idx >= 2 {
            let (neg1, a1, b1) = prods[p_idx];
            let (neg2, a2, b2) = prods[p_idx + 1];
            p_idx += 2;

            let p1 = MacTerm::Product(self.lower_operand(a1), self.lower_operand(b1));
            let op_a2 = self.lower_operand(a2);
            let op_b2 = self.lower_operand(b2);
            let p2 = MacTerm::Product(if neg2 { self.neg_operand(op_a2) } else { op_a2 }, op_b2);

            let w = acc.take().or_else(|| {
                if s_idx < scalars.len() {
                    let (ns, s) = scalars[s_idx];
                    s_idx += 1;
                    let op = self.lower_operand(s);
                    Some(if ns { self.neg_operand(op) } else { op })
                } else {
                    None
                }
            });
            acc = Some(Operand::Val(
                self.emit(None, Op::Mac { p1: Some(p1), neg_p1: neg1, w, p2: Some(p2), half: false })[0],
            ));
        }

        if p_idx < prods.len() {
            let (neg, a, b) = prods[p_idx];
            let (oa, ob) = (self.lower_operand(a), self.lower_operand(b));
            let addend = acc.take().or_else(|| {
                if s_idx < scalars.len() {
                    let (ns, s) = scalars[s_idx];
                    s_idx += 1;
                    let op = self.lower_operand(s);
                    Some(if ns { self.neg_operand(op) } else { op })
                } else {
                    None
                }
            });
            let v = match addend {
                Some(c) => self.emit(None, Op::Mad { mul_a: oa, mul_b: ob, addend: c, sub_prod: neg })[0],
                None => {
                    let oa_eff = if neg { self.neg_operand(oa) } else { oa };
                    self.emit(None, Op::Mul(oa_eff, ob))[0]
                }
            };
            acc = Some(Operand::Val(v));
        }

        if acc.is_none() && scalars.len() - s_idx == 2 {
            let ((n0, s0), (n1, s1)) = (scalars[s_idx], scalars[s_idx + 1]);
            if let Some(v) = self.try_abs_add_sub(n0, s0, n1, s1) {
                return v;
            }
        }

        let mut rem: Vec<Operand> = acc.into_iter().collect();
        for &(ns, s) in &scalars[s_idx..] {
            let op = self.lower_operand(s);
            rem.push(if ns { self.neg_operand(op) } else { op });
        }
        while rem.len() >= 3 {
            let (a, b, c) = (rem.remove(0), rem.remove(0), rem.remove(0));
            rem.insert(0, Operand::Val(self.emit(None, Op::Add3(a, b, c))[0]));
        }
        match rem.as_slice() {
            [Operand::Val(v)] => *v,
            [a] => self.emit(None, Op::Mov(*a))[0],
            [a, b] => self.emit(None, Op::Add(*a, *b))[0],
            _ => unreachable!(),
        }
    }

    fn try_abs_add_sub(&mut self, n0: bool, s0: Sig, n1: bool, s1: Sig) -> Option<ValueId> {
        let check = |neg_abs: bool, abs_s: Sig, neg_y: bool, y_s: Sig, this: &mut Self| -> Option<ValueId> {
            let Expr::Abs(inner) = this.st.exprs[abs_s.0 as usize].kind else { return None };
            if !this.is_fusible(abs_s) { return None; }
            let x = this.lower_val(inner);
            let y = this.lower_operand(y_s);
            let y = if neg_y { this.neg_operand(y) } else { y };
            Some(if neg_abs {
                this.emit(None, Op::SubAbs { x, y })[0]
            } else {
                this.emit(None, Op::AbsAdd(x, y))[0]
            })
        };
        check(n0, s0, n1, s1, self).or_else(|| check(n1, s1, n0, s0, self))
    }

    fn collect_terms(
        &self,
        sig: Sig,
        neg: bool,
        is_root: bool,
        prods: &mut Vec<(bool, Sig, Sig)>,
        scalars: &mut Vec<(bool, Sig)>,
    ) {
        if !is_root && !self.is_fusible(sig) {
            scalars.push((neg, sig));
            return;
        }
        match self.st.exprs[sig.0 as usize].kind {
            Expr::Add(l, r) => {
                self.collect_terms(l, neg, false, prods, scalars);
                self.collect_terms(r, neg, false, prods, scalars);
            }
            Expr::Sub(l, r) => {
                self.collect_terms(l, neg, false, prods, scalars);
                self.collect_terms(r, !neg, false, prods, scalars);
            }
            Expr::Neg(x) => self.collect_terms(x, !neg, false, prods, scalars),
            Expr::Mul(a, b) if !is_root => prods.push((neg, a, b)),
            _ => scalars.push((neg, sig)),
        }
    }
}