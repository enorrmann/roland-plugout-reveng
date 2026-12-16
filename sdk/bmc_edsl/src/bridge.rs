use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use serde::Deserialize;

use crate::ir::{BitOp, FlagGroup, HReg, MemBank, TapWidth};
use crate::numfmt::ImmWidth;

/// Top-level `isa_bridge.toml` (or `.json`) document.
#[derive(Clone, Debug, Deserialize)]
pub struct BridgeSpec {
    pub schema_version: u32,
    /// Optional explicit allowlist of canonical `OpKind`s that are lift-only
    /// (not required to have a `Both` lowering rule for the backend).
    #[serde(default)]
    pub lift_only_ops: Vec<OpKind>,
    pub rules: Vec<VariantRule>,
}

/// Maps one (or a disambiguated subset of) `isa.json` variant(s) to BMC-IR.
#[derive(Clone, Debug, Deserialize)]
pub struct VariantRule {
    /// Family name in `isa.json` (`alu_a`, `alu_b`, `sfu`, `f_words`, `mac`,
    /// `transfer`, `cond`, `hreg`, `jmp`, `empty`, `raw`).
    pub family: String,
    /// Exact mnemonic in `isa.json`.
    pub mnemonic: String,
    /// Optional disambiguator when `(family, mnemonic)` appears more than once
    /// in `isa.json` (e.g. `ldb5` load vs store, `hset` h4..h7).
    #[serde(default)]
    pub selector: VariantSelector,
    /// Controls whether the rule is legal for lifting, backend emission, or both.
    #[serde(default)]
    pub policy: LoweringPolicy,
    /// If true, permits `LiftOnly` on an `inferred`/quarantined variant
    /// (still strictly forbidden for backend emission).
    #[serde(default)]
    pub allow_uncertified_lift: bool,
    pub action: BridgeAction,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct VariantSelector {
    /// Matches an exact integer literal in the variant's `when` map (e.g. `mode = 218`, `T = 0`).
    #[serde(default)]
    pub when_eq: BTreeMap<String, i64>,
    /// Matches a `when` comparison bound: `"lt8"` or `"ge8"` (e.g. `R = "lt8"` vs `"ge8"`).
    #[serde(default)]
    pub when_cmp: BTreeMap<String, CmpBound>,
    /// Matches `hidden_reg = 4..7` on `hreg` variants.
    #[serde(default)]
    pub hidden_reg: Option<u8>,
    /// Matches a list of integer literals in the variant's `when` map (e.g. `mode in [218, 219]`).
    #[serde(default)]
    pub when_in: BTreeMap<String, Vec<i64>>,
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CmpBound {
    Lt8,
    Ge8,
}

#[derive(Copy, Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LoweringPolicy {
    /// Legal for both mechanical lifting and backend code generation.
    #[default]
    Both,
    /// Legal for lifting stock binaries; scheduler/assembler must not emit.
    LiftOnly,
    /// Lifted strictly as `Op::Opaque`; never emitted.
    OpaqueOnly,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeAction {
    Map(OpMapping),
    Nop,
    /// Bundle-level control (`cond`, `jmp`) lowered to `Select`/predicates or CFG terminators.
    BundleControl {
        role: ControlRole,
    },
    Opaque {
        reason: String,
    },
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ControlRole {
    Condition,
    Jump,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OpMapping {
    pub op: OpKind,
    #[serde(default)]
    pub inputs: Vec<InputBind>,
    #[serde(default)]
    pub outputs: Vec<OutputBind>,
    #[serde(default)]
    pub attrs: OpAttrs,
    /// Locked immediate width when the variant carries an immediate operand or coefficient.
    #[serde(default)]
    pub imm_width: Option<ImmWidth>,
    /// Execution latency in cycles (default 0 = usable next cycle; `ldreg_b*` = 1).
    #[serde(default)]
    pub latency_cycles: u8,
}

/// How an IR input slot is sourced from an ISA variant's fields or implicit state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum InputBind {
    /// Register or immediate operand field (`X`, `Y`, `Z`, `C`, `W`, `R`, `value`).
    Field { name: String },
    /// Field read with forced sign negation (e.g. `minn`, `maxn` read `-rX`).
    NegField { name: String },
    /// Field offset (e.g. `D+1` for `divseed`/`newton`, `D+3` for `sqrtsplit`).
    FieldOffset { name: String, offset: u8 },
    /// Read-modify-write read of the destination register `D` (e.g. `add3`, `mad`, `add`, `f6`).
    DestRead { field: String },
    /// Implicit fixed register (e.g. `r7` for `movr7`).
    ImplicitReg { reg: u8 },
    /// Direct memory reference `[ref]` from transfer slot.
    RefSlot,
    /// `2^(field + bias)` constant synthesized by transfer unit (`pow2_lo`: -17, `pow2`: -1).
    Pow2Const { field: String, bias: i8 },
    /// Fixed constant integer / float tag.
    UnitFlags,
}

/// How an IR result slot writes back to ISA registers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(tag = "to", rename_all = "snake_case")]
pub enum OutputBind {
    /// Destination register field (`D` or `R`).
    Field { name: String },
    /// Adjacent register `r(D + offset)` (e.g. `D+1` for `divseed`/`newton`, `D+3` for `sqrtsplit`).
    FieldOffset { name: String, offset: u8 },
    /// Clobbered source register written back (e.g. `rY` in `frexp`, `newton`, `divseed`, `sfu`).
    OperandWrite { name: String },
}

/// Static op attributes attached to a canonical `OpKind`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct OpAttrs {
    #[serde(default)]
    pub sub_prod: bool,
    #[serde(default)]
    pub neg_p1: bool,
    #[serde(default)]
    pub half: bool,
    #[serde(default)]
    pub p1_shape: Option<TermShape>,
    #[serde(default)]
    pub has_w: bool,
    #[serde(default)]
    pub p2_shape: Option<TermShape>,
    #[serde(default)]
    pub bit_op: Option<BitOpDef>,
    #[serde(default)]
    pub bank: Option<u8>,
    #[serde(default)]
    pub hreg: Option<u8>,
    #[serde(default)]
    pub tap_width: Option<TapWidthDef>,
    #[serde(default)]
    pub shift_sign: Option<i8>,   // +1 for shl, -1 for shr/shrn
    #[serde(default)]
    pub shift_bias: Option<i8>,   // 0 for shl/shr, -16 for shrn
    #[serde(default)]
    pub table_stride: Option<u8>, // 16 for ldb5d/ldb5ds
    #[serde(default)]
    pub bank_base: Option<u16>,   // 0x0060 for stb7_60
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TermShape {
    None,
    Single,
    Product,
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BitOpDef {
    And,
    AndN,
    Or,
    OrN,
    Xor,
    Xnor,
}

impl From<BitOpDef> for BitOp {
    fn from(v: BitOpDef) -> Self {
        match v {
            BitOpDef::And => BitOp::And,
            BitOpDef::AndN => BitOp::AndN,
            BitOpDef::Or => BitOp::Or,
            BitOpDef::OrN => BitOp::OrN,
            BitOpDef::Xor => BitOp::Xor,
            BitOpDef::Xnor => BitOp::Xnor,
        }
    }
}

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TapWidthDef {
    OneWord,
    ThreeWord,
}

impl From<TapWidthDef> for TapWidth {
    fn from(v: TapWidthDef) -> Self {
        match v {
            TapWidthDef::OneWord => TapWidth::OneWord,
            TapWidthDef::ThreeWord => TapWidth::ThreeWord,
        }
    }
}

/// Discriminant mirror of `ir::Op` (all canonical non-structural IR ops).
#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Mov,
    Add,
    Sub,
    Add3,
    AddH,
    Mul,
    Mad,
    Newton,
    Newton1,
    Mac,
    Min,
    Max,
    Abs,
    MaxAbs,
    AbsAdd,
    SubAbs,
    ScalePow2,
    Frexp,
    Ldexp,
    Bitwise,
    Bic,
    PhAdd,
    PhSub,
    PhAbs,
    PhClamp,
    PhWrap,
    PhTri,
    PhMod2,
    PhNeg,
    DivSeed,
    RecipSeed,
    SqrtSplit,
    ExpSplit,
    Log2Split,
    AtanhSplit,
    Sign,
    Floor,
    Ceil,
    ReadF5,
    AddHMod512,
    LoadDirect,
    StoreDirect,
    LoadIndexed,
    StoreIndexed,
    LoadRegIndirect,
    StoreRegIndirect,
    SetHReg,
    TapRequest,
    Dsp6EnvWrite,
    Cmp,
    SetFlags,
}

#[derive(Copy, Clone, Debug)]
pub struct OpSig {
    /// Expected number of `InputBind` entries (`None` = computed from `OpAttrs`, e.g. `Mac`).
    pub inputs: Option<usize>,
    pub outputs: usize,
    /// True if the canonical op permits immediate/poked operands (so `mode_is_selector`
    /// on an immediate-bearing variant must be checked).
    pub takes_ref_slot: Option<bool>,
}

impl OpKind {
    pub const ALL: &'static [OpKind] = &[
        Self::Mov, Self::Add, Self::Sub, Self::Add3, Self::AddH, Self::Mul, Self::Mad,
        Self::Newton, Self::Newton1, Self::Mac, Self::Min, Self::Max, Self::Abs,
        Self::MaxAbs, Self::AbsAdd, Self::SubAbs, Self::ScalePow2, Self::Frexp,
        Self::Ldexp, Self::Bitwise, Self::Bic, Self::PhAdd, Self::PhSub, Self::PhAbs,
        Self::PhClamp, Self::PhWrap, Self::PhTri, Self::PhMod2, Self::PhNeg,
        Self::DivSeed, Self::RecipSeed, Self::SqrtSplit, Self::ExpSplit, Self::Log2Split,
        Self::AtanhSplit, Self::Sign, Self::Floor, Self::Ceil, Self::ReadF5,
        Self::AddHMod512, Self::LoadDirect, Self::StoreDirect, Self::LoadIndexed,
        Self::StoreIndexed, Self::LoadRegIndirect, Self::StoreRegIndirect, Self::SetHReg,
        Self::TapRequest, Self::Dsp6EnvWrite, Self::Cmp, Self::SetFlags,
    ];

    pub const fn sig(self) -> OpSig {
        match self {
            Self::Mov | Self::Abs | Self::PhAbs | Self::PhClamp | Self::PhWrap
            | Self::PhTri | Self::PhMod2 | Self::PhNeg | Self::Sign | Self::Floor
            | Self::Ceil | Self::AddHMod512 | Self::LoadRegIndirect | Self::ScalePow2 => {
                OpSig { inputs: Some(1), outputs: 1, takes_ref_slot: None }
            }
            Self::Add | Self::Sub | Self::AddH | Self::Mul | Self::Min | Self::Max
            | Self::MaxAbs | Self::AbsAdd | Self::SubAbs | Self::Ldexp | Self::Bitwise
            | Self::Bic | Self::PhAdd | Self::PhSub => {
                OpSig { inputs: Some(2), outputs: 1, takes_ref_slot: None }
            }
            Self::Add3 | Self::Mad => {
                OpSig { inputs: Some(3), outputs: 1, takes_ref_slot: None }
            }
            Self::Newton | Self::Newton1 => {
                OpSig { inputs: Some(3), outputs: 3, takes_ref_slot: None }
            }
            Self::Mac => OpSig { inputs: None, outputs: 1, takes_ref_slot: None },
            Self::Frexp | Self::ExpSplit | Self::Log2Split => {
                OpSig { inputs: Some(1), outputs: 2, takes_ref_slot: None }
            }
            Self::DivSeed => OpSig { inputs: Some(2), outputs: 3, takes_ref_slot: None },
            Self::RecipSeed | Self::SqrtSplit | Self::AtanhSplit => {
                OpSig { inputs: Some(1), outputs: 3, takes_ref_slot: None }
            }
            Self::ReadF5 => OpSig { inputs: Some(0), outputs: 1, takes_ref_slot: None },
            Self::LoadDirect => OpSig { inputs: None, outputs: 1, takes_ref_slot: None },
            Self::StoreDirect => OpSig { inputs: None, outputs: 0, takes_ref_slot: None },
            Self::LoadIndexed => OpSig { inputs: Some(0), outputs: 1, takes_ref_slot: Some(false) },
            Self::StoreIndexed => OpSig { inputs: Some(1), outputs: 0, takes_ref_slot: Some(false) },
            Self::StoreRegIndirect => OpSig { inputs: Some(2), outputs: 0, takes_ref_slot: Some(false) },
            Self::SetHReg | Self::TapRequest | Self::Dsp6EnvWrite => {
                OpSig { inputs: Some(1), outputs: 0, takes_ref_slot: Some(false) }
            }
            Self::Cmp => OpSig { inputs: Some(2), outputs: 0, takes_ref_slot: None },
            Self::SetFlags => OpSig { inputs: Some(1), outputs: 0, takes_ref_slot: Some(false) },
        }
    }

    /// Compute exact expected input count for variable-arity ops (`Mac`, `LoadDirect`, `StoreDirect`).
    pub fn expected_inputs(self, attrs: &OpAttrs, uses_slot: bool) -> usize {
        if let Some(n) = self.sig().inputs {
            return n;
        }
        match self {
            Self::Mac => {
                let term_n = |t: Option<TermShape>| match t {
                    Some(TermShape::Single) => 1,
                    Some(TermShape::Product) => 2,
                    Some(TermShape::None) | None => 0,
                };
                term_n(attrs.p1_shape) + usize::from(attrs.has_w) + term_n(attrs.p2_shape)
            }
            Self::LoadDirect => usize::from(uses_slot), // 1 (`RefSlot`) if uses_slot, else 0 (bank+Y/N)
            Self::StoreDirect => 1 + usize::from(uses_slot), // val (+ `RefSlot` if uses_slot)
            _ => unreachable!(),
        }
    }
}

/// Helper to convert bridge `u8` bank/hreg attributes cleanly.
pub fn parse_bank(b: u8) -> Option<MemBank> {
    MemBank::from_u8(b)
}

pub fn parse_hreg(h: u8) -> Option<HReg> {
    match h {
        4 => Some(HReg::H4),
        5 => Some(HReg::H5),
        6 => Some(HReg::H6),
        7 => Some(HReg::H7),
        _ => None,
    }
}

pub fn parse_flag_group(g: u8) -> Option<FlagGroup> {
    match g {
        1 => Some(FlagGroup::G1),
        2 => Some(FlagGroup::G2),
        3 => Some(FlagGroup::G3),
        4 => Some(FlagGroup::G4),
        5 => Some(FlagGroup::G5),
        _ => None,
    }
}