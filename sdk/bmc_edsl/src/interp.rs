use alloc::vec;
use alloc::vec::Vec;

use crate::ir::{
    BitOp, CondCode, CondPred, Inst, Kernel, MacTerm, MemAddr, MemBank, MemRef,
    Op, Operand, PokedId, TapWidth, Terminator,
};
use crate::numfmt::{
    DspWord, ONE_Q64, TWO_Q64, ceil_word, eval_mac_q64, floor_word, pack_q64, product_q64,
    scale_pow2, trunc_to_i32, wrap_unit_q64,
};

/// Architectural flag latch captured per condition group (1..5).
/// Exact bit layout can be customized in `HardwareHooks::eval_cond`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FlagLatch {
    pub word: DspWord,
    pub is_zero: bool,
    pub is_neg: bool,
}

impl FlagLatch {
    #[inline]
    pub fn from_word(word: DspWord) -> Self {
        Self {
            word,
            is_zero: word.is_zero(),
            is_neg: word.sign() && !word.is_zero(),
        }
    }
}

/// Silicon-specific behaviors whose exact ROM tables or bit-level laws
/// live outside `isa.json` (in `dspcore.h` / `re/` probe scripts).
/// Implement this trait with your measured tables for 100% corpus bit-exactness.
pub trait HardwareHooks {
    /// Evaluate condition code `cc` (0..31) against condition groups 1..5.
    fn eval_cond(&self, cc: CondCode, flags: &[FlagLatch; 5]) -> bool;

    /// Unit B bitwise operations (`and`, `andn`, `or`, `orn`, `xor`, `xnor`, mod 512).
    fn eval_bitwise(&self, op: BitOp, x: DspWord, y: DspWord) -> DspWord;

    /// Unit B `bic` (e_family = 1).
    fn eval_bic(&self, x: DspWord, y: DspWord) -> DspWord;

    /// Unit A `newton1` (mode=1 register-only variant).
    fn eval_newton1(&self, d: DspWord, d1: DspWord, y: DspWord) -> [DspWord; 3];

    /// SFU `divseed` / `divseedr`: returns `(rD, r(D+1) = R[m], rY = m)`.
    fn eval_divseed(&self, num: DspWord, den: DspWord) -> [DspWord; 3];

    /// SFU `recipseed`: returns `(rD, r(D+1) = R[m], rY = m)`.
    fn eval_recipseed(&self, y: DspWord) -> [DspWord; 3];

    /// SFU `sqrtsplit`: returns `(rY = m, r(D+1) = ~1/sqrt(m), r(D+3) = sign*2^-k)`.
    fn eval_sqrtsplit(&self, y: DspWord) -> [DspWord; 3];

    /// SFU `expsplit`: returns `(rD = e^floor(y) from ROM, rY = frac(y))`.
    fn eval_expsplit(&self, y: DspWord) -> [DspWord; 2];

    /// SFU `log2split`: returns `(rD = exponent, rY = mantissa in [0.75, 1.5))`.
    fn eval_log2split(&self, y: DspWord) -> [DspWord; 2];

    /// SFU `atanhsplit`: returns `(rD, rY, r(D+1))`.
    fn eval_atanhsplit(&self, y: DspWord) -> [DspWord; 3];

    /// `f5` special read (e.g. `f5c` delay-ring position).
    fn eval_f5(&self, y: u8, ring_pos: u32) -> DspWord;

    /// `tapreq` / `tapreq1`: resolve delay-tap address into 1 or 3 words for Bank 2.
    fn eval_tap(
        &self,
        addr: DspWord,
        width: TapWidth,
        aux: u8,
        delay_ram: &[DspWord],
        ring_pos: u32,
    ) -> [DspWord; 3];

    /// Fallback for `Op::Opaque` (uncertified `inferred`/`quarantine`/`raw` encodings).
    fn eval_opaque(&self, tag: &str, raw_words: &[u16], inputs: &[DspWord], num_outputs: usize)
        -> Vec<DspWord>;
}

