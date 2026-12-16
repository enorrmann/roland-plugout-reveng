use std::collections::{BTreeMap, BTreeSet};
use serde::Deserialize;

use crate::bridge::{
    BridgeAction, BridgeSpec, ControlRole, InputBind, OpAttrs, OpKind, OpMapping, OutputBind,
    TermShape, VariantRule, parse_bank, parse_flag_group, parse_hreg,
};
use crate::bridge_validate::{IsaDoc, ValidatedIsa};
use crate::ir::{
    Block, BlockId, CondCode, CondPred, CoreKind, HReg, Inst, InstId, JumpTarget, Kernel,
    MacTerm, MemAddr, MemBank, MemRef, Op, Operand, PokedDecl, PokedId, RingShift, SourceOrigin,
    Terminator, ValueId, VerifyError,
};
use crate::numfmt::{DspWord, ImmWidth};

// =============================================================================
// 1. Disassembler Input Boundary (`serde`-friendly for Python `disasm/` JSON)
// =============================================================================

#[derive(Clone, Debug, Deserialize)]
pub struct DecodedProgram {
    pub name: String,
    pub bundles: Vec<DecodedBundle>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DecodedBundle {
    pub bundle_index: u32,
    pub word_offset: u32,
    pub class_id: u16,
    pub raw_words: Vec<u16>,
    pub units: Vec<DecodedUnit>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DecodedUnit {
    /// Positional slot index inside this bundle (used by `cond` skip lists and `setflags`).
    pub unit_slot: u8,
    /// Family name from `isa.json` (`alu_a`, `alu_b`, `mac`, `transfer`, `cond`, `jmp`, ...).
    pub family: String,
    /// Exact mnemonic from `isa.json` (or `"raw"` for undecodable words).
    pub mnemonic: String,
    /// Optional exact index into `isa.json` `family.variants` (skips fallback disambiguation).
    #[serde(default)]
    pub variant_idx: Option<usize>,
    /// Raw 16-bit word(s) belonging to this unit (preserved verbatim for `Op::Opaque`).
    #[serde(default)]
    pub raw_words: Vec<u16>,
    /// Named operands keyed by `isa.json` field name (`D`, `X`, `Y`, `Z`, `C`, `W`, `R`, `N`, `value`, `ref`, ...).
    #[serde(default)]
    pub fields: BTreeMap<String, DecodedOperand>,
    /// Populated when `family == "cond"`.
    #[serde(default)]
    pub cond: Option<DecodedCond>,
    /// Populated when `family == "jmp"`: resolved target `bundle_index`.
    #[serde(default)]
    pub jump_target_bundle: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecodedOperand {
    /// Register `0..=7`, with `negated = true` only when the ISA field's negate bit is active.
    Reg { reg: u8, #[serde(default)] negated: bool },
    /// Decoded immediate literal plus its PRG RAM `word_offset` for `PokedImm` matching.
    Imm { raw: u32, width: ImmWidth, #[serde(default)] word_offset: Option<u32> },
    /// Plain integer field (`Y` shift/offset, `N` table index, `R` group, etc.).
    Number { value: i32 },
    /// Direct 16-bit memory reference `[ref]` from transfer slot.
    Ref { flat_addr: u16 },
    /// Hidden register `h4..h7`.
    HReg { reg: u8 },
}

#[derive(Clone, Debug, Deserialize)]
pub struct DecodedCond {
    pub cc: u8,
    pub negate: bool,
    /// Unit slot indices skipped when the condition evaluates to `true`.
    #[serde(default)]
    pub skip_on_true: Vec<u8>,
    /// Unit slot indices skipped when the condition evaluates to `false`.
    #[serde(default)]
    pub skip_on_false: Vec<u8>,
}

// =============================================================================
// 2. Lift Configuration & Errors
// =============================================================================

#[derive(Clone, Debug)]
pub struct PokedSpec {
    pub name: String,
    pub width: ImmWidth,
}

#[derive(Clone, Debug, Default)]
pub struct LiftConfig {
    /// Runtime-patched immediates keyed by PRG RAM `word_offset`.
    pub poked_by_word_offset: BTreeMap<u32, PokedSpec>,
    /// Fallback poke table keyed by `(bundle_index, unit_slot, field_name)`.
    pub poked_by_site: BTreeMap<(u32, u8, String), PokedSpec>,
    /// Known hardware Bank-0 sample-clock ring shifts (e.g. `[0x0086, 0x0087, 0x0088]`).
    pub ring_shifts: Vec<RingShift>,
}

#[derive(Clone, Debug)]
pub enum LiftError {
    EmptyProgram,
    InvalidJumpTarget { from_bundle: u32, target_bundle: u32 },
    MissingField { bundle: u32, slot: u8, mnemonic: String, field: String },
    BadOperandKind { bundle: u32, slot: u8, mnemonic: String, field: String, expected: &'static str },
    InvalidAttr { bundle: u32, slot: u8, detail: String },
    InvalidSetFlagsTarget { bundle: u32, slot: u8, target_slot: u8 },
    MultiGuardEffect { bundle: u32, slot: u8, mnemonic: String },
    MultipleJumpsInBundle { bundle: u32 },
    PendingLatencyAcrossTerminator { bundle: u32, reg: u8 },
    Verify(VerifyError),
}

// =============================================================================
// 3. Rule Index (fast lookup over `ValidatedIsa`)
// =============================================================================

pub struct RuleIndex<'a> {
    bridge: &'a BridgeSpec,
    by_variant: BTreeMap<(String, usize), usize>,
    by_mnemonic: BTreeMap<(String, String), Vec<(usize, usize)>>,
    isa: &'a IsaDoc,
}

impl<'a> RuleIndex<'a> {
    pub fn build(isa: &'a IsaDoc, bridge: &'a BridgeSpec, validated: &'a ValidatedIsa) -> Self {
        let mut by_variant = BTreeMap::new();
        let mut by_mnemonic: BTreeMap<(String, String), Vec<(usize, usize)>> = BTreeMap::new();
        for (&(f_idx, v_idx), &r_idx) in &validated.variant_to_rule {
            let fam = &isa.instructions[f_idx];
            let var = &fam.variants[v_idx];
            by_variant.insert((fam.name.clone(), v_idx), r_idx);
            by_mnemonic
                .entry((fam.name.clone(), var.mnemonic.clone()))
                .or_default()
                .push((v_idx, r_idx));
        }
        Self { bridge, by_variant, by_mnemonic, isa }
    }

    fn resolve(&self, unit: &DecodedUnit) -> Option<&'a VariantRule> {
        if let Some(v_idx) = unit.variant_idx {
            let r_idx = *self.by_variant.get(&(unit.family.clone(), v_idx))?;
            return Some(&self.bridge.rules[r_idx]);
        }
        let candidates = self.by_mnemonic.get(&(unit.family.clone(), unit.mnemonic.clone()))?;
        if candidates.len() == 1 {
            return Some(&self.bridge.rules[candidates[0].1]);
        }
        // Fallback disambiguation by `hreg` (for `hset`) or `mode` if provided in `fields`.
        let mode_num = match unit.fields.get("mode") {
            Some(DecodedOperand::Number { value }) => Some(*value as i64),
            _ => None,
        };
        let hreg_num = match unit.fields.get("index") {
            Some(DecodedOperand::HReg { reg }) => Some(*reg),
            Some(DecodedOperand::Number { value }) => Some(*value as u8),
            _ => None,
        };
        let f_idx = self.isa.instructions.iter().position(|f| f.name == unit.family)?;
        for &(v_idx, r_idx) in candidates {
            let var = &self.isa.instructions[f_idx].variants[v_idx];
            if let Some(h) = hreg_num {
                if var.hidden_reg == Some(h) {
                    return Some(&self.bridge.rules[r_idx]);
                }
            }
            if let Some(m) = mode_num {
                if var.when.get("mode").and_then(|v| v.as_i64()) == Some(m) {
                    return Some(&self.bridge.rules[r_idx]);
                }
            }
        }
        None
    }
}

// =============================================================================
// 4. Entry Point & Mechanical Lifter
// =============================================================================

pub fn lift_program(
    prog: &DecodedProgram,
    isa: &IsaDoc,
    bridge: &BridgeSpec,
    validated: &ValidatedIsa,
    cfg: &LiftConfig,
) -> Result<Kernel, LiftError> {
    if prog.bundles.is_empty() {
        return Err(LiftError::EmptyProgram);
    }
    let index = RuleIndex::build(isa, bridge, validated);
    let mut lifter = Lifter::new(prog, index, cfg)?;
    lifter.lift_all()
}

struct PendingWrite {
    ready_at_bundle: u32,
    reg: u8,
    val: ValueId,
    guards: Vec<CondPred>,
    origin: SourceOrigin,
}

#[derive(Copy, Clone)]
enum SlotOutcome {
    Value(ValueId),
    Cmp,
}

struct Lifter<'a> {
    prog: &'a DecodedProgram,
    index: RuleIndex<'a>,
    cfg: &'a LiftConfig,
    /// `bundle_idx` -> `BlockId` for every block leader.
    leader_to_block: BTreeMap<usize, BlockId>,
    /// Ordered ranges `(start_idx, end_idx_exclusive)` per block.
    block_ranges: Vec<(usize, usize)>,
    blocks: Vec<Block>,
    poked_imms: Vec<PokedDecl>,
    poked_cache: BTreeMap<String, PokedId>,
    next_val: u32,
    next_inst: u32,
}

impl<'a> Lifter<'a> {
    fn new(prog: &'a DecodedProgram, index: RuleIndex<'a>, cfg: &'a LiftConfig) -> Result<Self, LiftError> {
        let n = prog.bundles.len();
        let mut leaders = BTreeSet::new();
        leaders.insert(0usize);

        // Map `bundle_index` (which may differ from array position if sparse) -> position.
        let mut idx_to_pos = BTreeMap::new();
        for (pos, b) in prog.bundles.iter().enumerate() {
            idx_to_pos.insert(b.bundle_index, pos);
        }

        for (pos, b) in prog.bundles.iter().enumerate() {
            for u in &b.units {
                if let Some(target_idx) = u.jump_target_bundle {
                    let Some(&target_pos) = idx_to_pos.get(&target_idx) else {
                        return Err(LiftError::InvalidJumpTarget {
                            from_bundle: b.bundle_index,
                            target_bundle: target_idx,
                        });
                    };
                    leaders.insert(target_pos);
                    if pos + 1 < n {
                        leaders.insert(pos + 1);
                    }
                }
            }
        }

        let leader_list: Vec<usize> = leaders.into_iter().collect();
        let mut leader_to_block = BTreeMap::new();
        let mut block_ranges = Vec::with_capacity(leader_list.len());
        let mut blocks = Vec::with_capacity(leader_list.len());
        let mut next_val = 0u32;

        for (bi, &start) in leader_list.iter().enumerate() {
            let end = leader_list.get(bi + 1).copied().unwrap_or(n);
            let bid = BlockId(bi as u32);
            leader_to_block.insert(start, bid);
            block_ranges.push((start, end));

            // Allocate 8 SSA block params (`r0..r7`) for every non-entry block;
            // dead ones are stripped automatically after lifting.
            let params = if bi == 0 {
                Vec::new()
            } else {
                (0..8)
                    .map(|_| {
                        let v = ValueId(next_val);
                        next_val += 1;
                        v
                    })
                    .collect()
            };
            blocks.push(Block {
                id: bid,
                params,
                insts: Vec::new(),
                term: Terminator::Return,
            });
        }

        Ok(Self {
            prog,
            index,
            cfg,
            leader_to_block,
            block_ranges,
            blocks,
            poked_imms: Vec::new(),
            poked_cache: BTreeMap::new(),
            next_val,
            next_inst: 0,
        })
    }

    fn alloc_val(&mut self) -> ValueId {
        let v = ValueId(self.next_val);
        self.next_val += 1;
        v
    }

    fn emit(&mut self, blk: usize, pred: Option<CondPred>, op: Op, origin: Option<SourceOrigin>) -> Vec<ValueId> {
        let n = op.num_results();
        let results: Vec<ValueId> = (0..n).map(|_| self.alloc_val()).collect();
        let id = InstId(self.next_inst);
        self.next_inst += 1;
        self.blocks[blk].insts.push(Inst { id, results: results.clone(), pred, op, origin });
        results
    }

    fn lift_all(&mut self) -> Result<Kernel, LiftError> {
        let mut idx_to_pos = BTreeMap::new();
        for (pos, b) in self.prog.bundles.iter().enumerate() {
            idx_to_pos.insert(b.bundle_index, pos);
        }

        let num_blocks = self.blocks.len();
        for bi in 0..num_blocks {
            let (start, end) = self.block_ranges[bi];
            let mut regs = if bi == 0 {
                // Zero-initialize `r0..r7` at entry so any live-in read stays valid SSA.
                core::array::from_fn(|_| {
                    self.emit(0, None, Op::Mov(Operand::Imm(DspWord::ZERO, ImmWidth::Imm16)), None)[0]
                })
            } else {
                core::array::from_fn(|r| self.blocks[bi].params[r])
            };
            let mut pending: Vec<PendingWrite> = Vec::new();
            let mut explicit_term: Option<Terminator> = None;

            for pos in start..end {
                let bundle = &self.prog.bundles[pos];

                // 1. Commit any 1-cycle delayed loads (`ldreg_b*`) maturing before this bundle reads.
                let mut still_pending = Vec::new();
                for pw in pending.drain(..) {
                    if pw.ready_at_bundle <= bundle.bundle_index {
                        self.commit_reg_write(bi, &mut regs, pw.reg, pw.val, &pw.guards, pw.origin);
                    } else {
                        still_pending.push(pw);
                    }
                }
                pending = still_pending;

                // 2. Collect per-unit execution guards from all `cond` units in this bundle.
                let (guards_by_slot, never_exec_slots) = collect_cond_guards(bundle);

                // Snapshot pre-bundle register state (all reads see pre-bundle values).
                let snap_regs = regs;
                let mut slot_outcomes: BTreeMap<u8, SlotOutcome> = BTreeMap::new();
                let mut deferred_setflags: Vec<(&DecodedUnit, &OpMapping)> = Vec::new();
                let mut jump_unit: Option<(&DecodedUnit, u32)> = None;
                let mut writes_this_bundle: Vec<(u8, ValueId, Vec<CondPred>, u8, SourceOrigin)> = Vec::new();

                // 3. Pass A: lift every non-`cond`, non-`jmp`, non-`setflags` unit.
                for unit in &bundle.units {
                    if never_exec_slots.contains(&unit.unit_slot) {
                        continue;
                    }
                    let origin = SourceOrigin {
                        bundle_index: bundle.bundle_index,
                        word_offset: bundle.word_offset,
                        unit_slot: unit.unit_slot,
                    };
                    let unit_guards = guards_by_slot.get(&unit.unit_slot).cloned().unwrap_or_default();

                    match self.index.resolve(unit).map(|r| &r.action) {
                        Some(BridgeAction::Nop) => {}
                        Some(BridgeAction::BundleControl { role: ControlRole::Condition }) => {}
                        Some(BridgeAction::BundleControl { role: ControlRole::Jump }) => {
                            if jump_unit.is_some() {
                                return Err(LiftError::MultipleJumpsInBundle { bundle: bundle.bundle_index });
                            }
                            let target_idx = unit.jump_target_bundle.ok_or_else(|| LiftError::MissingField {
                                bundle: bundle.bundle_index,
                                slot: unit.unit_slot,
                                mnemonic: unit.mnemonic.clone(),
                                field: "jump_target_bundle".into(),
                            })?;
                            jump_unit = Some((unit, target_idx));
                        }
                        Some(BridgeAction::Map(mapping)) if mapping.op == OpKind::SetFlags => {
                            deferred_setflags.push((unit, mapping));
                        }
                        Some(BridgeAction::Map(mapping)) => {
                            let is_effectful = mapping.outputs.is_empty()
                                || matches!(
                                    mapping.op,
                                    OpKind::LoadDirect | OpKind::LoadIndexed | OpKind::LoadRegIndirect
                                );
                            let inst_pred = if is_effectful && mapping.outputs.is_empty() {
                                single_guard_or_err(&unit_guards, bundle.bundle_index, unit)?
                            } else {
                                None
                            };

                            let ir_op = self.build_ir_op(bi, bundle, unit, mapping, &snap_regs)?;
                            let is_cmp = matches!(ir_op, Op::Cmp(..));
                            let outs = self.emit(bi, inst_pred, ir_op, Some(origin));

                            if is_cmp {
                                slot_outcomes.insert(unit.unit_slot, SlotOutcome::Cmp);
                            } else if let Some(&v0) = outs.first() {
                                slot_outcomes.insert(unit.unit_slot, SlotOutcome::Value(v0));
                            }

                            for (out_bind, &val_id) in mapping.outputs.iter().zip(outs.iter()) {
                                let dst_reg = resolve_output_reg(bundle, unit, out_bind)?;
                                writes_this_bundle.push((
                                    dst_reg,
                                    val_id,
                                    unit_guards.clone(),
                                    mapping.latency_cycles,
                                    origin,
                                ));
                            }
                        }
                        // Unmapped / uncertified / quarantined / `raw` -> conservative `Op::Opaque`.
                        Some(BridgeAction::Opaque { .. }) | None => {
                            let pred = single_guard_or_err(&unit_guards, bundle.bundle_index, unit)?;
                            let inputs: Vec<Operand> = snap_regs.iter().map(|&v| Operand::Val(v)).collect();
                            let raw_words = if unit.raw_words.is_empty() {
                                bundle.raw_words.clone()
                            } else {
                                unit.raw_words.clone()
                            };
                            let outs = self.emit(
                                bi,
                                pred,
                                Op::Opaque {
                                    tag: format!("{}:{}", unit.family, unit.mnemonic),
                                    raw_words,
                                    inputs,
                                    num_outputs: 8,
                                },
                                Some(origin),
                            );
                            for (r, &v) in outs.iter().enumerate() {
                                writes_this_bundle.push((r as u8, v, unit_guards.clone(), 0, origin));
                            }
                        }
                    }
                }

                // 4. Pass B: lift `setflags` units now that same-bundle unit outcomes exist.
                for (unit, _mapping) in deferred_setflags {
                    let origin = SourceOrigin {
                        bundle_index: bundle.bundle_index,
                        word_offset: bundle.word_offset,
                        unit_slot: unit.unit_slot,
                    };
                    let unit_guards = guards_by_slot.get(&unit.unit_slot).cloned().unwrap_or_default();
                    let pred = single_guard_or_err(&unit_guards, bundle.bundle_index, unit)?;

                    let raw_g = field_number(bundle, unit, "R")?;
                    let group_num = if raw_g >= 8 { (raw_g - 8) as u8 } else { raw_g as u8 };
                    let group = parse_flag_group(group_num).ok_or_else(|| LiftError::InvalidAttr {
                        bundle: bundle.bundle_index,
                        slot: unit.unit_slot,
                        detail: format!("invalid setflags group {}", raw_g),
                    })?;
                    let target_slot = field_number(bundle, unit, "Y")? as u8;
                    let src = match slot_outcomes.get(&target_slot) {
                        Some(SlotOutcome::Value(v)) => Some(*v),
                        Some(SlotOutcome::Cmp) => None,
                        None => {
                            return Err(LiftError::InvalidSetFlagsTarget {
                                bundle: bundle.bundle_index,
                                slot: unit.unit_slot,
                                target_slot,
                            });
                        }
                    };
                    self.emit(bi, pred, Op::SetFlags { group, src }, Some(origin));
                }

                // 5. Pass C: commit register writes (or queue 1-cycle latency writes).
                for (dst_reg, val_id, guards, latency, origin) in writes_this_bundle {
                    if latency == 0 {
                        self.commit_reg_write(bi, &mut regs, dst_reg, val_id, &guards, origin);
                    } else {
                        pending.push(PendingWrite {
                            ready_at_bundle: bundle.bundle_index + (latency as u32) + 1,
                            reg: dst_reg,
                            val: val_id,
                            guards,
                            origin,
                        });
                    }
                }

                // 6. Pass D: handle `jmp` terminator if present in this bundle.
                if let Some((j_unit, target_idx)) = jump_unit {
                    if let Some(pw) = pending.first() {
                        return Err(LiftError::PendingLatencyAcrossTerminator {
                            bundle: bundle.bundle_index,
                            reg: pw.reg,
                        });
                    }
                    let target_pos = idx_to_pos[&target_idx];
                    let target_bid = self.leader_to_block[&target_pos];
                    let target_args = self.make_jump_args(target_bid, &regs);

                    let j_guards = guards_by_slot.get(&j_unit.unit_slot).cloned().unwrap_or_default();
                    let j_pred = single_guard_or_err(&j_guards, bundle.bundle_index, j_unit)?;

                    explicit_term = Some(match j_pred {
                        None => Terminator::Jump(JumpTarget { block: target_bid, args: target_args }),
                        Some(cond) => {
                            let fallthrough = if pos + 1 < self.prog.bundles.len() {
                                let fb = self.leader_to_block[&(pos + 1)];
                                JumpTarget { block: fb, args: self.make_jump_args(fb, &regs) }
                            } else {
                                // Conditional jump on last bundle: allocate synthetic exit block.
                                let exit_bid = BlockId(self.blocks.len() as u32);
                                self.blocks.push(Block {
                                    id: exit_bid,
                                    params: Vec::new(),
                                    insts: Vec::new(),
                                    term: Terminator::Return,
                                });
                                JumpTarget { block: exit_bid, args: Vec::new() }
                            };
                            Terminator::Branch {
                                cond,
                                if_true: JumpTarget { block: target_bid, args: target_args },
                                if_false: fallthrough,
                            }
                        }
                    });
                }
            }

            // Flush any pending writebacks that would only matter after block exit if returning.
            if explicit_term.is_none() && end < self.prog.bundles.len() {
                if let Some(pw) = pending.first() {
                    return Err(LiftError::PendingLatencyAcrossTerminator {
                        bundle: self.prog.bundles[end - 1].bundle_index,
                        reg: pw.reg,
                    });
                }
                let next_bid = self.leader_to_block[&end];
                let args = self.make_jump_args(next_bid, &regs);
                self.blocks[bi].term = Terminator::Jump(JumpTarget { block: next_bid, args });
            } else {
                self.blocks[bi].term = explicit_term.unwrap_or(Terminator::Return);
            }
        }

        prune_dead_block_params(&mut self.blocks);

        let kernel = Kernel {
            name: self.prog.name.clone(),
            entry: BlockId(0),
            blocks: std::mem::take(&mut self.blocks),
            poked_imms: std::mem::take(&mut self.poked_imms),
            ring_shifts: self.cfg.ring_shifts.clone(),
            sym_slots: Vec::new(),
            required_core: CoreKind::Standard,
            num_values: self.next_val,
        };
        kernel.validate().map_err(LiftError::Verify)?;
        Ok(kernel)
    }

    fn make_jump_args(&self, target: BlockId, regs: &[ValueId; 8]) -> Vec<ValueId> {
        if target.0 == 0 { Vec::new() } else { regs.to_vec() }
    }

    fn commit_reg_write(
        &mut self,
        blk: usize,
        regs: &mut [ValueId; 8],
        reg: u8,
        new_val: ValueId,
        guards: &[CondPred],
        origin: SourceOrigin,
    ) {
        let r = (reg & 7) as usize;
        if guards.is_empty() {
            regs[r] = new_val;
            return;
        }
        let old_val = regs[r];
        let mut merged = new_val;
        // Chain selects so `new_val` wins iff every guard in `guards` is true.
        for &cond in guards.iter().rev() {
            merged = self.emit(
                blk,
                None,
                Op::Select {
                    cond,
                    on_true: Operand::Val(merged),
                    on_false: Operand::Val(old_val),
                },
                Some(origin),
            )[0];
        }
        regs[r] = merged;
    }

    fn resolve_operand(
        &mut self,
        blk: usize,
        bundle: &DecodedBundle,
        unit: &DecodedUnit,
        bind: &InputBind,
        snap_regs: &[ValueId; 8],
        mapping: &OpMapping,
    ) -> Result<Operand, LiftError> {
        match bind {
            InputBind::Field { name } => {
                self.decode_field_operand(bundle, unit, name, false, snap_regs, mapping.imm_width)
            }
            InputBind::NegField { name } => {
                let op = self.decode_field_operand(bundle, unit, name, false, snap_regs, mapping.imm_width)?;
                Ok(self.negate_operand(blk, op))
            }
            InputBind::DestRead { field } => {
                let r = field_reg(bundle, unit, field)?;
                Ok(Operand::Val(snap_regs[(r & 7) as usize]))
            }
            InputBind::FieldOffset { name, offset } => {
                let r = field_reg(bundle, unit, name)?;
                Ok(Operand::Val(snap_regs[((r + offset) & 7) as usize]))
            }
            InputBind::ImplicitReg { reg } => Ok(Operand::Val(snap_regs[(*reg & 7) as usize])),
            InputBind::Pow2Const { field, bias } => {
                let y = field_number(bundle, unit, field)? as i8;
                Ok(Operand::Imm(DspWord::pow2(y + *bias), ImmWidth::Imm16))
            }
            InputBind::RefSlot | InputBind::UnitFlags => Err(LiftError::BadOperandKind {
                bundle: bundle.bundle_index,
                slot: unit.unit_slot,
                mnemonic: unit.mnemonic.clone(),
                field: "<special>".into(),
                expected: "value/imm operand",
            }),
        }
    }

    fn decode_field_operand(
        &mut self,
        bundle: &DecodedBundle,
        unit: &DecodedUnit,
        name: &str,
        force_unnegated: bool,
        snap_regs: &[ValueId; 8],
        default_width: Option<ImmWidth>,
    ) -> Result<Operand, LiftError> {
        let raw_op = unit.fields.get(name).ok_or_else(|| LiftError::MissingField {
            bundle: bundle.bundle_index,
            slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(),
            field: name.into(),
        })?;

        match raw_op {
            DecodedOperand::Reg { reg, negated } => {
                let v = snap_regs[(*reg & 7) as usize];
                if *negated && !force_unnegated {
                    Ok(Operand::NegVal(v))
                } else {
                    Ok(Operand::Val(v))
                }
            }
            DecodedOperand::Imm { raw, width, word_offset } => {
                let eff_width = default_width.unwrap_or(*width);
                let poked_spec = word_offset
                    .and_then(|off| self.cfg.poked_by_word_offset.get(&off))
                    .or_else(|| {
                        self.cfg
                            .poked_by_site
                            .get(&(bundle.bundle_index, unit.unit_slot, name.to_string()))
                    });

                if let Some(spec) = poked_spec {
                    let pid = if let Some(&existing) = self.poked_cache.get(&spec.name) {
                        existing
                    } else {
                        let id = PokedId(self.poked_imms.len() as u32);
                        self.poked_imms.push(PokedDecl {
                            id,
                            name: spec.name.clone(),
                            width: spec.width,
                            default: spec.width.truncate(DspWord::from_raw(*raw)),
                            stock_word_offset: *word_offset,
                        });
                        self.poked_cache.insert(spec.name.clone(), id);
                        id
                    };
                    Ok(Operand::Poked(pid))
                } else {
                    Ok(Operand::Imm(eff_width.truncate(DspWord::from_raw(*raw)), eff_width))
                }
            }
            _ => Err(LiftError::BadOperandKind {
                bundle: bundle.bundle_index,
                slot: unit.unit_slot,
                mnemonic: unit.mnemonic.clone(),
                field: name.into(),
                expected: "Reg or Imm",
            }),
        }
    }

    fn negate_operand(&mut self, blk: usize, op: Operand) -> Operand {
        match op {
            Operand::Val(v) => Operand::NegVal(v),
            Operand::NegVal(v) => Operand::Val(v),
            Operand::Imm(w, width) => Operand::Imm(w.negate(), width),
            Operand::Poked(p) => Operand::NegVal(self.emit(blk, None, Op::Mov(Operand::Poked(p)), None)[0]),
        }
    }

    fn expect_val(&mut self, blk: usize, op: Operand) -> ValueId {
        match op {
            Operand::Val(v) => v,
            other => self.emit(blk, None, Op::Mov(other), None)[0],
        }
    }

    fn build_ir_op(
        &mut self,
        blk: usize,
        bundle: &DecodedBundle,
        unit: &DecodedUnit,
        mapping: &OpMapping,
        snap_regs: &[ValueId; 8],
    ) -> Result<Op, LiftError> {
        let mut ops = Vec::with_capacity(mapping.inputs.len());
        let mut ref_addr: Option<MemAddr> = None;

        for bind in &mapping.inputs {
            if matches!(bind, InputBind::RefSlot) {
                ref_addr = Some(field_ref(bundle, unit)?);
            } else {
                ops.push(self.resolve_operand(blk, bundle, unit, bind, snap_regs, mapping)?);
            }
        }

        let a: &OpAttrs = &mapping.attrs;
        let op = match mapping.op {
            OpKind::Mov => Op::Mov(ops[0]),
            OpKind::Add => Op::Add(ops[0], ops[1]),
            OpKind::Sub => Op::Sub(ops[0], ops[1]),
            OpKind::Add3 => Op::Add3(ops[0], ops[1], ops[2]),
            OpKind::AddH => Op::AddH { a: ops[0], b: ops[1], hreg: req_hreg(bundle, unit, a.hreg)? },
            OpKind::Mul => Op::Mul(ops[0], ops[1]),
            OpKind::Mad => Op::Mad { mul_a: ops[0], mul_b: ops[1], addend: ops[2], sub_prod: a.sub_prod },
            OpKind::Newton => Op::Newton {
                d: self.expect_val(blk, ops[0]),
                d1: self.expect_val(blk, ops[1]),
                y: self.expect_val(blk, ops[2]),
            },
            OpKind::Newton1 => Op::Newton1 {
                d: self.expect_val(blk, ops[0]),
                d1: self.expect_val(blk, ops[1]),
                y: self.expect_val(blk, ops[2]),
            },
            OpKind::Mac => {
                fn take_term(ops: &[Operand], i: &mut usize, shape: Option<TermShape>) -> Option<MacTerm> {
                    match shape {
                        Some(TermShape::Single) => { let t = MacTerm::Single(ops[*i]); *i += 1; Some(t) }
                        Some(TermShape::Product) => { let t = MacTerm::Product(ops[*i], ops[*i + 1]); *i += 2; Some(t) }
                        Some(TermShape::None) | None => None,
                    }
                }
                let mut i = 0;
                let p1 = take_term(&ops, &mut i, a.p1_shape);
                let w = if a.has_w { let v = ops[i]; i += 1; Some(v) } else { None };
                let p2 = take_term(&ops, &mut i, a.p2_shape);
                Op::Mac { p1, neg_p1: a.neg_p1, w, p2, half: a.half }
            }
            OpKind::Min => Op::Min(ops[0], ops[1]),
            OpKind::Max => Op::Max(ops[0], ops[1]),
            OpKind::Abs => Op::Abs(ops[0]),
            OpKind::MaxAbs => Op::MaxAbs(self.expect_val(blk, ops[0]), ops[1]),
            OpKind::AbsAdd => Op::AbsAdd(self.expect_val(blk, ops[0]), ops[1]),
            OpKind::SubAbs => Op::SubAbs { x: self.expect_val(blk, ops[0]), y: ops[1] },
            OpKind::ScalePow2 => {
                let y = field_number(bundle, unit, "Y")? as i8;
                let shift = a.shift_sign.unwrap_or(1) * y + a.shift_bias.unwrap_or(0);
                Op::ScalePow2 { x: self.expect_val(blk, ops[0]), shift }
            }
            OpKind::Frexp => Op::Frexp(self.expect_val(blk, ops[0])),
            OpKind::Ldexp => Op::Ldexp { x: self.expect_val(blk, ops[0]), exp: self.expect_val(blk, ops[1]) },
            OpKind::Bitwise => Op::Bitwise {
                op: a.bit_op.ok_or_else(|| LiftError::InvalidAttr {
                    bundle: bundle.bundle_index, slot: unit.unit_slot, detail: "missing bit_op".into(),
                })?.into(),
                x: self.expect_val(blk, ops[0]),
                y: ops[1],
            },
            OpKind::Bic => Op::Bic { x: self.expect_val(blk, ops[0]), y: ops[1] },
            OpKind::PhAdd => Op::PhAdd(self.expect_val(blk, ops[0]), self.expect_val(blk, ops[1])),
            OpKind::PhSub => Op::PhSub(self.expect_val(blk, ops[0]), self.expect_val(blk, ops[1])),
            OpKind::PhAbs => Op::PhAbs(self.expect_val(blk, ops[0])),
            OpKind::PhClamp => Op::PhClamp(self.expect_val(blk, ops[0])),
            OpKind::PhWrap => Op::PhWrap(self.expect_val(blk, ops[0])),
            OpKind::PhTri => Op::PhTri(self.expect_val(blk, ops[0])),
            OpKind::PhMod2 => Op::PhMod2(self.expect_val(blk, ops[0])),
            OpKind::PhNeg => Op::PhNeg(self.expect_val(blk, ops[0])),
            OpKind::DivSeed => Op::DivSeed {
                num: self.expect_val(blk, ops[0]),
                den: self.expect_val(blk, ops[1]),
            },
            OpKind::RecipSeed => Op::RecipSeed(self.expect_val(blk, ops[0])),
            OpKind::SqrtSplit => Op::SqrtSplit(self.expect_val(blk, ops[0])),
            OpKind::ExpSplit => Op::ExpSplit(self.expect_val(blk, ops[0])),
            OpKind::Log2Split => Op::Log2Split(self.expect_val(blk, ops[0])),
            OpKind::AtanhSplit => Op::AtanhSplit(self.expect_val(blk, ops[0])),
            OpKind::Sign => Op::Sign(self.expect_val(blk, ops[0])),
            OpKind::Floor => Op::Floor(self.expect_val(blk, ops[0])),
            OpKind::Ceil => Op::Ceil(self.expect_val(blk, ops[0])),
            OpKind::ReadF5 => Op::ReadF5 { y: field_number(bundle, unit, "Y")? as u8 },
            OpKind::AddHMod512 => {
                // `f6`: Y encodes h(Y - 8) (12..15 -> h4..h7) or directly HReg.
                let hreg = match unit.fields.get("Y") {
                    Some(DecodedOperand::HReg { reg }) => req_hreg(bundle, unit, Some(*reg))?,
                    Some(DecodedOperand::Number { value }) => {
                        let h = if *value >= 8 { (*value - 8) as u8 } else { *value as u8 };
                        req_hreg(bundle, unit, Some(h))?
                    }
                    _ => {
                        return Err(LiftError::BadOperandKind {
                            bundle: bundle.bundle_index,
                            slot: unit.unit_slot,
                            mnemonic: unit.mnemonic.clone(),
                            field: "Y".into(),
                            expected: "HReg or Number",
                        });
                    }
                };
                Op::AddHMod512 { d: self.expect_val(blk, ops[0]), hreg }
            }
            OpKind::LoadDirect => {
                let addr = match ref_addr {
                    Some(addr) => addr,
                    None => direct_addr_from_attrs(bundle, unit, a)?,
                };
                Op::LoadDirect(MemRef::Fixed(addr))
            }
            OpKind::StoreDirect => {
                let addr = match ref_addr {
                    Some(addr) => addr,
                    None => direct_addr_from_attrs(bundle, unit, a)?,
                };
                Op::StoreDirect { addr: MemRef::Fixed(addr), val: ops[0] }
            }
            OpKind::LoadIndexed => Op::LoadIndexed {
                bank: req_bank(bundle, unit, a.bank)?,
                hreg: req_hreg(bundle, unit, a.hreg)?,
                offset: field_number(bundle, unit, "Y")? as u8,
            },
            OpKind::StoreIndexed => Op::StoreIndexed {
                bank: req_bank(bundle, unit, a.bank)?,
                hreg: req_hreg(bundle, unit, a.hreg)?,
                offset: field_number(bundle, unit, "Y")? as u8,
                val: ops[0],
            },
            OpKind::LoadRegIndirect => Op::LoadRegIndirect {
                bank: req_bank(bundle, unit, a.bank)?,
                addr: self.expect_val(blk, ops[0]),
            },
            OpKind::StoreRegIndirect => Op::StoreRegIndirect {
                bank: req_bank(bundle, unit, a.bank)?,
                addr: self.expect_val(blk, ops[0]),
                val: ops[1],
            },
            OpKind::SetHReg => Op::SetHReg {
                hreg: req_hreg(bundle, unit, a.hreg)?,
                val: ops[0],
            },
            OpKind::TapRequest => Op::TapRequest {
                addr: self.expect_val(blk, ops[0]),
                dest_hreg: req_hreg(bundle, unit, a.hreg)?,
                width: a.tap_width.unwrap_or(crate::bridge::TapWidthDef::ThreeWord).into(),
                aux: field_number(bundle, unit, "Y").unwrap_or(0) as u8,
            },
            OpKind::Dsp6EnvWrite => {
                let y = field_number(bundle, unit, "Y")? as u8;
                Op::Dsp6EnvWrite { channel: y / 4, reg: y % 4, val: ops[0] }
            }
            OpKind::Cmp => Op::Cmp(self.expect_val(blk, ops[0]), ops[1]),
            OpKind::SetFlags => unreachable!("handled in Pass B"),
        };
        Ok(op)
    }
}

// =============================================================================
// 5. Condition Guards, Field Helpers, and Dead Block-Param Pruning
// =============================================================================

fn collect_cond_guards(bundle: &DecodedBundle) -> (BTreeMap<u8, Vec<CondPred>>, BTreeSet<u8>) {
    let mut guards: BTreeMap<u8, Vec<CondPred>> = BTreeMap::new();
    let mut never_exec: BTreeSet<u8> = BTreeSet::new();

    for unit in &bundle.units {
        let Some(c) = &unit.cond else { continue };
        let cc = CondCode(c.cc);
        for &slot in &c.skip_on_true {
            if c.skip_on_false.contains(&slot) {
                never_exec.insert(slot);
            } else {
                // Skipped when cond is true -> executes when cond is false.
                guards.entry(slot).or_default().push(CondPred { cc, negate: !c.negate });
            }
        }
        for &slot in &c.skip_on_false {
            if !c.skip_on_true.contains(&slot) {
                // Skipped when cond is false -> executes when cond is true.
                guards.entry(slot).or_default().push(CondPred { cc, negate: c.negate });
            }
        }
    }
    (guards, never_exec)
}

fn single_guard_or_err(
    guards: &[CondPred],
    bundle_index: u32,
    unit: &DecodedUnit,
) -> Result<Option<CondPred>, LiftError> {
    match guards {
        [] => Ok(None),
        [g] => Ok(Some(*g)),
        _ => Err(LiftError::MultiGuardEffect {
            bundle: bundle_index,
            slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(),
        }),
    }
}

fn resolve_output_reg(bundle: &DecodedBundle, unit: &DecodedUnit, bind: &OutputBind) -> Result<u8, LiftError> {
    match bind {
        OutputBind::Field { name } | OutputBind::OperandWrite { name } => field_reg(bundle, unit, name),
        OutputBind::FieldOffset { name, offset } => Ok((field_reg(bundle, unit, name)? + offset) & 7),
    }
}

fn field_reg(bundle: &DecodedBundle, unit: &DecodedUnit, name: &str) -> Result<u8, LiftError> {
    match unit.fields.get(name) {
        Some(DecodedOperand::Reg { reg, .. }) => Ok(*reg & 7),
        Some(DecodedOperand::Number { value }) => Ok((*value as u8) & 7),
        Some(_) => Err(LiftError::BadOperandKind {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: name.into(), expected: "Reg",
        }),
        None => Err(LiftError::MissingField {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: name.into(),
        }),
    }
}

fn field_number(bundle: &DecodedBundle, unit: &DecodedUnit, name: &str) -> Result<i32, LiftError> {
    match unit.fields.get(name) {
        Some(DecodedOperand::Number { value }) => Ok(*value),
        Some(DecodedOperand::Reg { reg, .. }) => Ok(*reg as i32),
        Some(_) => Err(LiftError::BadOperandKind {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: name.into(), expected: "Number",
        }),
        None => Err(LiftError::MissingField {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: name.into(),
        }),
    }
}

fn field_ref(bundle: &DecodedBundle, unit: &DecodedUnit) -> Result<MemAddr, LiftError> {
    match unit.fields.get("ref") {
        Some(DecodedOperand::Ref { flat_addr }) => Ok(MemAddr::from_flat(*flat_addr)),
        Some(_) => Err(LiftError::BadOperandKind {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: "ref".into(), expected: "Ref",
        }),
        None => Err(LiftError::MissingField {
            bundle: bundle.bundle_index, slot: unit.unit_slot,
            mnemonic: unit.mnemonic.clone(), field: "ref".into(),
        }),
    }
}

fn direct_addr_from_attrs(bundle: &DecodedBundle, unit: &DecodedUnit, a: &OpAttrs) -> Result<MemAddr, LiftError> {
    let bank = req_bank(bundle, unit, a.bank)?;
    let y = field_number(bundle, unit, "Y")? as u16;
    let offset = if let Some(stride) = a.table_stride {
        let n = field_number(bundle, unit, "N")? as u16;
        n * (stride as u16) + y
    } else {
        a.bank_base.unwrap_or(0) + y
    };
    Ok(MemAddr { bank, offset })
}

fn req_bank(bundle: &DecodedBundle, unit: &DecodedUnit, b: Option<u8>) -> Result<MemBank, LiftError> {
    b.and_then(parse_bank).ok_or_else(|| LiftError::InvalidAttr {
        bundle: bundle.bundle_index, slot: unit.unit_slot, detail: format!("invalid bank {:?}", b),
    })
}

fn req_hreg(bundle: &DecodedBundle, unit: &DecodedUnit, h: Option<u8>) -> Result<HReg, LiftError> {
    h.and_then(parse_hreg).ok_or_else(|| LiftError::InvalidAttr {
        bundle: bundle.bundle_index, slot: unit.unit_slot, detail: format!("invalid hreg {:?}", h),
    })
}

/// Remove unused `r0..r7` block parameters via backward liveness fixpoint.
fn prune_dead_block_params(blocks: &mut [Block]) {
    let mut param_owner: BTreeMap<ValueId, (usize, usize)> = BTreeMap::new();
    let mut live: Vec<Vec<bool>> = Vec::with_capacity(blocks.len());
    for (bi, blk) in blocks.iter().enumerate() {
        for (pi, &vid) in blk.params.iter().enumerate() {
            param_owner.insert(vid, (bi, pi));
        }
        live.push(vec![false; blk.params.len()]);
    }

    // Seed from direct instruction uses across all blocks.
    for blk in blocks.iter() {
        for inst in &blk.insts {
            inst.op.visit_inputs(|op| {
                if let Some(v) = op.value_id() {
                    if let Some(&(owner_b, owner_p)) = param_owner.get(&v) {
                        live[owner_b][owner_p] = true;
                    }
                }
            });
        }
    }

    // Collect `(arg_val, dst_block, dst_param_idx)` edges across all terminators.
    let mut edges: Vec<(ValueId, usize, usize)> = Vec::new();
    let mut push_target = |t: &JumpTarget| {
        let dst = t.block.0 as usize;
        for (pi, &arg) in t.args.iter().enumerate() {
            edges.push((arg, dst, pi));
        }
    };
    for blk in blocks.iter() {
        match &blk.term {
            Terminator::Jump(t) => push_target(t),
            Terminator::Branch { if_true, if_false, .. } => {
                push_target(if_true);
                push_target(if_false);
            }
            Terminator::Return => {}
        }
    }

    // Propagate liveness backward until convergence.
    let mut changed = true;
    while changed {
        changed = false;
        for &(arg, dst_b, dst_p) in &edges {
            if live[dst_b][dst_p] {
                if let Some(&(src_b, src_p)) = param_owner.get(&arg) {
                    if !live[src_b][src_p] {
                        live[src_b][src_p] = true;
                        changed = true;
                    }
                }
            }
        }
    }

    // Rewrite block parameter lists and jump argument lists.
    for (bi, blk) in blocks.iter_mut().enumerate() {
        let keep = &live[bi];
        blk.params = blk.params.iter().enumerate().filter(|(i, _)| keep[*i]).map(|(_, &v)| v).collect();
        let filter_target = |t: &mut JumpTarget| {
            let dst_keep = &live[t.block.0 as usize];
            t.args = t.args.iter().enumerate().filter(|(i, _)| dst_keep[*i]).map(|(_, &v)| v).collect();
        };
        match &mut blk.term {
            Terminator::Jump(t) => filter_target(t),
            Terminator::Branch { if_true, if_false, .. } => {
                filter_target(if_true);
                filter_target(if_false);
            }
            Terminator::Return => {}
        }
    }
}