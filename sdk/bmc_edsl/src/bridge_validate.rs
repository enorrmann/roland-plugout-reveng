use std::collections::{BTreeMap, BTreeSet};
use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::bridge::{
    BridgeAction, BridgeSpec, CmpBound, InputBind, LoweringPolicy, OpKind, OutputBind,
    VariantRule, VariantSelector, parse_bank, parse_hreg,
};

// =============================================================================
// Minimal Typed View of `isa.json`
// =============================================================================

#[derive(Copy, Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum IsaStatus {
    Exact,
    Measured,
    Inferred,
    Fitted,
    Unknown,
    Raw,
}

impl IsaStatus {
    #[inline]
    pub const fn is_certified(self) -> bool {
        matches!(self, Self::Exact | Self::Measured)
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct IsaDoc {
    pub instructions: Vec<IsaFamily>,
    pub classes: BTreeMap<String, JsonValue>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct IsaFamily {
    pub name: String,
    #[serde(default)]
    pub operands: Vec<IsaOperand>,
    #[serde(default)]
    pub mode_is_selector: bool,
    pub variants: Vec<IsaVariant>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct IsaOperand {
    pub name: String,
    #[serde(default)]
    pub immediate: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct IsaVariant {
    pub mnemonic: String,
    pub status: IsaStatus,
    #[serde(default)]
    pub when: BTreeMap<String, JsonValue>,
    #[serde(default)]
    pub fields: BTreeMap<String, JsonValue>,
    #[serde(default)]
    pub uses_slot: Option<bool>,
    #[serde(default)]
    pub mode_is_selector: Option<bool>,
    #[serde(default)]
    pub immediate_bits: Option<u8>,
    #[serde(default)]
    pub coef_bits: Option<u8>,
    #[serde(default)]
    pub hidden_reg: Option<u8>,
    #[serde(default)]
    pub quarantine: Option<JsonValue>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct IsaClassEntry {
    pub layout: String,
    pub status: IsaStatus,
    #[serde(default)]
    pub body_lengths: Vec<u8>,
    #[serde(default)]
    pub status_by_length: BTreeMap<String, IsaStatus>,
}

// =============================================================================
// Validation Output & Errors
// =============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BridgeError {
    /// A certified (exact/measured, non-quarantined) variant in `isa.json` has no bridge rule.
    UnmappedCertifiedVariant { family: String, mnemonic: String, variant_idx: usize },
    /// A certified variant was mapped to `Opaque` or `OpaqueOnly`.
    CertifiedMappedOpaque { family: String, mnemonic: String, variant_idx: usize },
    /// An uncertified or quarantined variant was marked emittable (`LoweringPolicy::Both`).
    UncertifiedMarkedEmittable {
        family: String,
        mnemonic: String,
        status: IsaStatus,
        quarantined: bool,
    },
    /// An uncertified/quarantined variant was mapped to `LiftOnly` without explicit opt-in.
    UncertifiedLiftWithoutOptIn { family: String, mnemonic: String },
    /// One `isa.json` variant matched more than one bridge rule.
    AmbiguousVariantMatch {
        family: String,
        mnemonic: String,
        variant_idx: usize,
        rule_indices: Vec<usize>,
    },
    /// A bridge rule matched zero variants in `isa.json` (stale/typo).
    DeadRule { rule_idx: usize, family: String, mnemonic: String },
    /// Duplicate mnemonic with mixed load/store or hreg semantics was not disambiguated.
    UndisambiguatedDuplicate { rule_idx: usize, family: String, mnemonic: String },
    /// Input/output count disagrees with `OpKind::sig()`.
    ArityMismatch {
        rule_idx: usize,
        op: OpKind,
        which: &'static str,
        expected: usize,
        got: usize,
    },
    /// Bridge rule references a field name that does not exist on the `isa.json` variant/family.
    UnknownIsaField { rule_idx: usize, family: String, mnemonic: String, field: String },
    /// `uses_slot` mismatch between `isa.json` and bridge binding.
    SlotMismatch { rule_idx: usize, family: String, mnemonic: String, isa_uses_slot: bool },
    /// `imm_width` declared on a variant where `mode_is_selector == true`.
    ImmediateOnSelectorMode { rule_idx: usize, family: String, mnemonic: String },
    /// `imm_width` disagrees with `isa.json`'s `coef_bits` or `immediate_bits`.
    ImmWidthMismatch {
        rule_idx: usize,
        mnemonic: String,
        isa_bits: u8,
        bridge_bits: u8,
    },
    /// Invalid bank/hreg attribute number.
    InvalidAttr { rule_idx: usize, detail: String },
    /// Canonical `OpKind` has no `LoweringPolicy::Both` rule (backend cannot emit it).
    UnlowerableIrOp(OpKind),
    /// Invalid VLIW class layout in `isa.json` (e.g. M/N count mismatch).
    InvalidClassLayout { class_hex: String, layout: String, reason: String },
}

#[derive(Clone, Debug)]
pub struct CertifiedClass {
    pub class_id: u16,
    pub layout: String,
    /// `None` means certified for all valid lengths; `Some(lens)` restricts to those body lengths.
    pub certified_lengths: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct ValidatedIsa {
    /// `(family_idx, variant_idx)` -> `rule_idx`
    pub variant_to_rule: BTreeMap<(usize, usize), usize>,
    /// VLIW classes legal for CP-SAT scheduling and emission.
    pub certified_classes: Vec<CertifiedClass>,
}

// =============================================================================
// Core Validator
// =============================================================================

pub fn validate_bridge(isa: &IsaDoc, bridge: &BridgeSpec) -> Result<ValidatedIsa, Vec<BridgeError>> {
    let mut errors = Vec::new();
    let mut variant_to_rule = BTreeMap::new();
    let mut rule_match_counts = vec![0usize; bridge.rules.len()];
    let mut rule_matched_variants: Vec<Vec<(usize, usize)>> = vec![Vec::new(); bridge.rules.len()];
    let mut lowerable_ops: BTreeSet<OpKind> = BTreeSet::new();

    // 1. Match every `isa.json` variant against bridge rules.
    for (f_idx, fam) in isa.instructions.iter().enumerate() {
        for (v_idx, var) in fam.variants.iter().enumerate() {
            let matches: Vec<usize> = bridge
                .rules
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    r.family == fam.name
                        && r.mnemonic == var.mnemonic
                        && selector_matches(&r.selector, var)
                })
                .map(|(i, _)| i)
                .collect();

            let is_quarantined = var.quarantine.is_some();
            let is_certified = var.status.is_certified() && !is_quarantined;

            if matches.len() > 1 {
                errors.push(BridgeError::AmbiguousVariantMatch {
                    family: fam.name.clone(),
                    mnemonic: var.mnemonic.clone(),
                    variant_idx: v_idx,
                    rule_indices: matches,
                });
                continue;
            }

            let Some(&r_idx) = matches.first() else {
                if is_certified {
                    errors.push(BridgeError::UnmappedCertifiedVariant {
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                        variant_idx: v_idx,
                    });
                }
                continue;
            };

            rule_match_counts[r_idx] += 1;
            rule_matched_variants[r_idx].push((f_idx, v_idx));
            variant_to_rule.insert((f_idx, v_idx), r_idx);

            let rule = &bridge.rules[r_idx];

            // 2. Certification & quarantine gate checks.
            if is_certified {
                if matches!(rule.action, BridgeAction::Opaque { .. })
                    || rule.policy == LoweringPolicy::OpaqueOnly
                {
                    errors.push(BridgeError::CertifiedMappedOpaque {
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                        variant_idx: v_idx,
                    });
                }
            } else {
                if rule.policy == LoweringPolicy::Both {
                    errors.push(BridgeError::UncertifiedMarkedEmittable {
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                        status: var.status,
                        quarantined: is_quarantined,
                    });
                } else if rule.policy == LoweringPolicy::LiftOnly && !rule.allow_uncertified_lift {
                    errors.push(BridgeError::UncertifiedLiftWithoutOptIn {
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                    });
                }
            }

            // 3. Operand, arity, slot, and immediate-width checks.
            if let BridgeAction::Map(ref mapping) = rule.action {
                let uses_slot = var.uses_slot.unwrap_or(false);
                let expected_in = mapping.op.expected_inputs(&mapping.attrs, uses_slot);
                if mapping.inputs.len() != expected_in {
                    errors.push(BridgeError::ArityMismatch {
                        rule_idx: r_idx,
                        op: mapping.op,
                        which: "inputs",
                        expected: expected_in,
                        got: mapping.inputs.len(),
                    });
                }

                let expected_out = mapping.op.sig().outputs;
                if mapping.outputs.len() != expected_out {
                    errors.push(BridgeError::ArityMismatch {
                        rule_idx: r_idx,
                        op: mapping.op,
                        which: "outputs",
                        expected: expected_out,
                        got: mapping.outputs.len(),
                    });
                }

                if let Some(req_slot) = mapping.op.sig().takes_ref_slot {
                    if uses_slot != req_slot {
                        errors.push(BridgeError::SlotMismatch {
                            rule_idx: r_idx,
                            family: fam.name.clone(),
                            mnemonic: var.mnemonic.clone(),
                            isa_uses_slot: uses_slot,
                        });
                    }
                }
                let has_ref_bind = mapping.inputs.iter().any(|b| matches!(b, InputBind::RefSlot));
                if has_ref_bind != uses_slot {
                    errors.push(BridgeError::SlotMismatch {
                        rule_idx: r_idx,
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                        isa_uses_slot: uses_slot,
                    });
                }

                // Verify every field name referenced by input/output bindings exists in isa.json.
                let valid_fields: BTreeSet<&str> = fam
                    .operands
                    .iter()
                    .map(|o| o.name.as_str())
                    .chain(var.fields.keys().map(|k| k.as_str()))
                    .collect();

                for bind in &mapping.inputs {
                    let fname = match bind {
                        InputBind::Field { name }
                        | InputBind::NegField { name }
                        | InputBind::FieldOffset { name, .. }
                        | InputBind::DestRead { field: name }
                        | InputBind::Pow2Const { field: name, .. } => Some(name.as_str()),
                        InputBind::ImplicitReg { .. }
                        | InputBind::RefSlot
                        | InputBind::UnitFlags => None,
                    };
                    if let Some(f) = fname {
                        if !valid_fields.contains(f) {
                            errors.push(BridgeError::UnknownIsaField {
                                rule_idx: r_idx,
                                family: fam.name.clone(),
                                mnemonic: var.mnemonic.clone(),
                                field: f.to_string(),
                            });
                        }
                    }
                }
                for bind in &mapping.outputs {
                    let fname = match bind {
                        OutputBind::Field { name }
                        | OutputBind::FieldOffset { name, .. }
                        | OutputBind::OperandWrite { name } => name.as_str(),
                    };
                    if !valid_fields.contains(fname) {
                        errors.push(BridgeError::UnknownIsaField {
                            rule_idx: r_idx,
                            family: fam.name.clone(),
                            mnemonic: var.mnemonic.clone(),
                            field: fname.to_string(),
                        });
                    }
                }

                // Check `mode_is_selector` vs immediate declarations.
                let mode_is_sel = var.mode_is_selector.unwrap_or(fam.mode_is_selector);
                if mode_is_sel && mapping.imm_width.is_some() {
                    errors.push(BridgeError::ImmediateOnSelectorMode {
                        rule_idx: r_idx,
                        family: fam.name.clone(),
                        mnemonic: var.mnemonic.clone(),
                    });
                }

                // Check `coef_bits` / `immediate_bits` agreement when specified.
                if let (Some(isa_bits), Some(b_w)) = (var.coef_bits, mapping.imm_width) {
                    if isa_bits != b_w.bits() {
                        errors.push(BridgeError::ImmWidthMismatch {
                            rule_idx: r_idx,
                            mnemonic: var.mnemonic.clone(),
                            isa_bits,
                            bridge_bits: b_w.bits(),
                        });
                    }
                }

                // Validate static attributes.
                if let Some(b) = mapping.attrs.bank {
                    if parse_bank(b).is_none() {
                        errors.push(BridgeError::InvalidAttr {
                            rule_idx: r_idx,
                            detail: format!("invalid bank {}", b),
                        });
                    }
                }
                if let Some(h) = mapping.attrs.hreg {
                    if parse_hreg(h).is_none() {
                        errors.push(BridgeError::InvalidAttr {
                            rule_idx: r_idx,
                            detail: format!("invalid hreg {}", h),
                        });
                    }
                }

                if rule.policy == LoweringPolicy::Both && is_certified {
                    lowerable_ops.insert(mapping.op);
                }
            }
        }
    }

    // 4. Dead-rule check + duplicate-variant sanity check.
    for (r_idx, rule) in bridge.rules.iter().enumerate() {
        if rule_match_counts[r_idx] == 0 {
            errors.push(BridgeError::DeadRule {
                rule_idx: r_idx,
                family: rule.family.clone(),
                mnemonic: rule.mnemonic.clone(),
            });
        } else if rule_match_counts[r_idx] > 1 {
            // Multiple variants matched one rule (e.g. `ld` mode 254 + alt modes is ok
            // if all share the same R direction and hidden_reg; `ldb5` load+store or
            // `hset` h4..h7 is NOT ok).
            let mut dirs = BTreeSet::new();
            let mut hregs = BTreeSet::new();
            for &(f_idx, v_idx) in &rule_matched_variants[r_idx] {
                let v = &isa.instructions[f_idx].variants[v_idx];
                dirs.insert(when_r_direction(&v.when));
                hregs.insert(v.hidden_reg);
            }
            if dirs.len() > 1 || hregs.len() > 1 {
                errors.push(BridgeError::UndisambiguatedDuplicate {
                    rule_idx: r_idx,
                    family: rule.family.clone(),
                    mnemonic: rule.mnemonic.clone(),
                });
            }
        }
    }

    // 5. Reverse exhaustiveness: every canonical `OpKind` must be lowerable unless allowlisted.
    let lift_only_set: BTreeSet<OpKind> = bridge.lift_only_ops.iter().copied().collect();
    for &op in OpKind::ALL {
        if !lowerable_ops.contains(&op) && !lift_only_set.contains(&op) {
            errors.push(BridgeError::UnlowerableIrOp(op));
        }
    }

    // 6. Validate and extract certified VLIW `classes`.
    let mut certified_classes = Vec::new();
    for (key, val) in &isa.classes {
        if key.starts_with('$') {
            continue;
        }
        let Ok(entry) = serde_json::from_value::<IsaClassEntry>(val.clone()) else {
            continue;
        };
        let Some(class_id) = parse_hex_u16(key) else {
            errors.push(BridgeError::InvalidClassLayout {
                class_hex: key.clone(),
                layout: entry.layout.clone(),
                reason: "invalid hex class key".into(),
            });
            continue;
        };

        // Check unit letters and M/N pairing.
        let mut m_cnt = 0usize;
        let mut n_cnt = 0usize;
        let mut bad_char = None;
        for ch in entry.layout.chars() {
            match ch {
                'M' => m_cnt += 1,
                'N' => n_cnt += 1,
                'A' | 'B' | 'C' | 'T' | 'R' | 'I' => {}
                other => bad_char = Some(other),
            }
        }
        if let Some(ch) = bad_char {
            errors.push(BridgeError::InvalidClassLayout {
                class_hex: key.clone(),
                layout: entry.layout.clone(),
                reason: format!("unknown unit letter '{}'", ch),
            });
            continue;
        }
        if m_cnt != n_cnt {
            errors.push(BridgeError::InvalidClassLayout {
                class_hex: key.clone(),
                layout: entry.layout.clone(),
                reason: format!("M count ({}) != N count ({})", m_cnt, n_cnt),
            });
            continue;
        }

        if entry.status.is_certified() && entry.status_by_length.is_empty() {
            certified_classes.push(CertifiedClass {
                class_id,
                layout: entry.layout,
                certified_lengths: None,
            });
        } else if !entry.status_by_length.is_empty() {
            let lens: Vec<u8> = entry
                .status_by_length
                .iter()
                .filter(|(_, st)| st.is_certified())
                .filter_map(|(k, _)| k.parse::<u8>().ok())
                .collect();
            if !lens.is_empty() {
                certified_classes.push(CertifiedClass {
                    class_id,
                    layout: entry.layout,
                    certified_lengths: Some(lens),
                });
            }
        }
    }

    if errors.is_empty() {
        Ok(ValidatedIsa {
            variant_to_rule,
            certified_classes,
        })
    } else {
        Err(errors)
    }
}

fn selector_matches(sel: &VariantSelector, var: &IsaVariant) -> bool {
    if let Some(h) = sel.hidden_reg {
        if var.hidden_reg != Some(h) {
            return false;
        }
    }
    for (k, expected) in &sel.when_eq {
        let Some(v) = var.when.get(k) else { return false };
        if v.as_i64() != Some(*expected) {
            return false;
        }
    }
    for (k, bound) in &sel.when_cmp {
        let Some(v) = var.when.get(k) else { return false };
        let ok = match bound {
            CmpBound::Lt8 => v.get("lt").and_then(|x| x.as_i64()) == Some(8),
            CmpBound::Ge8 => v.get("ge").and_then(|x| x.as_i64()) == Some(8),
        };
        if !ok {
            return false;
        }
    }
    for (k, expected) in &sel.when_in {
        let Some(arr) = var.when.get(k).and_then(|v| v.get("in")).and_then(|v| v.as_array()) else {
            return false;
        };
        let got: Vec<i64> = arr.iter().filter_map(|x| x.as_i64()).collect();
        if got != *expected {
            return false;
        }
    }
    true
}

fn when_r_direction(when: &BTreeMap<String, JsonValue>) -> Option<bool> {
    let r = when.get("R")?;
    if r.get("lt").and_then(|x| x.as_i64()) == Some(8) {
        Some(false) // load
    } else if r.get("ge").and_then(|x| x.as_i64()) == Some(8) {
        Some(true) // store
    } else {
        None
    }
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    u16::from_str_radix(hex, 16).ok()
}