/// Complete architectural state of one BMC DSP core across sample ticks.
#[derive(Clone, Debug)]
pub struct MachineState {
    /// 8 memory banks (each sized per core/test harness, up to 8192 words).
    pub banks: [Vec<DspWord>; 8],
    /// Hidden index registers h4..h7.
    pub hregs: [DspWord; 4],
    /// Condition groups 1..5.
    pub flags: [FlagLatch; 5],
    /// Ephemeral unit flag result written by `Cmp`.
    pub unit_flags: FlagLatch,
    /// Runtime-poked immediate values indexed by `PokedId`.
    pub poked: Vec<DspWord>,
    /// External delay RAM and sample ring counter (for `tapreq` / `f5c`).
    pub delay_ram: Vec<DspWord>,
    pub ring_pos: u32,
    /// DSP6 / DSPM 4-ch x 4-reg envelope hardware registers (`st_dspm9c`).
    pub dsp6_env: [[DspWord; 4]; 4],
}

impl MachineState {
    pub fn new(bank_len: usize, delay_len: usize) -> Self {
        Self {
            banks: core::array::from_fn(|_| vec![DspWord::ZERO; bank_len]),
            hregs: [DspWord::ZERO; 4],
            flags: [FlagLatch::default(); 5],
            unit_flags: FlagLatch::default(),
            poked: Vec::new(),
            delay_ram: vec![DspWord::ZERO; delay_len],
            ring_pos: 0,
            dsp6_env: [[DspWord::ZERO; 4]; 4],
        }
    }

    /// Initialize `state.poked` from a kernel's default declarations.
    pub fn load_poked_defaults(&mut self, kernel: &Kernel) {
        self.poked.clear();
        self.poked.reserve(kernel.poked_imms.len());
        for decl in &kernel.poked_imms {
            self.poked.push(decl.width.truncate(decl.default));
        }
    }

    /// Runtime-poke a declared immediate, applying its locked ISA bit width.
    pub fn set_poked(&mut self, kernel: &Kernel, id: PokedId, val: DspWord) {
        let idx = id.0 as usize;
        let width = kernel.poked_imms[idx].width;
        self.poked[idx] = width.truncate(val);
    }

    #[inline]
    pub fn read_mem(&self, addr: MemAddr) -> DspWord {
        let bank = &self.banks[addr.bank.index()];
        bank.get(addr.offset as usize).copied().unwrap_or(DspWord::ZERO)
    }

