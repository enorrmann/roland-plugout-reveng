use core::fmt;

pub const SIGN_BIT: u32 = 1 << 31;
pub const EXP_SHIFT: u32 = 29;
pub const EXP_MASK: u32 = 0x3;
pub const MANT_BITS: u32 = 29;
pub const MANT_MASK: u32 = (1 << MANT_BITS) - 1;
pub const MAX_EXP: u8 = 3;

/// Exact Q63.64 representation of 1.0 (1 << 64).
pub const ONE_Q64: i128 = 1i128 << 64;
/// Exact Q63.64 representation of 2.0 (1 << 65).
pub const TWO_Q64: i128 = 1i128 << 65;

/// Shift converting an exp=0 mantissa LSB (2^-32) to Q64 (2^-64).
const BASE_Q64_SHIFT: u32 = 32;
/// Hard wrap boundary: 512.0 in Q64 (2^9 * 2^64 = 2^73).
const EXP3_LIMIT_Q64: u128 = 1u128 << (BASE_Q64_SHIFT + 4 * (MAX_EXP as u32) + MANT_BITS);
/// MC-101 silicon product quantization floor: 44 fractional bits (drop low 20 bits of Q64).
const PROD_QUANT_SHIFT: u32 = 64 - 44;

const EXP_LSB_F64: [f64; 4] = [
    1.0 / ((1u64 << 32) as f64), // 2^-32
    1.0 / ((1u64 << 28) as f64), // 2^-28
    1.0 / ((1u64 << 24) as f64), // 2^-24
    1.0 / ((1u64 << 20) as f64), // 2^-20
];

/// Encoding width of an immediate operand in the ISA slot stream.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ImmWidth {
    Imm16,
    Imm24,
    Imm32,
}

impl ImmWidth {
    #[inline]
    pub const fn bits(self) -> u8 {
        match self {
            Self::Imm16 => 16,
            Self::Imm24 => 24,
            Self::Imm32 => 32,
        }
    }

    /// Mask a 32-bit DSP word to the precision carried by this immediate width
    /// (e.g. Imm24 truncates 0x3000_1234 -> 0x3000_1200).
    #[inline]
    pub const fn truncate(self, word: DspWord) -> DspWord {
        match self {
            Self::Imm16 => DspWord(word.0 & 0xFFFF_0000),
            Self::Imm24 => DspWord(word.0 & 0xFFFF_FF00),
            Self::Imm32 => word,
        }
    }
}

/// Raw 32-bit base-16 sign-magnitude DSP word.
/// Preserves non-canonical input bit patterns verbatim.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default)]
#[repr(transparent)]
pub struct DspWord(pub u32);

impl DspWord {
    pub const ZERO: Self = Self(0x0000_0000);
    pub const ONE: Self = Self((1 << EXP_SHIFT) | 0x1000_0000);
    pub const NEG_ONE: Self = Self(SIGN_BIT | (1 << EXP_SHIFT) | 0x1000_0000);
    pub const MAX: Self = Self((3 << EXP_SHIFT) | MANT_MASK);
    pub const MIN: Self = Self(SIGN_BIT | (3 << EXP_SHIFT) | MANT_MASK);