    #[inline]
    pub fn write_mem(&mut self, addr: MemAddr, val: DspWord) {
        let bank = &mut self.banks[addr.bank.index()];
        if let Some(slot) = bank.get_mut(addr.offset as usize) {
            *slot = val;
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InterpError {
    StepLimitExceeded,
    MissingPoked(PokedId),
}

/// Bit-exact BMC-IR interpreter.
pub struct Interpreter<H: HardwareHooks> {
    pub hooks: H,
    /// Guard against accidental infinite loops during differential fuzzing.
    pub max_blocks_per_sample: usize,
}

impl<H: HardwareHooks> Interpreter<H> {
    pub fn new(hooks: H) -> Self {
        Self {
            hooks,
            max_blocks_per_sample: 4096,
        }
    }

    /// Execute one sample tick of `kernel` against `state`, including end-of-sample
    /// Bank-0 ring shifts. Returns the number of IR instructions executed.
    pub fn step(&self, kernel: &Kernel, state: &mut MachineState) -> Result<usize, InterpError> {
        let mut vals = vec![DspWord::ZERO; kernel.num_values as usize];
        let mut current = kernel.entry;
        let mut blocks_run = 0usize;
        let mut insts_run = 0usize;

        loop {
            if blocks_run >= self.max_blocks_per_sample {
                return Err(InterpError::StepLimitExceeded);
            }
            blocks_run += 1;

            let blk = &kernel.blocks[current.0 as usize];
            for inst in &blk.insts {
                if let Some(pred) = inst.pred {
                    if !self.eval_pred(pred, &state.flags) {
                        continue;
                    }
                }
                self.exec_inst(inst, kernel, state, &mut vals)?;
                insts_run += 1;
            }

            let next = match &blk.term {
                Terminator::Return => break,
                Terminator::Jump(t) => t,
                Terminator::Branch { cond, if_true, if_false } => {
                    if self.eval_pred(*cond, &state.flags) {
                        if_true
                    } else {
                        if_false
                    }
                }
            };

            // Copy block arguments simultaneously before entering target block.
            let target_blk = &kernel.blocks[next.block.0 as usize];
            let arg_vals: Vec<DspWord> = next.args.iter().map(|v| vals[v.0 as usize]).collect();
            for (param, val) in target_blk.params.iter().zip(arg_vals) {
                vals[param.0 as usize] = val;
            }
            current = next.block;
        }

        // End-of-sample hardware ring shifts (e.g. Bank 0: [0088] <- [0087] <- [0086]).
        for ring in &kernel.ring_shifts {
            for pair in ring.addrs.windows(2).rev() {
                let src = MemAddr { bank: ring.bank, offset: pair[0] };
                let dst = MemAddr { bank: ring.bank, offset: pair[1] };
                let v = state.read_mem(src);
                state.write_mem(dst, v);
            }
        }
        state.ring_pos = state.ring_pos.wrapping_add(1);

        Ok(insts_run)
    }

    #[inline]
    fn eval_pred(&self, pred: CondPred, flags: &[FlagLatch; 5]) -> bool {
        let raw = self.hooks.eval_cond(pred.cc, flags);
        if pred.negate { !raw } else { raw }
    }

    #[inline]
    fn eval_operand(
        &self,
        op: Operand,
        kernel: &Kernel,
        state: &MachineState,
        vals: &[DspWord],
    ) -> Result<DspWord, InterpError> {
        match op {
            Operand::Val(v) => Ok(vals[v.0 as usize]),
            Operand::NegVal(v) => Ok(vals[v.0 as usize].negate()),
            Operand::Imm(w, width) => Ok(width.truncate(w)),
            Operand::Poked(pid) => {
                let idx = pid.0 as usize;
                let w = state.poked.get(idx).copied().ok_or(InterpError::MissingPoked(pid))?;
                let width = kernel.poked_imms[idx].width;
                Ok(width.truncate(w))
            }
        }
    }

    fn exec_inst(
        &self,
        inst: &Inst,
        kernel: &Kernel,
        state: &mut MachineState,
        vals: &mut [DspWord],
    ) -> Result<(), InterpError> {
        macro_rules! set1 {
            ($w:expr) => {{
                let __w: DspWord = $w;
                vals[inst.results[0].0 as usize] = __w;
            }};
        }
        macro_rules! set2 {
            ($out:expr) => {{
                let __out: [DspWord; 2] = $out;
                vals[inst.results[0].0 as usize] = __out[0];
                vals[inst.results[1].0 as usize] = __out[1];
            }};
        }
        macro_rules! set3 {
            ($out:expr) => {{
                let __out: [DspWord; 3] = $out;
                vals[inst.results[0].0 as usize] = __out[0];
                vals[inst.results[1].0 as usize] = __out[1];
                vals[inst.results[2].0 as usize] = __out[2];
            }};
        }

        match &inst.op {
            Op::Mov(src) => set1!(self.eval_operand(*src, kernel, state, vals)?),

            Op::Add(a, b) => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                set1!(pack_q64(av.to_q64() + bv.to_q64()));
            }
            Op::Sub(x, y) => {
                let xv = self.eval_operand(*x, kernel, state, vals)?;
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(pack_q64(yv.to_q64() - xv.to_q64()));
            }
            Op::Add3(a, b, c) => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                let cv = self.eval_operand(*c, kernel, state, vals)?;
                set1!(pack_q64(av.to_q64() + bv.to_q64() + cv.to_q64()));
            }
            Op::AddH { a, b, hreg } => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                let hv = state.hregs[hreg.index()];
                set1!(pack_q64(av.to_q64() + bv.to_q64() + hv.to_q64()));
            }
            Op::Mul(a, b) => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                set1!(pack_q64(product_q64(av, bv)));
            }
            Op::Mad { mul_a, mul_b, addend, sub_prod } => {
                let a = self.eval_operand(*mul_a, kernel, state, vals)?;
                let b = self.eval_operand(*mul_b, kernel, state, vals)?;
                let c = self.eval_operand(*addend, kernel, state, vals)?;
                let p = product_q64(a, b);
                let sum = if *sub_prod { c.to_q64() - p } else { c.to_q64() + p };
                set1!(pack_q64(sum));
            }
            Op::Newton { d, d1, y } => {
                let dv = vals[d.0 as usize];
                let d1v = vals[d1.0 as usize];
                let yv = vals[y.0 as usize];
                let out_d = pack_q64(product_q64(dv, d1v));
                let prod_y = product_q64(d1v, yv);
                let out_d1 = pack_q64(TWO_Q64 - prod_y);
                let out_y = pack_q64(prod_y);
                set3!([out_d, out_d1, out_y]);
            }
            Op::Newton1 { d, d1, y } => {
                set3!(self.hooks.eval_newton1(
                    vals[d.0 as usize],
                    vals[d1.0 as usize],
                    vals[y.0 as usize],
                ));
            }

            Op::Mac { p1, neg_p1, w, p2, half } => {
                let eval_term = |t: &Option<MacTerm>| -> Result<i128, InterpError> {
                    Ok(match t {
                        None => 0,
                        Some(MacTerm::Single(a)) => {
                            self.eval_operand(*a, kernel, state, vals)?.to_q64()
                        }
                        Some(MacTerm::Product(a, b)) => {
                            let av = self.eval_operand(*a, kernel, state, vals)?;
                            let bv = self.eval_operand(*b, kernel, state, vals)?;
                            product_q64(av, bv)
                        }
                    })
                };
                let p1_q = eval_term(p1)?;
                let w_q = match w {
                    Some(op) => self.eval_operand(*op, kernel, state, vals)?.to_q64(),
                    None => 0,
                };
                let p2_q = eval_term(p2)?;
                set1!(eval_mac_q64(p1_q, *neg_p1, w_q, p2_q, *half));
            }

            Op::Min(a, b) => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                set1!(if av.to_q64() <= bv.to_q64() { av } else { bv });
            }
            Op::Max(a, b) => {
                let av = self.eval_operand(*a, kernel, state, vals)?;
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                set1!(if av.to_q64() >= bv.to_q64() { av } else { bv });
            }
            Op::Abs(a) => set1!(self.eval_operand(*a, kernel, state, vals)?.abs()),
            Op::MaxAbs(x, y) => {
                let xa = vals[x.0 as usize].abs();
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(if xa.to_q64() >= yv.to_q64() { xa } else { yv });
            }
            Op::AbsAdd(x, y) => {
                let xa = vals[x.0 as usize].abs();
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(pack_q64(xa.to_q64() + yv.to_q64()));
            }
            Op::SubAbs { x, y } => {
                let xa = vals[x.0 as usize].abs();
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(pack_q64(yv.to_q64() - xa.to_q64()));
            }
            Op::ScalePow2 { x, shift } => {
                set1!(scale_pow2(vals[x.0 as usize], *shift as i32));
            }
            Op::Frexp(x) => {
                let xv = vals[x.0 as usize];
                if xv.is_zero() {
                    set2!([DspWord::ZERO, DspWord::ZERO]);
                } else {
                    let q = xv.to_q64();
                    let mag = q.unsigned_abs();
                    let msb = 127 - mag.leading_zeros() as i32; // bit position of highest 1
                    // Normalize mantissa into [0.5, 1.0): msb moves to bit 63 (0.5 = 2^-1).
                    let exp_i = msb - 63;
                    let mant_mag = if exp_i >= 0 {
                        mag >> (exp_i as u32)
                    } else {
                        mag << ((-exp_i) as u32)
                    };
                    let mant_q = if q < 0 { -(mant_mag as i128) } else { mant_mag as i128 };
                    set2!([pack_q64(mant_q), pack_q64((exp_i as i128) << 64)]);
                }
            }
            Op::Ldexp { x, exp } => {
                let s = trunc_to_i32(vals[exp.0 as usize]);
                set1!(scale_pow2(vals[x.0 as usize], s));
            }
            Op::Bitwise { op, x, y } => {
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(self.hooks.eval_bitwise(*op, vals[x.0 as usize], yv));
            }
            Op::Bic { x, y } => {
                let yv = self.eval_operand(*y, kernel, state, vals)?;
                set1!(self.hooks.eval_bic(vals[x.0 as usize], yv));
            }

            Op::PhAdd(a, b) => {
                set1!(pack_q64(vals[a.0 as usize].to_q64() + vals[b.0 as usize].to_q64()));
            }
            Op::PhSub(a, b) => {
                set1!(pack_q64(vals[a.0 as usize].to_q64() - vals[b.0 as usize].to_q64()));
            }
            Op::PhAbs(a) => set1!(vals[a.0 as usize].abs()),
            Op::PhClamp(a) => {
                let q = vals[a.0 as usize].to_q64();
                let clamped = q.clamp(-ONE_Q64, ONE_Q64);
                set1!(pack_q64(clamped));
            }
            Op::PhWrap(a) => set1!(pack_q64(wrap_unit_q64(vals[a.0 as usize].to_q64()))),
            Op::PhTri(a) => {
                let q = vals[a.0 as usize].to_q64();
                let w = wrap_unit_q64(-q - (3 * ONE_Q64 / 2));
                set1!(pack_q64(ONE_Q64 - 2 * w.abs()));
            }
            Op::PhMod2(a) => {
                let q = vals[a.0 as usize].to_q64();
                set1!(pack_q64(q.rem_euclid(TWO_Q64) >> 1));
            }
            Op::PhNeg(a) => set1!(vals[a.0 as usize].negate()),

            Op::DivSeed { num, den } => {
                set3!(self.hooks.eval_divseed(vals[num.0 as usize], vals[den.0 as usize]));
            }
            Op::RecipSeed(y) => set3!(self.hooks.eval_recipseed(vals[y.0 as usize])),
            Op::SqrtSplit(y) => set3!(self.hooks.eval_sqrtsplit(vals[y.0 as usize])),
            Op::ExpSplit(y) => set2!(self.hooks.eval_expsplit(vals[y.0 as usize])),
            Op::Log2Split(y) => set2!(self.hooks.eval_log2split(vals[y.0 as usize])),
            Op::AtanhSplit(y) => set3!(self.hooks.eval_atanhsplit(vals[y.0 as usize])),
            Op::Sign(y) => {
                let yv = vals[y.0 as usize];
                set1!(if yv.sign() && !yv.is_zero() {
                    DspWord::NEG_ONE
                } else {
                    DspWord::ONE
                });
            }
            Op::Floor(y) => set1!(floor_word(vals[y.0 as usize])),
            Op::Ceil(y) => set1!(ceil_word(vals[y.0 as usize])),
            Op::ReadF5 { y } => set1!(self.hooks.eval_f5(*y, state.ring_pos)),
            Op::AddHMod512 { d, hreg } => {
                let sum = vals[d.0 as usize].to_q64() + state.hregs[hreg.index()].to_q64();
                set1!(pack_q64(sum));
            }