    #[inline]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn to_raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn from_parts(sign: bool, exp: u8, mantissa: u32) -> Self {
        debug_assert!(exp <= MAX_EXP);
        debug_assert!(mantissa <= MANT_MASK);
        let s = if sign { SIGN_BIT } else { 0 };
        let e = ((exp as u32) & EXP_MASK) << EXP_SHIFT;
        let m = mantissa & MANT_MASK;
        Self(s | e | m)
    }

    #[inline]
    pub const fn sign(self) -> bool {
        (self.0 & SIGN_BIT) != 0
    }

    #[inline]
    pub const fn exp(self) -> u8 {
        ((self.0 >> EXP_SHIFT) & EXP_MASK) as u8
    }

    #[inline]
    pub const fn mantissa(self) -> u32 {
        self.0 & MANT_MASK
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.mantissa() == 0
    }

    #[inline]
    pub const fn negate(self) -> Self {
        if self.is_zero() {
            Self::ZERO
        } else {
            Self(self.0 ^ SIGN_BIT)
        }
    }

    #[inline]
    pub const fn abs(self) -> Self {
        Self(self.0 & !SIGN_BIT)
    }

    #[inline]
    pub const fn is_canonical(self) -> bool {
        let e = self.exp();
        let m = self.mantissa();
        if m == 0 {
            e == 0 && !self.sign()
        } else if e == 0 {
            true
        } else {
            (m >> (MANT_BITS - 4)) != 0
        }
    }

    /// Exact conversion to signed Q63.64 fixed-point (units of 2^-64).
    #[inline]
    pub const fn to_q64(self) -> i128 {
        let shift = BASE_Q64_SHIFT + 4 * (self.exp() as u32);
        let mag = (self.mantissa() as u128) << shift;
        if self.sign() {
            -(mag as i128)
        } else {
            mag as i128
        }
    }

    /// Exact conversion to f64 (29-bit mantissa fits losslessly in f64).
    #[inline]
    pub fn to_f64(self) -> f64 {
        let mag = (self.mantissa() as f64) * EXP_LSB_F64[self.exp() as usize];
        if self.sign() { -mag } else { mag }
    }

    /// Exact `floor(self * 16384)` used by indexed and register-indirect memory ops.
    #[inline]
    pub const fn to_index_16384(self) -> i32 {
        // 16384 = 2^14; Q64 >> (64 - 14) is exact arithmetic floor.
        (self.to_q64() >> 50) as i32
    }

    /// Exact power-of-two literal `2^exp` for `exp in -32..=8`.
    #[inline]
    pub const fn pow2(exp: i8) -> Self {
        if exp < -32 || exp > 8 {
            return Self::ZERO;
        }
        let shift = (64 + exp as i32) as u32;
        pack_q64(1i128 << shift)
    }

    /// Encode an f64 to canonical DspWord using RoundHalfToEven (for tests/literals).
    pub fn from_f64_nearest(x: f64) -> Self {
        let bits = x.to_bits();
        let sign = (bits >> 63) != 0;
        let raw_exp = ((bits >> 52) & 0x7FF) as i32;
        let raw_frac = bits & 0x000F_FFFF_FFFF_FFFF;

        if raw_exp == 0x7FF {
            return if raw_frac == 0 {
                Self::from_parts(sign, MAX_EXP, MANT_MASK)
            } else {
                Self::ZERO
            };
        }
        if raw_exp == 0 {
            return Self::ZERO;
        }

        let sig = (1u128 << 52) | (raw_frac as u128);
        let shift = (raw_exp - 1023) + 12;
        if shift >= 21 {
            return Self::from_parts(sign, MAX_EXP, MANT_MASK);
        }

        let mag_q64: u128 = if shift >= 0 {
            sig << (shift as u32)
        } else {
            let r = (-shift) as u32;
            if r >= 128 {
                0
            } else {
                let shifted = sig >> r;
                let sticky = u128::from((sig & ((1u128 << r) - 1)) != 0);
                shifted | sticky
            }
        };

        pack_q64_nearest(mag_q64, sign)
    }
}

impl fmt::Debug for DspWord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DspWord(0x{:08X} | {}e{} m=0x{:08X} = {:.12})",
            self.0,
            if self.sign() { '-' } else { '+' },
            self.exp(),
            self.mantissa(),
            self.to_f64()
        )
    }
}

// =============================================================================
// Locked MC-101 Silicon Datapath Primitives (P8-LT2)
//   - 29x29 full multipliers
//   - 44 fractional bits, per-product truncation toward zero
//   - Writeback truncation toward zero
//   - WrapMagnitudeMod512 on overflow
//   - CanonicalPositiveZero on zero / underflow
// =============================================================================

/// Exact 29x29 product in Q63.64, quantized to 44 fractional bits (TruncateTowardZero).
#[inline]
pub const fn product_q64(a: DspWord, b: DspWord) -> i128 {
    let sign = a.sign() ^ b.sign();
    let nom_exp = (a.exp() + b.exp()) as u32;
    let raw = ((a.mantissa() as u128) * (b.mantissa() as u128)) << (4 * nom_exp);
    let q = (raw >> PROD_QUANT_SHIFT) << PROD_QUANT_SHIFT;
    if sign { -(q as i128) } else { q as i128 }
}

/// Normalize and pack a Q63.64 value using locked MC-101 silicon rules.
#[inline]
pub const fn pack_q64(acc_q64: i128) -> DspWord {
    if acc_q64 == 0 {
        return DspWord::ZERO;
    }

    let is_neg = acc_q64 < 0;
    let mag = acc_q64.unsigned_abs() % EXP3_LIMIT_Q64;
    if mag == 0 {
        return DspWord::ZERO;
    }

    let mut exp: u8 = 0;
    while exp < MAX_EXP {
        let limit = 1u128 << (BASE_Q64_SHIFT + 4 * (exp as u32) + MANT_BITS);
        if mag < limit {
            break;
        }
        exp += 1;
    }

    let shift = BASE_Q64_SHIFT + 4 * (exp as u32);
    let mant = (mag >> shift) as u32;
    if mant == 0 {
        return DspWord::ZERO;
    }

    DspWord::from_parts(is_neg, exp, mant)
}

/// General 3-term MAC: `pack((±p1 + w + p2) * (if half { 0.5 } else { 1.0 }))`.
/// Each product term is quantized to 44 fractional bits before summation.
#[inline]
pub const fn eval_mac_q64(
    p1_q64: i128,
    neg_p1: bool,
    w_q64: i128,
    p2_q64: i128,
    half: bool,
) -> DspWord {
    let t1 = if neg_p1 { -p1_q64 } else { p1_q64 };
    let sum = t1 + w_q64 + p2_q64;
    // NOTE: verify on silicon whether `/2` shifts before or after wrap/truncation
    // when |sum| >= 512.0. Here we halve on the wide accumulator first.
    let scaled = if half {
        let is_neg = sum < 0;
        let mag = sum.unsigned_abs() >> 1;
        if is_neg { -(mag as i128) } else { mag as i128 }
    } else {
        sum
    };
    pack_q64(scaled)
}

/// Wrap Q63.64 value into `[-1.0, 1.0)`.
#[inline]
pub const fn wrap_unit_q64(q: i128) -> i128 {
    (q + ONE_Q64).rem_euclid(TWO_Q64) - ONE_Q64
}

/// Scale a DspWord by `2^shift` (positive = left, negative = right).
#[inline]
pub const fn scale_pow2(x: DspWord, shift: i32) -> DspWord {
    if x.is_zero() {
        return DspWord::ZERO;
    }
    let is_neg = x.sign();
    let mag = x.to_q64().unsigned_abs();
    let scaled = if shift >= 0 {
        let s = shift as u32;
        if s >= 73 {
            // Multiple of 512.0 wraps to 0 mod 512.
            0
        } else {
            (mag << s) % EXP3_LIMIT_Q64
        }
    } else {
        let s = (-shift) as u32;
        if s >= 128 { 0 } else { mag >> s }
    };
    let signed = if is_neg { -(scaled as i128) } else { scaled as i128 };
    pack_q64(signed)
}

/// Exact `floor(x)` in DspWord.
#[inline]
pub const fn floor_word(x: DspWord) -> DspWord {
    let int_floor = x.to_q64() >> 64;
    pack_q64(int_floor << 64)
}

/// Exact `ceil(x)` in DspWord.
#[inline]
pub const fn ceil_word(x: DspWord) -> DspWord {
    let mask = ONE_Q64 - 1;
    let int_ceil = (x.to_q64() + mask) >> 64;
    pack_q64(int_ceil << 64)
}

/// Exact `trunc(x)` as integer (used by `frexp1` variable shift).
#[inline]
pub const fn trunc_to_i32(x: DspWord) -> i32 {
    let q = x.to_q64();
    let mag = (q.unsigned_abs() >> 64) as i32;
    if q < 0 { -mag } else { mag }
}

/// RoundHalfToEven packer used only by `DspWord::from_f64_nearest`.
fn pack_q64_nearest(mag: u128, is_neg: bool) -> DspWord {
    if mag == 0 {
        return DspWord::ZERO;
    }
    if mag >= EXP3_LIMIT_Q64 {
        return DspWord::from_parts(is_neg, MAX_EXP, MANT_MASK);
    }

    let mut exp: u8 = 0;
    while exp < MAX_EXP {
        let limit = 1u128 << (BASE_Q64_SHIFT + 4 * (exp as u32) + MANT_BITS);
        if mag < limit {
            break;
        }
        exp += 1;
    }

    let shift = BASE_Q64_SHIFT + 4 * (exp as u32);
    let int_part = mag >> shift;
    let frac = mag & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    let round_up = frac > half || (frac == half && (int_part & 1) == 1);
    let mut mant = int_part + u128::from(round_up);

    if mant > (MANT_MASK as u128) {
        if exp < MAX_EXP {
            exp += 1;
            mant >>= 4;
        } else {
            mant = MANT_MASK as u128;
        }
    }

    if mant == 0 {
        DspWord::ZERO
    } else {
        DspWord::from_parts(is_neg, exp, mant as u32)
    }
}