            Op::LoadDirect(MemRef::Fixed(addr)) => set1!(state.read_mem(*addr)),
            Op::LoadDirect(MemRef::Sym { .. }) => {
                panic!("Interpreter requires linked MemRef::Fixed addresses (run DspSystem::link first)")
            }
            Op::StoreDirect { addr: MemRef::Fixed(addr), val } => {
                let v = self.eval_operand(*val, kernel, state, vals)?;
                state.write_mem(*addr, v);
            }
            Op::StoreDirect { addr: MemRef::Sym { .. }, .. } => {
                panic!("Interpreter requires linked MemRef::Fixed addresses (run DspSystem::link first)")
            }
            Op::LoadIndexed { bank, hreg, offset } => {
                let base = state.hregs[hreg.index()].to_index_16384();
                let idx = (base + (*offset as i32)).clamp(0, 0x1FFF) as u16;
                set1!(state.read_mem(MemAddr { bank: *bank, offset: idx }));
            }
            Op::StoreIndexed { bank, hreg, offset, val } => {
                let base = state.hregs[hreg.index()].to_index_16384();
                let idx = (base + (*offset as i32)).clamp(0, 0x1FFF) as u16;
                let v = self.eval_operand(*val, kernel, state, vals)?;
                state.write_mem(MemAddr { bank: *bank, offset: idx }, v);
            }
            Op::LoadRegIndirect { bank, addr } => {
                let idx = vals[addr.0 as usize].to_index_16384().clamp(0, 0x1FFF) as u16;
                set1!(state.read_mem(MemAddr { bank: *bank, offset: idx }));
            }
            Op::StoreRegIndirect { bank, addr, val } => {
                let idx = vals[addr.0 as usize].to_index_16384().clamp(0, 0x1FFF) as u16;
                let v = self.eval_operand(*val, kernel, state, vals)?;
                state.write_mem(MemAddr { bank: *bank, offset: idx }, v);
            }
            Op::SetHReg { hreg, val } => {
                state.hregs[hreg.index()] = self.eval_operand(*val, kernel, state, vals)?;
            }
            Op::TapRequest { addr, dest_hreg, width, aux } => {
                let base = state.hregs[dest_hreg.index()].to_index_16384().clamp(0, 0x1FFF) as u16;
                let words = self.hooks.eval_tap(
                    vals[addr.0 as usize],
                    *width,
                    *aux,
                    &state.delay_ram,
                    state.ring_pos,
                );
                let count = match width {
                    TapWidth::OneWord => 1,
                    TapWidth::ThreeWord => 3,
                };
                for i in 0..count {
                    state.write_mem(
                        MemAddr { bank: MemBank::Bank2, offset: base + (i as u16) },
                        words[i],
                    );
                }
            }
            Op::Dsp6EnvWrite { channel, reg, val } => {
                let v = self.eval_operand(*val, kernel, state, vals)?;
                if (*channel as usize) < 4 && (*reg as usize) < 4 {
                    state.dsp6_env[*channel as usize][*reg as usize] = v;
                }
            }

            Op::Cmp(a, b) => {
                let av = vals[a.0 as usize];
                let bv = self.eval_operand(*b, kernel, state, vals)?;
                state.unit_flags = FlagLatch::from_word(pack_q64(av.to_q64() + bv.to_q64()));
            }
            Op::SetFlags { group, src } => {
                state.flags[group.index()] = match src {
                    Some(v) => FlagLatch::from_word(vals[v.0 as usize]),
                    None => state.unit_flags,
                };
            }
            Op::Select { cond, on_true, on_false } => {
                let chosen = if self.eval_pred(*cond, &state.flags) {
                    *on_true
                } else {
                    *on_false
                };
                set1!(self.eval_operand(chosen, kernel, state, vals)?);
            }

            Op::Nop => {}
            Op::Opaque { tag, raw_words, inputs, num_outputs } => {
                let mut eval_in = Vec::with_capacity(inputs.len());
                for op in inputs {
                    eval_in.push(self.eval_operand(*op, kernel, state, vals)?);
                }
                let out = self.hooks.eval_opaque(tag, raw_words, &eval_in, *num_outputs as usize);
                for (dst, w) in inst.results.iter().zip(out) {
                    vals[dst.0 as usize] = w;
                }
            }
        }
        Ok(())
    }
}