use std::collections::{BTreeMap, BTreeSet};
use serde::Serialize;

use crate::bridge::{
    BridgeAction, BridgeSpec, InputBind, LoweringPolicy, OpAttrs, OpKind, OpMapping, OutputBind,
    TermShape, VariantRule,
};
use crate::bridge_validate::{IsaDoc, IsaFamily, IsaVariant, ValidatedIsa};
use crate::ir::{
    Block, BlockId, CondCode, CondPred, FlagGroup, Inst, InstId, JumpTarget, Kernel,
    MacTerm, MemAddr, MemBank, MemRef, Op, Operand, PokedDecl, Terminator, ValueId,
};
use crate::numfmt::{DspWord, ImmWidth};

// =============================================================================
// 1. JSON Schema Matching `sched/cpsat_sched.py`
// =============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct BlockProblemJson {
    pub name: String,
    pub num_values: u32,
    pub insts: Vec<InstNodeJson>,
    pub deps: Vec<DepEdgeJson>,
    pub live_in: Vec<u32>,
    pub live_out: Vec<u32>,
    pub pinned_regs: BTreeMap<u32, u8>,
    pub stock_cycles: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstNodeJson {
    pub inst_id: u32,
    pub inputs: Vec<u32>,
    pub outputs: Vec<u32>,
    pub candidates: Vec<CandidateJson>,
    pub cond_cc: Option<u8>,
    pub cond_negate: bool,
    pub mem_bank: Option<u8>,
    pub mem_is_write: bool,
    pub mul_units: u8,
    pub origin_bundle: Option<u32>,
    pub origin_regs: BTreeMap<u32, u8>,
}

/// Per-instruction operand payload consumed by `sched/emit_asm.py`.
#[derive(Clone, Debug, Serialize)]
pub struct InstMetaJson {
    pub family: String,
    pub in_neg: Vec<bool>,
    pub ref_addr: Option<u16>,
    pub imms: Vec<ImmMetaJson>,
    pub numbers: BTreeMap<String, i32>,
    pub hreg: Option<u8>,
    pub cond_negate: bool,
    pub jump_target_block: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImmMetaJson {
    pub field: String,
    pub raw: u32,
    pub bits: u8,
    pub poked_id: Option<u32>,
    pub poked_name: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub enum SpillKind {
    Rematerialized,
    Spilled { scratch_flat_addr: u16 },
}

#[derive(Clone, Debug, Serialize)]
pub struct SpillEvent {
    pub value_id: u32,
    pub at_inst_id: u32,
    pub peak_live_before: usize,
    pub live_set: Vec<u32>,
    pub kind: SpillKind,
}

#[derive(Clone, Debug, Serialize)]
pub struct SpillReport {
    pub block: u32,
    pub initial_peak_live: usize,
    pub final_peak_live: usize,
    pub events: Vec<SpillEvent>,
}

/// Complete scheduler + emitter bundle produced for one linked `ir::Kernel`.
#[derive(Clone, Debug, Serialize)]
pub struct ExportedKernel {
    pub name: String,
    pub blocks: Vec<BlockProblemJson>,
    pub inst_meta: BTreeMap<u32, InstMetaJson>,
    pub spill_reports: Vec<SpillReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CandidateJson {
    pub mnemonic: String,
    pub unit: String,
    pub uses_ref: bool,
    pub imm_byte_sizes: Vec<u8>,
    pub latency: u8,
    pub rmw_pairs: Vec<(u32, u32)>,
    pub fixed_regs: Vec<(u32, Vec<u8>)>,
    pub adj_regs: Vec<(u32, u32, u8)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DepEdgeJson {
    pub src_inst: u32,
    pub dst_inst: u32,
    pub min_delta: u32,
    pub exact_delta: Option<i32>,
}

// =============================================================================
// 2. Configuration & Errors
// =============================================================================

#[derive(Clone, Debug)]
pub struct ExportConfig {
    /// Optional mapping from 5-bit `CondCode` to its hardware `FlagGroup`.
    /// When `None`, predicated ops conservatively depend on all 5 flag groups.
    pub cc_to_group: Option<fn(CondCode) -> FlagGroup>,
    /// Minimum cycles between `TapRequest` and a subsequent Bank-2 load.
    pub tap_latency: u32,
    /// Allow `Op::Mad` (`c ± a*b`) to also emit non-RMW `mac_p1`/`mac_p1w2` candidates.
    pub allow_mad_on_mac: bool,
    /// Keep explicit `Operand::Imm` widths instead of narrowing lossless literals.
    pub preserve_imm_widths: bool,
    /// Enable pre-scheduling register-pressure reduction (Stage A remat + Stage B spill).
    /// Set `false` for `--no-spill` strict mode.
    pub allow_spill: bool,
    /// Physical register budget (default 8 for `r0..r7`).
    pub max_live_regs: usize,
    /// Optional pre-allocated free scratch addresses (Bank 1 or non-ring Bank 0).
    /// When empty, unused Bank 1 offsets starting at `0x0100` are allocated automatically.
    pub scratch_pool: Vec<MemAddr>,
}

impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            cc_to_group: None,
            tap_latency: 1,
            allow_mad_on_mac: true,
            preserve_imm_widths: false,
            allow_spill: true,
            max_live_regs: 8,
            scratch_pool: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum ExportError {
    UnresolvedSymSlot { block: BlockId, inst: InstId },
    NoLegalCandidates { block: BlockId, inst: InstId, op_debug: String },
    MissingSetFlagsProducer { block: BlockId, inst: InstId },
    RegisterPressureExceeded { block: BlockId, peak_live: usize, live_set: Vec<u32> },
    OutOfScratchSlots { block: BlockId, value_id: u32 },
}

// =============================================================================
// 3. Public Entry Points
// =============================================================================

/// Export every basic block of a linked `ir::Kernel` into `BlockProblemJson`
/// payloads consumable directly by `sched/cpsat_sched.py`.
pub fn export_kernel_blocks(
    kernel: &Kernel,
    isa: &IsaDoc,
    bridge: &BridgeSpec,
    validated: &ValidatedIsa,
    cfg: &ExportConfig,
    pinned_by_block: &BTreeMap<BlockId, BTreeMap<u32, u8>>,
) -> Result<Vec<BlockProblemJson>, ExportError> {
    Ok(export_kernel_bundle(kernel, isa, bridge, validated, cfg, pinned_by_block)?.blocks)
}

/// Export `BlockProblemJson`s, `inst_meta` sidecars (for `emit_asm.py`), and
/// register-pressure / spill diagnostics for a linked `ir::Kernel`.
pub fn export_kernel_bundle(
    kernel: &Kernel,
    isa: &IsaDoc,
    bridge: &BridgeSpec,
    validated: &ValidatedIsa,
    cfg: &ExportConfig,
    pinned_by_block: &BTreeMap<BlockId, BTreeMap<u32, u8>>,
) -> Result<ExportedKernel, ExportError> {
    let mut work = kernel.clone();
    let (live_in_map, live_out_map) = compute_block_liveness(&work);
    let reserved_addrs = collect_fixed_addrs(&work);

    let rules = EmittableRules::build(isa, bridge, validated);
    let mut blocks = Vec::with_capacity(work.blocks.len());
    let mut inst_meta: BTreeMap<u32, InstMetaJson> = BTreeMap::new();
    let mut spill_reports = Vec::with_capacity(work.blocks.len());

    let mut next_val = work.num_values;
    let mut next_inst = max_inst_id(&work) + 1;
    let mut scratch_alloc = ScratchAllocator::new(&cfg.scratch_pool, &reserved_addrs);

    for bi in 0..work.blocks.len() {
        let bid = work.blocks[bi].id;
        let live_in = live_in_map.get(&bid).cloned().unwrap_or_default();
        let live_out = live_out_map.get(&bid).cloned().unwrap_or_default();

        // 1. Legalize mandatory-RMW / Select live-input collisions.
        legalize_block(
            &mut work.blocks[bi],
            &live_out,
            cfg.allow_mad_on_mac,
            &mut next_val,
            &mut next_inst,
        );

        // 1b. Sink unmodified LoadDirects right before their first consumer to cut register pressure.
        sink_readonly_loads(&mut work.blocks[bi], &live_out);

        // 2. Pre-scheduling register-pressure pass (Stage A remat + Stage B Belady spill).
        let report = reduce_register_pressure(
            &mut work.blocks[bi],
            &live_in,
            &live_out,
            cfg,
            &mut scratch_alloc,
            &mut next_val,
            &mut next_inst,
        )?;
        prune_dead_pure_insts(&mut work.blocks[bi], &live_out);
        spill_reports.push(report);

        let pinned = pinned_by_block.get(&bid).cloned().unwrap_or_default();
        let prob = export_single_block(
            &work.name,
            &work.blocks[bi],
            &work.poked_imms,
            next_val,
            &live_in,
            &live_out,
            &pinned,
            &rules,
            cfg,
            &mut next_inst,
            &mut inst_meta,
        )?;
        blocks.push(prob);
    }

    Ok(ExportedKernel {
        name: work.name,
        blocks,
        inst_meta,
        spill_reports,
    })
}

// =============================================================================
// 4. Pre-Export Legalization (RMW & `Op::Select` Copy Insertion)
// =============================================================================

fn max_inst_id(kernel: &Kernel) -> u32 {
    kernel
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .map(|i| i.id.0)
        .max()
        .unwrap_or(0)
}

fn legalize_block(
    blk: &mut Block,
    live_out: &BTreeSet<u32>,
    allow_mad_on_mac: bool,
    next_val: &mut u32,
    next_inst: &mut u32,
) {
    let mut uses: BTreeMap<u32, usize> = BTreeMap::new();
    for &v in live_out {
        *uses.entry(v).or_insert(0) += 1;
    }
    for inst in &blk.insts {
        // `SetFlags.src` is a same-cycle unit-flag tap, not a register read.
        if matches!(inst.op, Op::SetFlags { .. }) {
            continue;
        }
        inst.op.visit_inputs(|op| {
            if let Some(v) = op.value_id() {
                *uses.entry(v.0).or_insert(0) += 1;
            }
        });
    }

    let mut fresh_val = || {
        let v = ValueId(*next_val);
        *next_val += 1;
        v
    };
    let mut fresh_inst = || {
        let id = InstId(*next_inst);
        *next_inst += 1;
        id
    };

    let mut new_insts = Vec::with_capacity(blk.insts.len());

    for mut inst in blk.insts.drain(..) {
        // 1. Legalize `Op::Select` so `on_false` is always a single-use `Operand::Val`.
        if let Op::Select { cond, on_true, on_false } = inst.op {
            let false_dead = matches!(on_false, Operand::Val(v) if uses.get(&v.0).copied().unwrap_or(0) <= 1);
            let true_dead = matches!(on_true, Operand::Val(v) if uses.get(&v.0).copied().unwrap_or(0) <= 1);

            if !false_dead && true_dead {
                // Flip polarity so the dead `on_true` becomes the RMW base register.
                inst.op = Op::Select {
                    cond: CondPred { cc: cond.cc, negate: !cond.negate },
                    on_true: on_false,
                    on_false: on_true,
                };
            } else if !false_dead {
                // Copy `on_false` into a fresh single-use value so predicated `mov` won't clobber live state.
                let tmp = fresh_val();
                new_insts.push(Inst {
                    id: fresh_inst(),
                    results: vec![tmp],
                    pred: None,
                    op: Op::Mov(on_false),
                    origin: inst.origin,
                });
                if let Some(old_v) = on_false.value_id() {
                    if let Some(c) = uses.get_mut(&old_v.0) {
                        *c = c.saturating_sub(1);
                    }
                }
                uses.insert(tmp.0, 1);
                inst.op = Op::Select { cond, on_true, on_false: Operand::Val(tmp) };
            }
            new_insts.push(inst);
            continue;
        }

        // 2. Copy any clobbered input on mandatory-RMW ops if it has other uses.
        let mut copy_if_shared = |val: &mut ValueId, out_list: &mut Vec<Inst>| {
            if uses.get(&val.0).copied().unwrap_or(0) > 1 {
                let old = *val;
                let tmp = fresh_val();
                out_list.push(Inst {
                    id: fresh_inst(),
                    results: vec![tmp],
                    pred: None,
                    op: Op::Mov(Operand::Val(old)),
                    origin: inst.origin,
                });
                *uses.get_mut(&old.0).unwrap() -= 1;
                uses.insert(tmp.0, 1);
                *val = tmp;
            }
        };

        match &mut inst.op {
            Op::AddH { a: Operand::Val(v), .. } => copy_if_shared(v, &mut new_insts),
            Op::AddHMod512 { d, .. } => copy_if_shared(d, &mut new_insts),
            Op::PhAdd(d, _) | Op::PhSub(d, _) => copy_if_shared(d, &mut new_insts),
            Op::Frexp(x) => {
                // `frexp` writes rD <- mant, rY <- exp (Y is clobbered, not X; X is safe).
                let _ = x;
            }
            Op::Newton { d, d1, y } | Op::Newton1 { d, d1, y } => {
                copy_if_shared(d, &mut new_insts);
                copy_if_shared(d1, &mut new_insts);
                copy_if_shared(y, &mut new_insts);
            }
            Op::DivSeed { den, .. } => copy_if_shared(den, &mut new_insts),
            Op::RecipSeed(y)
            | Op::SqrtSplit(y)
            | Op::ExpSplit(y)
            | Op::Log2Split(y)
            | Op::AtanhSplit(y) => copy_if_shared(y, &mut new_insts),
            Op::Mad { mul_b: Operand::Val(v), .. } if !allow_mad_on_mac => {
                copy_if_shared(v, &mut new_insts);
            }
            _ => {}
        }

        new_insts.push(inst);
    }

    blk.insts = new_insts;
}

// =============================================================================
// 5. Certified Emittable Rule Index
// =============================================================================

#[allow(dead_code)]
struct EmittableRule<'a> {
    fam: &'a IsaFamily,
    var: &'a IsaVariant,
    rule: &'a VariantRule,
    mapping: &'a OpMapping,
    unit: &'static str,
}

struct EmittableRules<'a> {
    by_op: BTreeMap<OpKind, Vec<EmittableRule<'a>>>,
}

impl<'a> EmittableRules<'a> {
    fn build(isa: &'a IsaDoc, bridge: &'a BridgeSpec, validated: &'a ValidatedIsa) -> Self {
        let mut by_op: BTreeMap<OpKind, Vec<EmittableRule<'a>>> = BTreeMap::new();
        for (&(f_idx, v_idx), &r_idx) in &validated.variant_to_rule {
            let rule = &bridge.rules[r_idx];
            if rule.policy != LoweringPolicy::Both {
                continue;
            }
            let BridgeAction::Map(ref mapping) = rule.action else { continue };
            let fam = &isa.instructions[f_idx];
            let var = &fam.variants[v_idx];
            let unit = family_unit(&fam.name);
            by_op.entry(mapping.op).or_default().push(EmittableRule {
                fam,
                var,
                rule,
                mapping,
                unit,
            });
        }
        Self { by_op }
    }
}

fn family_unit(family: &str) -> &'static str {
    match family {
        "alu_a" => "A",
        "alu_b" | "sfu" | "f_words" => "B",
        "mac" => "M",
        "transfer" => "T",
        "cond" | "hreg" | "jmp" => "C",
        _ => "NONE",
    }
}

// =============================================================================
// 6. Single-Block Export: Candidates + `DepEdge` Construction
// =============================================================================

#[allow(clippy::too_many_arguments)]
fn export_single_block(
    kernel_name: &str,
    blk: &Block,
    poked_imms: &[PokedDecl],
    num_values: u32,
    live_in: &BTreeSet<u32>,
    live_out: &BTreeSet<u32>,
    pinned_regs: &BTreeMap<u32, u8>,
    rules: &EmittableRules<'_>,
    cfg: &ExportConfig,
    next_inst: &mut u32,
    inst_meta: &mut BTreeMap<u32, InstMetaJson>,
) -> Result<BlockProblemJson, ExportError> {
    // Rebase stock `origin_bundle` to 0-based within this block for CP-SAT hints.
    let min_origin = blk
        .insts
        .iter()
        .filter_map(|i| i.origin.map(|o| o.bundle_index))
        .min();
    let max_origin = blk
        .insts
        .iter()
        .filter_map(|i| i.origin.map(|o| o.bundle_index))
        .max();
    let stock_cycles = match (min_origin, max_origin) {
        (Some(lo), Some(hi)) => Some(hi - lo + 1),
        _ => None,
    };

    let mut inst_nodes = Vec::with_capacity(blk.insts.len() + 1);
    let mut def_inst_of_val: BTreeMap<u32, u32> = BTreeMap::new();
    let mut last_cmp_inst: Option<u32> = None;

    for inst in &blk.insts {
        for &r in &inst.results {
            def_inst_of_val.insert(r.0, inst.id.0);
        }
        if matches!(inst.op, Op::Cmp(..)) {
            last_cmp_inst = Some(inst.id.0);
        }

        let candidates = enumerate_candidates(blk.id, inst, poked_imms, rules, cfg)?;
        if candidates.is_empty() {
            return Err(ExportError::NoLegalCandidates {
                block: blk.id,
                inst: inst.id,
                op_debug: format!("{:?}", inst.op),
            });
        }

        // Collect positional register inputs (preserving duplicates like `x * x` so
        // `emit_asm.py`'s `in_regs` cursor matches operand arity; excluding `SetFlags.src`).
        let mut inputs = Vec::new();
        let mut in_neg = Vec::new();
        if !matches!(inst.op, Op::SetFlags { .. }) {
            inst.op.visit_inputs(|op| match op {
                Operand::Val(v) => {
                    inputs.push(v.0);
                    in_neg.push(false);
                }
                Operand::NegVal(v) => {
                    inputs.push(v.0);
                    in_neg.push(true);
                }
                Operand::Imm(..) | Operand::Poked(..) => {}
            });
        }
        let outputs: Vec<u32> = inst.results.iter().map(|v| v.0).collect();

        let (cond_cc, cond_negate) = match (&inst.op, inst.pred) {
            (Op::Select { cond, .. }, _) => (Some(cond.cc.0), cond.negate),
            (_, Some(p)) => (Some(p.cc.0), p.negate),
            _ => (None, false),
        };

        let origin_bundle = match (inst.origin, min_origin) {
            (Some(o), Some(lo)) => Some(o.bundle_index - lo),
            _ => None,
        };

        let meta = build_inst_meta(inst, &candidates, poked_imms, in_neg, cond_negate, cfg);
        let (mem_bank, mem_is_write) = match &inst.op {
            Op::LoadDirect { .. } | Op::LoadIndexed { .. } => {
                (meta.ref_addr.map(|a| (a >> 13) as u8), false)
            }
            Op::StoreDirect { .. } | Op::StoreIndexed { .. } => {
                (meta.ref_addr.map(|a| (a >> 13) as u8), true)
            }
            _ => (None, false),
        };
        let mul_units = match &inst.op {
            Op::Mac { p1, p2, .. } => (p1.is_some() as u8) + (p2.is_some() as u8),
            Op::Mul(..) | Op::Mad { .. } => 1,
            Op::Newton { .. } | Op::Newton1 { .. } => 2,
            _ => 0,
        };
        inst_meta.insert(inst.id.0, meta);

        inst_nodes.push(InstNodeJson {
            inst_id: inst.id.0,
            inputs,
            outputs,
            candidates,
            cond_cc,
            cond_negate,
            mem_bank,
            mem_is_write,
            mul_units,
            origin_bundle,
            origin_regs: BTreeMap::new(),
        });
    }

    // Build all non-SSA ordering dependencies.
    let mut deps = build_dep_edges(blk, &def_inst_of_val, cfg)?;

    // Emit a synthetic `jmp` node for non-return terminators (co-issuable on final cycle).
    let term_info = match &blk.term {
        Terminator::Return => None,
        Terminator::Jump(t) => Some((None, t.block.0)),
        Terminator::Branch { cond, if_true, .. } => Some((Some(*cond), if_true.block.0)),
    };
    if let Some((maybe_cond, target_blk)) = term_info {
        let jmp_id = *next_inst;
        *next_inst += 1;
        inst_meta.insert(
            jmp_id,
            InstMetaJson {
                family: "jmp".into(),
                in_neg: Vec::new(),
                ref_addr: None,
                imms: Vec::new(),
                numbers: BTreeMap::new(),
                hreg: None,
                cond_negate: maybe_cond.map(|c| c.negate).unwrap_or(false),
                jump_target_block: Some(target_blk),
            },
        );
        inst_nodes.push(InstNodeJson {
            inst_id: jmp_id,
            inputs: Vec::new(),
            outputs: Vec::new(),
            candidates: vec![CandidateJson {
                mnemonic: "jmp".into(),
                unit: "C".into(),
                uses_ref: false,
                imm_byte_sizes: vec![2], // signed 16-bit word offset in slot array
                latency: 0,
                rmw_pairs: Vec::new(),
                fixed_regs: Vec::new(),
                adj_regs: Vec::new(),
            }],
            cond_cc: maybe_cond.map(|c| c.cc.0),
            cond_negate: maybe_cond.map(|c| c.negate).unwrap_or(false),
            mem_bank: None,
            mem_is_write: false,
            mul_units: 0,
            origin_bundle: stock_cycles.map(|c| c.saturating_sub(1)),
            origin_regs: BTreeMap::new(),
        });

        // `jmp` executes no earlier than any instruction in the block (and >= +2 after SetFlags).
        for inst in &blk.insts {
            let needs_prior_flags = maybe_cond.is_some()
                && matches!(inst.op, Op::SetFlags { .. } | Op::Opaque { .. });
            deps.push(DepEdgeJson {
                src_inst: inst.id.0,
                dst_inst: jmp_id,
                min_delta: if needs_prior_flags { 2 } else { 0 },
                exact_delta: None,
            });
        }
    }

    let _ = last_cmp_inst;
    Ok(BlockProblemJson {
        name: format!("{}_bb{}", kernel_name, blk.id.0),
        num_values,
        insts: inst_nodes,
        deps,
        live_in: live_in.iter().copied().collect(),
        live_out: live_out.iter().copied().collect(),
        pinned_regs: pinned_regs.clone(),
        stock_cycles,
    })
}

// =============================================================================
// 7. Candidate Enumeration per `ir::Inst`
// =============================================================================

fn enumerate_candidates(
    block: BlockId,
    inst: &Inst,
    poked_imms: &[PokedDecl],
    rules: &EmittableRules<'_>,
    cfg: &ExportConfig,
) -> Result<Vec<CandidateJson>, ExportError> {
    match &inst.op {
        Op::Nop => Ok(vec![CandidateJson {
            mnemonic: "noop".into(),
            unit: "NONE".into(),
            uses_ref: false,
            imm_byte_sizes: Vec::new(),
            latency: 0,
            rmw_pairs: Vec::new(),
            fixed_regs: Vec::new(),
            adj_regs: Vec::new(),
        }]),

        Op::Opaque { tag, .. } => Ok(vec![CandidateJson {
            mnemonic: format!("opaque:{tag}"),
            unit: "A".into(), // conservative 1-unit reservation; replace if raw class known
            uses_ref: false,
            imm_byte_sizes: Vec::new(),
            latency: 0,
            rmw_pairs: Vec::new(),
            fixed_regs: Vec::new(),
            adj_regs: Vec::new(),
        }]),

        // `Select`: predicated `mov` / `f4` / `movr7` / `pow2` overwriting `on_false` in place.
        Op::Select { on_true, on_false, .. } => {
            let Operand::Val(base_v) = *on_false else {
                return Err(ExportError::NoLegalCandidates {
                    block,
                    inst: inst.id,
                    op_debug: "Select on_false must be legalized to Val".into(),
                });
            };
            let dst_v = inst.results[0];
            let mut mov_cands = match_op_rules(
                block,
                inst,
                OpKind::Mov,
                &[(*on_true)],
                &[dst_v],
                poked_imms,
                rules,
                cfg,
            )?;
            for c in &mut mov_cands {
                c.rmw_pairs.push((base_v.0, dst_v.0));
            }
            Ok(mov_cands)
        }

        Op::Mov(src) => match_op_rules(block, inst, OpKind::Mov, &[*src], &inst.results, poked_imms, rules, cfg),
        Op::Add(a, b) => {
            let mut cands = Vec::new();
            for (x, y) in [(*a, *b), (*b, *a)] {
                cands.extend(match_op_rules(block, inst, OpKind::Add, &[x, y], &inst.results, poked_imms, rules, cfg)?);
                if let Operand::NegVal(neg_v) = x {
                    cands.extend(match_op_rules(
                        block, inst, OpKind::Sub, &[Operand::Val(neg_v), y], &inst.results, poked_imms, rules, cfg,
                    )?);
                }
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Sub(x, y) => match_op_rules(block, inst, OpKind::Sub, &[*x, *y], &inst.results, poked_imms, rules, cfg),
        Op::Add3(a, b, c) => {
            let mut cands = Vec::new();
            for perm in [
                [*a, *b, *c], [*a, *c, *b], [*b, *a, *c],
                [*b, *c, *a], [*c, *a, *b], [*c, *b, *a],
            ] {
                cands.extend(match_op_rules(block, inst, OpKind::Add3, &perm, &inst.results, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::AddH { a, b, .. } => {
            let mut cands = Vec::new();
            for (x, y) in [(*a, *b), (*b, *a)] {
                cands.extend(match_op_rules(block, inst, OpKind::AddH, &[x, y], &inst.results, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Mul(a, b) => {
            let mut cands = Vec::new();
            for (x, y) in [(*a, *b), (*b, *a)] {
                cands.extend(match_op_rules(block, inst, OpKind::Mul, &[x, y], &inst.results, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Mad { mul_a, mul_b, addend, sub_prod } => {
            let mut cands = Vec::new();
            for (a, b) in [(*mul_a, *mul_b), (*mul_b, *mul_a)] {
                cands.extend(match_op_rules(
                    block, inst, OpKind::Mad, &[a, b, *addend], &inst.results, poked_imms, rules, cfg,
                )?);
            }
            // Optional non-RMW MAC fallback (`mac_p1` / `mac_p1w2`) on MC-101 silicon.
            if cfg.allow_mad_on_mac {
                let synth_mac = Inst {
                    op: Op::Mac {
                        p1: Some(MacTerm::Product(*mul_a, *mul_b)),
                        neg_p1: *sub_prod,
                        w: Some(*addend),
                        p2: None,
                        half: false,
                    },
                    ..inst.clone()
                };
                cands.extend(enumerate_mac_candidates(block, &synth_mac, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Mac { .. } => enumerate_mac_candidates(block, inst, poked_imms, rules, cfg),
        Op::Newton { d, d1, y } => match_op_rules(
            block, inst, OpKind::Newton, &[Operand::Val(*d), Operand::Val(*d1), Operand::Val(*y)],
            &inst.results, poked_imms, rules, cfg,
        ),
        Op::Newton1 { d, d1, y } => match_op_rules(
            block, inst, OpKind::Newton1, &[Operand::Val(*d), Operand::Val(*d1), Operand::Val(*y)],
            &inst.results, poked_imms, rules, cfg,
        ),
        Op::Min(a, b) => {
            let mut cands = Vec::new();
            for (x, y) in [(*a, *b), (*b, *a)] {
                cands.extend(match_op_rules(block, inst, OpKind::Min, &[x, y], &inst.results, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Max(a, b) => {
            let mut cands = Vec::new();
            for (x, y) in [(*a, *b), (*b, *a)] {
                cands.extend(match_op_rules(block, inst, OpKind::Max, &[x, y], &inst.results, poked_imms, rules, cfg)?);
            }
            dedup_candidates(&mut cands);
            Ok(cands)
        }
        Op::Abs(a) => match_op_rules(block, inst, OpKind::Abs, &[*a], &inst.results, poked_imms, rules, cfg),
        Op::MaxAbs(x, y) => match_op_rules(block, inst, OpKind::MaxAbs, &[Operand::Val(*x), *y], &inst.results, poked_imms, rules, cfg),
        Op::AbsAdd(x, y) => match_op_rules(block, inst, OpKind::AbsAdd, &[Operand::Val(*x), *y], &inst.results, poked_imms, rules, cfg),
        Op::SubAbs { x, y } => match_op_rules(block, inst, OpKind::SubAbs, &[Operand::Val(*x), *y], &inst.results, poked_imms, rules, cfg),
        Op::ScalePow2 { x, .. } => match_op_rules(block, inst, OpKind::ScalePow2, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Frexp(x) => match_op_rules(block, inst, OpKind::Frexp, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Ldexp { x, exp } => match_op_rules(block, inst, OpKind::Ldexp, &[Operand::Val(*x), Operand::Val(*exp)], &inst.results, poked_imms, rules, cfg),
        Op::Bitwise { x, y, .. } => match_op_rules(block, inst, OpKind::Bitwise, &[Operand::Val(*x), *y], &inst.results, poked_imms, rules, cfg),
        Op::Bic { x, y } => match_op_rules(block, inst, OpKind::Bic, &[Operand::Val(*x), *y], &inst.results, poked_imms, rules, cfg),
        Op::PhAdd(a, b) => match_op_rules(block, inst, OpKind::PhAdd, &[Operand::Val(*a), Operand::Val(*b)], &inst.results, poked_imms, rules, cfg),
        Op::PhSub(a, b) => match_op_rules(block, inst, OpKind::PhSub, &[Operand::Val(*a), Operand::Val(*b)], &inst.results, poked_imms, rules, cfg),
        Op::PhAbs(x) => match_op_rules(block, inst, OpKind::PhAbs, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::PhClamp(x) => match_op_rules(block, inst, OpKind::PhClamp, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::PhWrap(x) => match_op_rules(block, inst, OpKind::PhWrap, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::PhTri(x) => match_op_rules(block, inst, OpKind::PhTri, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::PhMod2(x) => match_op_rules(block, inst, OpKind::PhMod2, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::PhNeg(x) => match_op_rules(block, inst, OpKind::PhNeg, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::DivSeed { num, den } => match_op_rules(block, inst, OpKind::DivSeed, &[Operand::Val(*num), Operand::Val(*den)], &inst.results, poked_imms, rules, cfg),
        Op::RecipSeed(x) => match_op_rules(block, inst, OpKind::RecipSeed, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::SqrtSplit(x) => match_op_rules(block, inst, OpKind::SqrtSplit, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::ExpSplit(x) => match_op_rules(block, inst, OpKind::ExpSplit, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Log2Split(x) => match_op_rules(block, inst, OpKind::Log2Split, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::AtanhSplit(x) => match_op_rules(block, inst, OpKind::AtanhSplit, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Sign(x) => match_op_rules(block, inst, OpKind::Sign, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Floor(x) => match_op_rules(block, inst, OpKind::Floor, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::Ceil(x) => match_op_rules(block, inst, OpKind::Ceil, &[Operand::Val(*x)], &inst.results, poked_imms, rules, cfg),
        Op::ReadF5 { .. } => match_op_rules(block, inst, OpKind::ReadF5, &[], &inst.results, poked_imms, rules, cfg),
        Op::AddHMod512 { d, .. } => match_op_rules(block, inst, OpKind::AddHMod512, &[Operand::Val(*d)], &inst.results, poked_imms, rules, cfg),
        Op::LoadDirect(r) => {
            ensure_fixed_memref(block, inst.id, *r)?;
            match_op_rules(block, inst, OpKind::LoadDirect, &[], &inst.results, poked_imms, rules, cfg)
        }
        Op::StoreDirect { addr, val } => {
            ensure_fixed_memref(block, inst.id, *addr)?;
            match_op_rules(block, inst, OpKind::StoreDirect, &[*val], &[], poked_imms, rules, cfg)
        }
        Op::LoadIndexed { .. } => match_op_rules(block, inst, OpKind::LoadIndexed, &[], &inst.results, poked_imms, rules, cfg),
        Op::StoreIndexed { val, .. } => match_op_rules(block, inst, OpKind::StoreIndexed, &[*val], &[], poked_imms, rules, cfg),
        Op::LoadRegIndirect { addr, .. } => match_op_rules(block, inst, OpKind::LoadRegIndirect, &[Operand::Val(*addr)], &inst.results, poked_imms, rules, cfg),
        Op::StoreRegIndirect { addr, val, .. } => match_op_rules(block, inst, OpKind::StoreRegIndirect, &[Operand::Val(*addr), *val], &[], poked_imms, rules, cfg),
        Op::SetHReg { val, .. } => match_op_rules(block, inst, OpKind::SetHReg, &[*val], &[], poked_imms, rules, cfg),
        Op::TapRequest { addr, .. } => match_op_rules(block, inst, OpKind::TapRequest, &[Operand::Val(*addr)], &[], poked_imms, rules, cfg),
        Op::Dsp6EnvWrite { val, .. } => match_op_rules(block, inst, OpKind::Dsp6EnvWrite, &[*val], &[], poked_imms, rules, cfg),
        Op::Cmp(a, b) => match_op_rules(block, inst, OpKind::Cmp, &[Operand::Val(*a), *b], &[], poked_imms, rules, cfg),
        Op::SetFlags { .. } => match_op_rules(block, inst, OpKind::SetFlags, &[], &[], poked_imms, rules, cfg),
    }
}

fn enumerate_mac_candidates(
    block: BlockId,
    inst: &Inst,
    poked_imms: &[PokedDecl],
    rules: &EmittableRules<'_>,
    cfg: &ExportConfig,
) -> Result<Vec<CandidateJson>, ExportError> {
    let Op::Mac { p1, neg_p1, w, p2, half } = &inst.op else { unreachable!() };
    let p1_perms = mac_term_perms(*p1);
    let p2_perms = mac_term_perms(*p2);

    let mut cands = Vec::new();
    let mut try_order = |t1: &Option<MacTerm>, t2: &Option<MacTerm>| -> Result<(), ExportError> {
        let mut flat = Vec::new();
        push_term_ops(*t1, &mut flat);
        if let Some(wv) = *w {
            flat.push(wv);
        }
        push_term_ops(*t2, &mut flat);
        cands.extend(match_op_rules(
            block, inst, OpKind::Mac, &flat, &inst.results, poked_imms, rules, cfg,
        )?);
        Ok(())
    };

    for t1 in &p1_perms {
        for t2 in &p2_perms {
            try_order(t1, t2)?;
            // If `!neg_p1`, P1 and P2 are interchangeable (lets an imm coefficient land on P2).
            if !*neg_p1 && t1.is_some() && t2.is_some() {
                try_order(t2, t1)?;
            }
        }
    }
    let _ = half;
    dedup_candidates(&mut cands);
    Ok(cands)
}

fn mac_term_perms(term: Option<MacTerm>) -> Vec<Option<MacTerm>> {
    match term {
        None => vec![None],
        Some(MacTerm::Single(a)) => vec![Some(MacTerm::Single(a))],
        Some(MacTerm::Product(a, b)) => {
            vec![Some(MacTerm::Product(a, b)), Some(MacTerm::Product(b, a))]
        }
    }
}

fn push_term_ops(term: Option<MacTerm>, out: &mut Vec<Operand>) {
    match term {
        None => {}
        Some(MacTerm::Single(a)) => out.push(a),
        Some(MacTerm::Product(a, b)) => {
            out.push(a);
            out.push(b);
        }
    }
}

fn match_op_rules(
    _block: BlockId,
    inst: &Inst,
    kind: OpKind,
    operands: &[Operand],
    results: &[ValueId],
    poked_imms: &[PokedDecl],
    rules: &EmittableRules<'_>,
    cfg: &ExportConfig,
) -> Result<Vec<CandidateJson>, ExportError> {
    let Some(list) = rules.by_op.get(&kind) else { return Ok(Vec::new()) };
    let mut out = Vec::new();

    for er in list {
        if !attrs_compatible(&inst.op, er) {
            continue;
        }
        if let Some(cand) = try_bind_rule(er, &inst.op, operands, results, poked_imms, cfg) {
            out.push(cand);
        }
    }
    Ok(out)
}

fn attrs_compatible(op: &Op, er: &EmittableRule<'_>) -> bool {
    let a: &OpAttrs = &er.mapping.attrs;
    match op {
        Op::AddH { hreg, .. } | Op::SetHReg { hreg, .. } => a.hreg == Some(*hreg as u8),
        Op::Mad { sub_prod, .. } => a.sub_prod == *sub_prod,
        Op::Mac { p1, neg_p1, w, p2, half } => {
            a.neg_p1 == *neg_p1
                && a.has_w == w.is_some()
                && a.half == *half
                && term_shape(*p1) == a.p1_shape.unwrap_or(TermShape::None)
                && term_shape(*p2) == a.p2_shape.unwrap_or(TermShape::None)
        }
        Op::ScalePow2 { shift, .. } => {
            let sign = a.shift_sign.unwrap_or(1);
            let bias = a.shift_bias.unwrap_or(0);
            let raw = (*shift - bias) * sign;
            (0..=15).contains(&raw)
        }
        Op::Bitwise { op: bop, .. } => a.bit_op.map(Into::into) == Some(*bop),
        Op::LoadDirect(MemRef::Fixed(addr)) | Op::StoreDirect { addr: MemRef::Fixed(addr), .. } => {
            if er.var.uses_slot.unwrap_or(false) {
                true // `ld`/`st` with 16-bit `[ref]` covers any bank/offset
            } else if let Some(b) = a.bank {
                if addr.bank as u8 != b {
                    return false;
                }
                if let Some(stride) = a.table_stride {
                    addr.offset < (stride as u16) * 8 // `ldb5d`/`ldb5ds`: N in 0..7, Y in 0..15
                } else {
                    let base = a.bank_base.unwrap_or(0);
                    addr.offset >= base && addr.offset < base + 16
                }
            } else {
                false
            }
        }
        Op::LoadIndexed { bank, hreg, offset } | Op::StoreIndexed { bank, hreg, offset, .. } => {
            a.bank == Some(*bank as u8) && a.hreg == Some(*hreg as u8) && *offset < 16
        }
        Op::LoadRegIndirect { bank, .. } | Op::StoreRegIndirect { bank, .. } => {
            a.bank == Some(*bank as u8)
        }
        Op::TapRequest { dest_hreg, width, .. } => {
            a.hreg == Some(*dest_hreg as u8)
                && a.tap_width.map(Into::into) == Some(*width)
        }
        Op::DivSeed { num, den } => {
            if er.var.mnemonic == "divseedr" {
                num == den
            } else {
                true
            }
        }
        _ => true,
    }
}

fn term_shape(t: Option<MacTerm>) -> TermShape {
    match t {
        None => TermShape::None,
        Some(MacTerm::Single(_)) => TermShape::Single,
        Some(MacTerm::Product(_, _)) => TermShape::Product,
    }
}

fn try_bind_rule(
    er: &EmittableRule<'_>,
    op: &Op,
    operands: &[Operand],
    results: &[ValueId],
    poked_imms: &[PokedDecl],
    cfg: &ExportConfig,
) -> Option<CandidateJson> {
    let mut imm_byte_sizes = Vec::new();
    let mut rmw_pairs = Vec::new();
    let mut fixed_regs: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut adj_regs = Vec::new();
    let mut field_to_in_val: BTreeMap<&str, ValueId> = BTreeMap::new();
    let mut field_to_out_val: BTreeMap<&str, ValueId> = BTreeMap::new();

    // Pre-record primary output fields so RMW / FieldOffset bindings can link to them.
    for (ob, &rv) in er.mapping.outputs.iter().zip(results.iter()) {
        if let OutputBind::Field { name } = ob {
            field_to_out_val.insert(name.as_str(), rv);
        }
    }

    let mut op_idx = 0usize;
    for bind in &er.mapping.inputs {
        match bind {
            InputBind::RefSlot | InputBind::UnitFlags => continue,

            InputBind::Pow2Const { bias, .. } => {
                // Transfer unit `pow2` / `pow2_lo`: matches only exact power-of-two Imms!
                let Operand::Imm(word, _) = operands.get(op_idx).copied()? else { return None };
                op_idx += 1;
                let matched = (0i8..=15).any(|y| {
                    let exp = y + *bias;
                    exp <= 8 && DspWord::pow2(exp) == word
                });
                if !matched {
                    return None;
                }
            }

            InputBind::ImplicitReg { reg } => {
                let Operand::Val(v) = operands.get(op_idx).copied()? else { return None };
                op_idx += 1;
                fixed_regs.push((v.0, vec![*reg]));
            }

            InputBind::DestRead { field } => {
                let Operand::Val(v) = operands.get(op_idx).copied()? else { return None };
                op_idx += 1;
                field_to_in_val.insert(field.as_str(), v);
                if let Some(&out_v) = field_to_out_val.get(field.as_str()) {
                    rmw_pairs.push((v.0, out_v.0));
                }
            }

            InputBind::FieldOffset { name, offset } => {
                let Operand::Val(v) = operands.get(op_idx).copied()? else { return None };
                op_idx += 1;
                if let Some(&base_v) = field_to_in_val
                    .get(name.as_str())
                    .or_else(|| field_to_out_val.get(name.as_str()))
                {
                    adj_regs.push((base_v.0, v.0, *offset));
                }
            }

            InputBind::NegField { name } => {
                // `minn` / `maxn` negate `rX` in hardware -> require `Operand::NegVal`.
                let Operand::NegVal(v) = operands.get(op_idx).copied()? else { return None };
                op_idx += 1;
                field_to_in_val.insert(name.as_str(), v);
                apply_isa_reg_restrictions(er, name, v, &mut fixed_regs);
            }

            InputBind::Field { name } => {
                let operand = operands.get(op_idx).copied()?;
                op_idx += 1;
                let is_coef_imm = er.fam.name == "mac" && name == "C" && er.var.coef_bits.is_some();
                let mode_is_sel = er.var.mode_is_selector.unwrap_or(er.fam.mode_is_selector);
                let field_allows_imm = is_coef_imm
                    || (!mode_is_sel
                        && er.fam.operands.iter().any(|o| o.name == *name && o.immediate)
                        && !when_forces_reg_mode(er.var, name));

                match operand {
                    Operand::Val(v) => {
                        if is_coef_imm {
                            return None; // immediate-coefficient MAC variant cannot take reg C
                        }
                        if er.var.when.get("mode").and_then(|m| m.get("ge")).is_some()
                            && name == "Y"
                        {
                            return None; // immediate-only variant (`absyi`, `and1i`, etc.)
                        }
                        field_to_in_val.insert(name.as_str(), v);
                        apply_isa_reg_restrictions(er, name, v, &mut fixed_regs);
                    }
                    Operand::NegVal(v) => {
                        if is_coef_imm {
                            return None; // immediate-coefficient MAC variant cannot take negated reg C
                        }
                        if er.var.when.get("mode").and_then(|m| m.get("ge")).is_some()
                            && name == "Y"
                        {
                            return None; // immediate-only variant
                        }
                        if !field_supports_negation(er, name) {
                            return None;
                        }
                        field_to_in_val.insert(name.as_str(), v);
                        apply_isa_reg_restrictions(er, name, v, &mut fixed_regs);
                    }
                    Operand::Imm(word, width) => {
                        if !field_allows_imm {
                            return None;
                        }
                        let bytes = if let Some(cbits) = er.var.coef_bits.filter(|_| is_coef_imm) {
                            let cw = width_from_bits(cbits)?;
                            if cw.truncate(word) != word {
                                return None; // would lose precision
                            }
                            cbits / 8
                        } else if cfg.preserve_imm_widths {
                            width.bits() / 8
                        } else {
                            narrowest_imm_bytes(word)
                        };
                        imm_byte_sizes.push(bytes);
                    }
                    Operand::Poked(pid) => {
                        if !field_allows_imm {
                            return None;
                        }
                        let decl = &poked_imms[pid.0 as usize];
                        if let Some(cbits) = er.var.coef_bits.filter(|_| is_coef_imm) {
                            if decl.width.bits() != cbits {
                                return None; // poked width must match locked MAC coef width
                            }
                        }
                        imm_byte_sizes.push(decl.width.bits() / 8);
                    }
                }
            }
        }
    }

    if op_idx != operands.len() {
        return None;
    }

    // Bind secondary output constraints (`FieldOffset`, `OperandWrite`).
    for (ob, &rv) in er.mapping.outputs.iter().zip(results.iter()) {
        match ob {
            OutputBind::Field { .. } => {}
            OutputBind::FieldOffset { name, offset } => {
                if let Some(&base_v) = field_to_out_val.get(name.as_str()) {
                    adj_regs.push((base_v.0, rv.0, *offset));
                }
            }
            OutputBind::OperandWrite { name } => {
                if let Some(&in_v) = field_to_in_val.get(name.as_str()) {
                    rmw_pairs.push((in_v.0, rv.0));
                }
            }
        }
    }

    // `divseed` requires `X` to be even (`r0, r2, r4, r6`).
    if er.var.mnemonic == "divseed" {
        if let Some(&xv) = field_to_in_val.get("X") {
            fixed_regs.push((xv.0, vec![0, 2, 4, 6]));
        }
    }

    // `absyi` has `when.mode >= 1` (immediate Y only) — already enforced above.
    let _ = op;
    Some(CandidateJson {
        mnemonic: er.var.mnemonic.clone(),
        unit: er.unit.into(),
        uses_ref: er.var.uses_slot.unwrap_or(false),
        imm_byte_sizes,
        latency: er.mapping.latency_cycles,
        rmw_pairs,
        fixed_regs,
        adj_regs,
    })
}

fn when_forces_reg_mode(var: &IsaVariant, field: &str) -> bool {
    let key = match field {
        "Y" => if var.when.contains_key("modeY") { "modeY" } else { "mode" },
        "W" => "modeW",
        _ => return false,
    };
    var.when.get(key).and_then(|v| v.as_i64()) == Some(0)
}

fn field_supports_negation(er: &EmittableRule<'_>, field: &str) -> bool {
    let mode_is_sel = er.var.mode_is_selector.unwrap_or(er.fam.mode_is_selector);
    match er.fam.name.as_str() {
        "alu_a" => field == "Y" && !mode_is_sel,
        "alu_b" => field == "Y" && !mode_is_sel && er.var.mnemonic != "divseed" && er.var.mnemonic != "divseedr",
        "mac" => field == "W" || field == "Z", // Y bit 3 is NOT negation (DISCREPANCIES D3)
        _ => false,
    }
}

/// Extract `r0..r3` vs `r4..r7` constraints on `alu_b` variants whose `when.b11_8` pins `X[2]`.
fn apply_isa_reg_restrictions(
    er: &EmittableRule<'_>,
    field: &str,
    val: ValueId,
    fixed_regs: &mut Vec<(u32, Vec<u8>)>,
) {
    if er.fam.name != "alu_b" || field != "X" {
        return;
    }
    if let Some(nib) = er.var.when.get("b11_8").and_then(|v| v.as_i64()) {
        // Nibble bit 0 carries X[2]: even -> r0..r3, odd -> r4..r7 (unless e_family/divseed).
        if nib <= 13 {
            let regs = if (nib & 1) == 0 { vec![0, 1, 2, 3] } else { vec![4, 5, 6, 7] };
            fixed_regs.push((val.0, regs));
        }
    }
}

fn narrowest_imm_bytes(w: DspWord) -> u8 {
    if (w.0 & 0x0000_FFFF) == 0 {
        2
    } else if (w.0 & 0x0000_00FF) == 0 {
        3
    } else {
        4
    }
}

fn width_from_bits(bits: u8) -> Option<ImmWidth> {
    match bits {
        16 => Some(ImmWidth::Imm16),
        24 => Some(ImmWidth::Imm24),
        32 => Some(ImmWidth::Imm32),
        _ => None,
    }
}

fn dedup_candidates(cands: &mut Vec<CandidateJson>) {
    let mut seen = BTreeSet::new();
    cands.retain(|c| {
        let key = (
            c.mnemonic.clone(),
            c.unit.clone(),
            c.uses_ref,
            c.imm_byte_sizes.clone(),
            c.rmw_pairs.clone(),
            c.fixed_regs.clone(),
            c.adj_regs.clone(),
        );
        seen.insert(key)
    });
}

fn ensure_fixed_memref(block: BlockId, inst: InstId, r: MemRef) -> Result<MemAddr, ExportError> {
    match r {
        MemRef::Fixed(a) => Ok(a),
        MemRef::Sym { .. } => Err(ExportError::UnresolvedSymSlot { block, inst }),
    }
}

// =============================================================================
// 8. Non-SSA `DepEdge` Builder (Address-Disambiguated Memory, HRegs, Flags)
// =============================================================================

#[derive(Default)]
struct BankTracker {
    /// Last writer / readers since last writer per known direct offset.
    direct_write: BTreeMap<u16, (u32, u32)>, // offset -> (inst_id, latency)
    direct_reads: BTreeMap<u16, Vec<u32>>,
    /// Unknown-offset accesses (indexed, reg-indirect, tapreq on Bank 2).
    wild_write: Option<(u32, u32)>,
    wild_reads: Vec<u32>,
}

fn build_dep_edges(
    blk: &Block,
    def_inst_of_val: &BTreeMap<u32, u32>,
    cfg: &ExportConfig,
) -> Result<Vec<DepEdgeJson>, ExportError> {
    let mut edges: Vec<DepEdgeJson> = Vec::new();
    let mut add_edge = |src: u32, dst: u32, min_delta: u32, exact: Option<i32>| {
        if src != dst {
            edges.push(DepEdgeJson { src_inst: src, dst_inst: dst, min_delta, exact_delta: exact });
        }
    };

    let mut banks: [BankTracker; 8] = core::array::from_fn(|_| BankTracker::default());
    let mut hreg_write: [Option<u32>; 4] = [None; 4];
    let mut hreg_reads: [Vec<u32>; 4] = core::array::from_fn(|_| Vec::new());
    let mut flag_write: [Option<u32>; 5] = [None; 5];
    let mut flag_reads: [Vec<u32>; 5] = core::array::from_fn(|_| Vec::new());
    let mut last_dsp6: Option<u32> = None;
    let mut last_cmp: Option<u32> = None;
    let mut last_barrier: Option<u32> = None;

    for inst in &blk.insts {
        let id = inst.id.0;

        // Every effectful/non-pure op respects prior `Opaque` barriers.
        let eff = inst.op.effects();
        if let Some(bar) = last_barrier {
            if !eff.reads.is_empty() || !eff.writes.is_empty() || inst.pred.is_some() {
                add_edge(bar, id, 1, None);
            }
        }

        // 1. Flag reads from `inst.pred` or `Op::Select`.
        let pred_cc = match (&inst.op, inst.pred) {
            (Op::Select { cond, .. }, _) => Some(cond.cc),
            (_, Some(p)) => Some(p.cc),
            _ => None,
        };
        if let Some(cc) = pred_cc {
            let groups: Vec<FlagGroup> = match cfg.cc_to_group {
                Some(f) => vec![f(cc)],
                None => vec![FlagGroup::G1, FlagGroup::G2, FlagGroup::G3, FlagGroup::G4, FlagGroup::G5],
            };
            for g in groups {
                if let Some(w) = flag_write[g.index()] {
                    // Hardware flag law (`test_resched.py`): `setflags -> cond` requires distance 2.
                    add_edge(w, id, 2, None);
                }
                flag_reads[g.index()].push(id);
            }
        }

        // 2. Op-specific resource dependencies.
        match &inst.op {
            Op::LoadDirect(MemRef::Fixed(addr)) => {
                let bt = &mut banks[addr.bank.index()];
                if let Some((w, lat)) = bt.direct_write.get(&addr.offset).copied() {
                    add_edge(w, id, lat, None);
                }
                if let Some((w, lat)) = bt.wild_write {
                    add_edge(w, id, lat, None);
                }
                bt.direct_reads.entry(addr.offset).or_default().push(id);
            }
            Op::StoreDirect { addr: MemRef::Fixed(addr), .. } => {
                let bt = &mut banks[addr.bank.index()];
                if let Some((w, lat)) = bt.direct_write.get(&addr.offset).copied() {
                    add_edge(w, id, lat, None);
                }
                if let Some((w, lat)) = bt.wild_write {
                    add_edge(w, id, lat, None);
                }
                if let Some(rs) = bt.direct_reads.remove(&addr.offset) {
                    for r in rs { add_edge(r, id, 1, None); }
                }
                for &r in &bt.wild_reads {
                    add_edge(r, id, 1, None);
                }
                bt.direct_write.insert(addr.offset, (id, 1));
            }
            Op::LoadIndexed { bank, hreg, .. } => {
                if let Some(w) = hreg_write[hreg.index()] { add_edge(w, id, 1, None); }
                hreg_reads[hreg.index()].push(id);
                let bt = &mut banks[bank.index()];
                for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                bt.wild_reads.push(id);
            }
            Op::StoreIndexed { bank, hreg, .. } => {
                if let Some(w) = hreg_write[hreg.index()] { add_edge(w, id, 1, None); }
                hreg_reads[hreg.index()].push(id);
                let bt = &mut banks[bank.index()];
                for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                for rs in bt.direct_reads.values() { for &r in rs { add_edge(r, id, 1, None); } }
                for &r in &bt.wild_reads { add_edge(r, id, 1, None); }
                bt.direct_write.clear();
                bt.direct_reads.clear();
                bt.wild_reads.clear();
                bt.wild_write = Some((id, 1));
            }
            Op::LoadRegIndirect { bank, .. } => {
                let bt = &mut banks[bank.index()];
                for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                bt.wild_reads.push(id);
            }
            Op::StoreRegIndirect { bank, .. } => {
                let bt = &mut banks[bank.index()];
                for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                for rs in bt.direct_reads.values() { for &r in rs { add_edge(r, id, 1, None); } }
                for &r in &bt.wild_reads { add_edge(r, id, 1, None); }
                bt.direct_write.clear();
                bt.direct_reads.clear();
                bt.wild_reads.clear();
                bt.wild_write = Some((id, 1));
            }
            Op::AddH { hreg, .. } | Op::AddHMod512 { hreg, .. } => {
                if let Some(w) = hreg_write[hreg.index()] { add_edge(w, id, 1, None); }
                hreg_reads[hreg.index()].push(id);
            }
            Op::SetHReg { hreg, .. } => {
                let hi = hreg.index();
                if let Some(w) = hreg_write[hi] { add_edge(w, id, 1, None); }
                for r in hreg_reads[hi].drain(..) { add_edge(r, id, 1, None); }
                hreg_write[hi] = Some(id);
            }
            Op::TapRequest { dest_hreg, .. } => {
                let hi = dest_hreg.index();
                if let Some(w) = hreg_write[hi] { add_edge(w, id, 1, None); }
                hreg_reads[hi].push(id);
                let bt = &mut banks[MemBank::Bank2.index()];
                for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                for rs in bt.direct_reads.values() { for &r in rs { add_edge(r, id, 1, None); } }
                for &r in &bt.wild_reads { add_edge(r, id, 1, None); }
                bt.direct_write.clear();
                bt.direct_reads.clear();
                bt.wild_reads.clear();
                bt.wild_write = Some((id, cfg.tap_latency.max(1)));
            }
            Op::Dsp6EnvWrite { .. } => {
                if let Some(prev) = last_dsp6 { add_edge(prev, id, 1, None); }
                last_dsp6 = Some(id);
            }
            Op::Cmp(..) => {
                if let Some(prev) = last_cmp { add_edge(prev, id, 1, None); }
                last_cmp = Some(id);
            }
            Op::SetFlags { group, src } => {
                // Same-cycle link to the unit whose flags are being latched!
                let producer = match src {
                    Some(v) => def_inst_of_val.get(&v.0).copied(),
                    None => last_cmp,
                };
                let Some(prod_id) = producer else {
                    return Err(ExportError::MissingSetFlagsProducer { block: blk.id, inst: inst.id });
                };
                add_edge(prod_id, id, 0, Some(0));

                let gi = group.index();
                if let Some(w) = flag_write[gi] { add_edge(w, id, 1, None); }
                for r in flag_reads[gi].drain(..) { add_edge(r, id, 1, None); }
                flag_write[gi] = Some(id);
            }
            Op::Opaque { .. } => {
                // Full barrier against all prior tracked state.
                for bt in &mut banks {
                    for &(w, lat) in bt.direct_write.values() { add_edge(w, id, lat, None); }
                    if let Some((w, lat)) = bt.wild_write { add_edge(w, id, lat, None); }
                    for rs in bt.direct_reads.values() { for &r in rs { add_edge(r, id, 1, None); } }
                    for &r in &bt.wild_reads { add_edge(r, id, 1, None); }
                    bt.direct_write.clear();
                    bt.direct_reads.clear();
                    bt.wild_reads.clear();
                    bt.wild_write = Some((id, 1));
                }
                for hi in 0..4 {
                    if let Some(w) = hreg_write[hi] { add_edge(w, id, 1, None); }
                    for r in hreg_reads[hi].drain(..) { add_edge(r, id, 1, None); }
                    hreg_write[hi] = Some(id);
                }
                for gi in 0..5 {
                    if let Some(w) = flag_write[gi] { add_edge(w, id, 1, None); }
                    for r in flag_reads[gi].drain(..) { add_edge(r, id, 1, None); }
                    flag_write[gi] = Some(id);
                }
                if let Some(prev) = last_dsp6 { add_edge(prev, id, 1, None); }
                last_dsp6 = Some(id);
                last_barrier = Some(id);
            }
            _ => {}
        }
    }

    Ok(edges)
}

// =============================================================================
// 9. Cross-Block Liveness (`live_in` / `live_out` per Basic Block)
// =============================================================================

fn compute_block_liveness(
    kernel: &Kernel,
) -> (BTreeMap<BlockId, BTreeSet<u32>>, BTreeMap<BlockId, BTreeSet<u32>>) {
    let mut def_block: BTreeMap<u32, BlockId> = BTreeMap::new();
    let mut use_blocks: BTreeMap<u32, BTreeSet<BlockId>> = BTreeMap::new();
    let mut succs: BTreeMap<BlockId, Vec<BlockId>> = BTreeMap::new();

    for blk in &kernel.blocks {
        for &p in &blk.params {
            def_block.insert(p.0, blk.id);
        }
        for inst in &blk.insts {
            for &r in &inst.results {
                def_block.insert(r.0, blk.id);
            }
            if !matches!(inst.op, Op::SetFlags { .. }) {
                inst.op.visit_inputs(|op| {
                    if let Some(v) = op.value_id() {
                        use_blocks.entry(v.0).or_default().insert(blk.id);
                    }
                });
            }
        }
        let mut add_target = |t: &JumpTarget| {
            succs.entry(blk.id).or_default().push(t.block);
            for &arg in &t.args {
                use_blocks.entry(arg.0).or_default().insert(blk.id);
            }
        };
        match &blk.term {
            Terminator::Jump(t) => add_target(t),
            Terminator::Branch { if_true, if_false, .. } => {
                add_target(if_true);
                add_target(if_false);
            }
            Terminator::Return => {}
        }
    }

    // Standard backward dataflow fixpoint over SSA values.
    let mut live_in: BTreeMap<BlockId, BTreeSet<u32>> = BTreeMap::new();
    let mut live_out: BTreeMap<BlockId, BTreeSet<u32>> = BTreeMap::new();
    for blk in &kernel.blocks {
        let mut lin = BTreeSet::new();
        for &p in &blk.params {
            lin.insert(p.0);
        }
        for (&v, ubs) in &use_blocks {
            if ubs.contains(&blk.id) && def_block.get(&v) != Some(&blk.id) {
                lin.insert(v);
            }
        }
        live_in.insert(blk.id, lin);
        live_out.insert(blk.id, BTreeSet::new());
    }

    let mut changed = true;
    while changed {
        changed = false;
        for blk in &kernel.blocks {
            let mut new_out = BTreeSet::new();
            if let Some(ss) = succs.get(&blk.id) {
                for s in ss {
                    let s_params: BTreeSet<u32> =
                        kernel.blocks[s.0 as usize].params.iter().map(|v| v.0).collect();
                    for &v in &live_in[s] {
                        if !s_params.contains(&v) {
                            new_out.insert(v);
                        }
                    }
                }
            }
            let out_entry = live_out.get_mut(&blk.id).unwrap();
            for v in new_out {
                if out_entry.insert(v) {
                    changed = true;
                    if def_block.get(&v) != Some(&blk.id) {
                        live_in.get_mut(&blk.id).unwrap().insert(v);
                    }
                }
            }
        }
    }

    (live_in, live_out)
}

// =============================================================================
// 10. Per-Instruction Emitter Metadata (`inst_meta` for `sched/emit_asm.py`)
// =============================================================================

fn operand_imm_meta(
    field: &str,
    op: Operand,
    poked_imms: &[PokedDecl],
    cfg: &ExportConfig,
) -> Option<ImmMetaJson> {
    match op {
        Operand::Imm(w, width) => {
            let bits = if cfg.preserve_imm_widths {
                width.bits()
            } else {
                min_lossless_bits(w, width)
            };
            Some(ImmMetaJson {
                field: field.into(),
                raw: w.to_raw(),
                bits,
                poked_id: None,
                poked_name: None,
            })
        }
        Operand::Poked(pid) => {
            let decl = &poked_imms[pid.0 as usize];
            Some(ImmMetaJson {
                field: field.into(),
                raw: decl.default.to_raw(),
                bits: decl.width.bits(),
                poked_id: Some(pid.0),
                poked_name: Some(decl.name.clone()),
            })
        }
        Operand::Val(_) | Operand::NegVal(_) => None,
    }
}

fn min_lossless_bits(w: DspWord, declared: ImmWidth) -> u8 {
    let raw = w.to_raw();
    let min_b = if (raw & 0xFFFF) == 0 {
        16
    } else if (raw & 0xFF) == 0 {
        24
    } else {
        32
    };
    min_b.min(declared.bits())
}

fn op_family_hint(op: &Op, candidates: &[CandidateJson]) -> String {
    match op {
        Op::LoadDirect(_)
        | Op::StoreDirect { .. }
        | Op::LoadIndexed { .. }
        | Op::StoreIndexed { .. }
        | Op::LoadRegIndirect { .. }
        | Op::StoreRegIndirect { .. }
        | Op::TapRequest { .. }
        | Op::Dsp6EnvWrite { .. } => "transfer".into(),
        Op::SetHReg { .. } => "hreg".into(),
        Op::SetFlags { .. } => "cond".into(),
        Op::Mac { .. } => "mac".into(),
        Op::DivSeed { .. }
        | Op::RecipSeed(_)
        | Op::SqrtSplit(_)
        | Op::ExpSplit(_)
        | Op::Log2Split(_)
        | Op::AtanhSplit(_) => "sfu".into(),
        Op::ReadF5 { .. } => "f_words".into(),
        _ => match candidates.first().map(|c| c.unit.as_str()) {
            Some("A") => "alu_a".into(),
            Some("B") => "alu_b".into(),
            Some("M") => "mac".into(),
            Some("T") => "transfer".into(),
            Some("C") => "cond".into(),
            _ => "alu_a".into(),
        },
    }
}

fn build_inst_meta(
    inst: &Inst,
    candidates: &[CandidateJson],
    poked_imms: &[PokedDecl],
    in_neg: Vec<bool>,
    cond_negate: bool,
    cfg: &ExportConfig,
) -> InstMetaJson {
    let family = op_family_hint(&inst.op, candidates);
    let mut ref_addr = None;
    let mut imms = Vec::new();
    let mut numbers = BTreeMap::new();
    let mut hreg = None;

    match &inst.op {
        Op::Mov(src) | Op::Abs(src) => {
            if let Some(m) = operand_imm_meta("Y", *src, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::Select { on_true, .. } => {
            if let Some(m) = operand_imm_meta("Y", *on_true, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::Add(a, b) | Op::Sub(a, b) | Op::Mul(a, b) | Op::Min(a, b) | Op::Max(a, b) => {
            if let Some(m) = operand_imm_meta("Y", *b, poked_imms, cfg) {
                imms.push(m);
            } else if let Some(m) = operand_imm_meta("Y", *a, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::Cmp(_, y)
        | Op::MaxAbs(_, y)
        | Op::AbsAdd(_, y)
        | Op::SubAbs { y, .. }
        | Op::Bitwise { y, .. }
        | Op::Bic { y, .. } => {
            if let Some(m) = operand_imm_meta("Y", *y, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::Add3(a, b, c) => {
            for op in [*c, *b, *a] {
                if let Some(m) = operand_imm_meta("Y", op, poked_imms, cfg) {
                    imms.push(m);
                    break;
                }
            }
        }
        Op::Mad { mul_a, mul_b, addend, .. } => {
            if let Some(m) = operand_imm_meta("Y", *mul_b, poked_imms, cfg)
                .or_else(|| operand_imm_meta("Y", *mul_a, poked_imms, cfg))
            {
                imms.push(m);
            }
            if let Some(m) = operand_imm_meta("W", *addend, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::Mac { p1, w, p2, .. } => {
            if let Some(t) = p1 {
                match *t {
                    MacTerm::Single(op) => {
                        if let Some(m) = operand_imm_meta("Y", op, poked_imms, cfg) {
                            imms.push(m);
                        }
                    }
                    MacTerm::Product(a, b) => {
                        if let Some(m) = operand_imm_meta("Y", b, poked_imms, cfg)
                            .or_else(|| operand_imm_meta("Y", a, poked_imms, cfg))
                        {
                            imms.push(m);
                        }
                    }
                }
            }
            if let Some(wop) = *w {
                if let Some(m) = operand_imm_meta("W", wop, poked_imms, cfg) {
                    imms.push(m);
                }
            }
            if let Some(t) = p2 {
                match *t {
                    MacTerm::Single(op) => {
                        if let Some(m) = operand_imm_meta("C", op, poked_imms, cfg) {
                            imms.push(m);
                        }
                    }
                    MacTerm::Product(a, b) => {
                        if let Some(m) = operand_imm_meta("C", b, poked_imms, cfg)
                            .or_else(|| operand_imm_meta("C", a, poked_imms, cfg))
                        {
                            imms.push(m);
                        }
                    }
                }
            }
        }
        Op::ScalePow2 { shift, .. } => {
            numbers.insert("Y".into(), i32::from(shift.unsigned_abs()));
        }
        Op::LoadDirect(MemRef::Fixed(addr)) | Op::StoreDirect { addr: MemRef::Fixed(addr), .. } => {
            ref_addr = Some(addr.to_flat());
        }
        Op::LoadIndexed { offset, .. } | Op::StoreIndexed { offset, .. } => {
            numbers.insert("Y".into(), i32::from(*offset));
        }
        Op::SetHReg { hreg: hr, val } => {
            hreg = Some(4 + hr.index() as u8);
            if let Some(m) = operand_imm_meta("value", *val, poked_imms, cfg) {
                imms.push(m);
            }
        }
        Op::SetFlags { group, .. } => {
            numbers.insert("R".into(), (group.index() + 1) as i32);
        }
        Op::ReadF5 { y } => {
            numbers.insert("Y".into(), i32::from(*y));
        }
        Op::TapRequest { aux, .. } => {
            numbers.insert("Y".into(), i32::from(*aux));
        }
        Op::Dsp6EnvWrite { channel, reg, .. } => {
            numbers.insert("Y".into(), i32::from(*channel * 4 + *reg));
        }
        _ => {}
    }

    InstMetaJson {
        family,
        in_neg,
        ref_addr,
        imms,
        numbers,
        hreg,
        cond_negate,
        jump_target_block: None,
    }
}

// =============================================================================
// 11. Pre-Scheduling Register-Pressure Pass (Stage A Remat + Stage B Spill)
// =============================================================================

fn collect_fixed_addrs(kernel: &Kernel) -> BTreeSet<MemAddr> {
    let mut used = BTreeSet::new();
    for ring in &kernel.ring_shifts {
        for &off in &ring.addrs {
            used.insert(MemAddr { bank: ring.bank, offset: off });
        }
    }
    for blk in &kernel.blocks {
        for inst in &blk.insts {
            if let Op::LoadDirect(MemRef::Fixed(a)) | Op::StoreDirect { addr: MemRef::Fixed(a), .. } =
                &inst.op
            {
                used.insert(*a);
            }
        }
    }
    used
}

struct ScratchAllocator {
    pool: Vec<MemAddr>,
    used: BTreeSet<MemAddr>,
    fallback_cursor: u16,
}

impl ScratchAllocator {
    fn new(pool: &[MemAddr], reserved: &BTreeSet<MemAddr>) -> Self {
        Self {
            pool: pool.iter().copied().filter(|a| !reserved.contains(a)).collect(),
            used: reserved.clone(),
            fallback_cursor: 0x0100,
        }
    }

    fn alloc(&mut self) -> Option<MemAddr> {
        while let Some(a) = self.pool.pop() {
            if self.used.insert(a) {
                return Some(a);
            }
        }
        // Fallback: free Bank 1 (non-ring) scratch offsets 0x0100..0x07FF.
        while self.fallback_cursor < 0x0800 {
            let cand = MemAddr { bank: MemBank::Bank1, offset: self.fallback_cursor };
            self.fallback_cursor += 1;
            if self.used.insert(cand) {
                return Some(cand);
            }
        }
        None
    }
}

fn inst_reads(inst: &Inst) -> Vec<u32> {
    let mut r = Vec::new();
    if matches!(inst.op, Op::SetFlags { .. }) {
        return r;
    }
    inst.op.visit_inputs(|op| {
        if let Some(v) = op.value_id() {
            if !r.contains(&v.0) {
                r.push(v.0);
            }
        }
    });
    r
}

fn rewrite_inst_val(inst: &mut Inst, from: u32, to: u32) -> bool {
    let f = ValueId(from);
    let t = ValueId(to);
    fn rw_op(op: &mut Operand, f: ValueId, t: ValueId) -> bool {
        match op {
            Operand::Val(v) if *v == f => { *v = t; true }
            Operand::NegVal(v) if *v == f => { *v = t; true }
            _ => false,
        }
    }
    fn rw_val(v: &mut ValueId, f: ValueId, t: ValueId) -> bool {
        if *v == f { *v = t; true } else { false }
    }
    fn rw_term(term: &mut Option<MacTerm>, f: ValueId, t: ValueId) -> bool {
        if let Some(mt) = term {
            match mt {
                MacTerm::Single(op) => rw_op(op, f, t),
                MacTerm::Product(a, b) => rw_op(a, f, t) | rw_op(b, f, t),
            }
        } else {
            false
        }
    }
    match &mut inst.op {
        Op::Mov(a) | Op::Abs(a) => rw_op(a, f, t),
        Op::Add(a, b) | Op::Sub(a, b) | Op::Mul(a, b) | Op::Min(a, b) | Op::Max(a, b) => {
            rw_op(a, f, t) | rw_op(b, f, t)
        }
        Op::Cmp(x, y) | Op::MaxAbs(x, y) | Op::AbsAdd(x, y)
        | Op::SubAbs { x, y } | Op::Bitwise { x, y, .. } | Op::Bic { x, y } => {
            rw_val(x, f, t) | rw_op(y, f, t)
        }
        Op::Add3(a, b, c) => rw_op(a, f, t) | rw_op(b, f, t) | rw_op(c, f, t),
        Op::AddH { a, .. } => rw_op(a, f, t),
        Op::Mad { mul_a, mul_b, addend, .. } => {
            rw_op(mul_a, f, t) | rw_op(mul_b, f, t) | rw_op(addend, f, t)
        }
        Op::Mac { p1, w, p2, .. } => {
            let mut c = rw_term(p1, f, t);
            if let Some(wo) = w { c |= rw_op(wo, f, t); }
            c | rw_term(p2, f, t)
        }
        Op::ScalePow2 { x, .. } | Op::PhClamp(x) | Op::PhWrap(x) | Op::PhTri(x) | Op::PhMod2(x)
        | Op::PhAbs(x) | Op::PhNeg(x)
        | Op::Sign(x) | Op::Frexp(x) | Op::RecipSeed(x) | Op::SqrtSplit(x) | Op::ExpSplit(x)
        | Op::Log2Split(x) | Op::AtanhSplit(x) | Op::Floor(x) | Op::Ceil(x) => rw_val(x, f, t),
        Op::Ldexp { x, exp } => rw_val(x, f, t) | rw_val(exp, f, t),
        Op::PhAdd(d, y) | Op::PhSub(d, y) => rw_val(d, f, t) | rw_val(y, f, t),
        Op::Newton { d, d1, y } | Op::Newton1 { d, d1, y } => {
            rw_val(d, f, t) | rw_val(d1, f, t) | rw_val(y, f, t)
        }
        Op::DivSeed { num, den } => rw_val(num, f, t) | rw_val(den, f, t),
        Op::AddHMod512 { d, .. } => rw_val(d, f, t),
        Op::StoreDirect { val, .. } | Op::StoreIndexed { val, .. }
        | Op::SetHReg { val, .. } | Op::Dsp6EnvWrite { val, .. } => rw_op(val, f, t),
        Op::LoadRegIndirect { addr, .. } | Op::TapRequest { addr, .. } => rw_val(addr, f, t),
        Op::StoreRegIndirect { addr, val, .. } => rw_val(addr, f, t) | rw_op(val, f, t),
        Op::Select { on_true, on_false, .. } => rw_op(on_true, f, t) | rw_op(on_false, f, t),
        Op::Opaque { inputs, .. } => {
            let mut c = false;
            for op in inputs { c |= rw_op(op, f, t); }
            c
        }
        Op::LoadDirect(_) | Op::LoadIndexed { .. } | Op::SetFlags { .. } | Op::ReadF5 { .. } | Op::Nop => false,
    }
}

/// Analyze live set at every instruction index in `blk.insts` (returning `(peak_live, peak_pos, live_at_peak)`).
fn measure_block_pressure(
    blk: &Block,
    live_in: &BTreeSet<u32>,
    live_out: &BTreeSet<u32>,
) -> (usize, usize, BTreeSet<u32>) {
    let n = blk.insts.len();
    if n == 0 {
        return (live_in.len().max(live_out.len()), 0, live_in.clone());
    }
    // Backward liveness pass over `blk.insts`.
    let mut live = live_out.clone();
    let mut peak = live.len();
    let mut peak_pos = n - 1;
    let mut peak_set = live.clone();

    for i in (0..n).rev() {
        let inst = &blk.insts[i];
        // Peak across output writeback (multi-result SFU/Newton ops occupy all outputs simultaneously).
        let mut at_out = live.clone();
        for &r in &inst.results {
            at_out.insert(r.0);
        }
        if at_out.len() > peak {
            peak = at_out.len();
            peak_pos = i;
            peak_set = at_out;
        }
        for &r in &inst.results {
            live.remove(&r.0);
        }
        for v in inst_reads(inst) {
            live.insert(v);
        }
        if live.len() > peak {
            peak = live.len();
            peak_pos = i;
            peak_set = live.clone();
        }
    }
    (peak, peak_pos, peak_set)
}

fn is_rematerializable_op(op: &Op, modified_banks: &BTreeSet<(MemBank, u16)>) -> bool {
    match op {
        Op::Mov(Operand::Imm(..)) | Op::Mov(Operand::Poked(..)) => true,
        Op::LoadDirect(MemRef::Fixed(addr))
            if matches!(addr.bank, MemBank::Bank5 | MemBank::Bank6)
                && !modified_banks.contains(&(addr.bank, addr.offset)) =>
        {
            true
        }
        _ => false,
    }
}

fn reduce_register_pressure(
    blk: &mut Block,
    live_in: &BTreeSet<u32>,
    live_out: &BTreeSet<u32>,
    cfg: &ExportConfig,
    scratch: &mut ScratchAllocator,
    next_val: &mut u32,
    next_inst: &mut u32,
) -> Result<SpillReport, ExportError> {
    let (initial_peak, _, initial_set) = measure_block_pressure(blk, live_in, live_out);
    if initial_peak <= cfg.max_live_regs {
        return Ok(SpillReport {
            block: blk.id.0,
            initial_peak_live: initial_peak,
            final_peak_live: initial_peak,
            events: Vec::new(),
        });
    }
    if !cfg.allow_spill {
        return Err(ExportError::RegisterPressureExceeded {
            block: blk.id,
            peak_live: initial_peak,
            live_set: initial_set.into_iter().collect(),
        });
    }

    let mut events = Vec::new();
    let mut spilled_slot: BTreeMap<u32, MemAddr> = BTreeMap::new();
    let max_iters = blk.insts.len().max(1) * 4;

    for _ in 0..max_iters {
        let (peak, peak_pos, peak_set) = measure_block_pressure(blk, live_in, live_out);
        if peak <= cfg.max_live_regs {
            return Ok(SpillReport {
                block: blk.id.0,
                initial_peak_live: initial_peak,
                final_peak_live: peak,
                events,
            });
        }

        // Collect modified (bank, offset) pairs to guard Stage A parameter rematerialization.
        let mut modified_banks = BTreeSet::new();
        for inst in &blk.insts {
            if let Op::StoreDirect { addr: MemRef::Fixed(a), .. } = &inst.op {
                modified_banks.insert((a.bank, a.offset));
            }
        }

        // Map each value to its defining index and its first use index strictly after `peak_pos`.
        let mut def_pos: BTreeMap<u32, usize> = BTreeMap::new();
        let mut next_use_after: BTreeMap<u32, usize> = BTreeMap::new();
        for (idx, inst) in blk.insts.iter().enumerate() {
            for &r in &inst.results {
                def_pos.insert(r.0, idx);
            }
            if idx > peak_pos {
                for v in inst_reads(inst) {
                    next_use_after.entry(v).or_insert(idx);
                }
            }
        }

        // Candidate victims: values in `peak_set` defined at or before `peak_pos` with a use strictly after `peak_pos`.
        let mut stage_a_cand: Option<(usize, u32, usize)> = None; // (next_use, val, def_idx)
        let mut stage_b_cand: Option<(usize, u32, usize)> = None; // (next_use, val, def_idx)

        for &v in &peak_set {
            let Some(&d_idx) = def_pos.get(&v) else { continue };
            let Some(&u_idx) = next_use_after.get(&v) else { continue };
            if d_idx >= peak_pos || u_idx <= peak_pos {
                continue;
            }
            let def_inst = &blk.insts[d_idx];
            if def_inst.pred.is_some() || def_inst.results.len() != 1 {
                continue;
            }
            if is_rematerializable_op(&def_inst.op, &modified_banks) {
                if stage_a_cand.map_or(true, |(best_u, _, _)| u_idx > best_u) {
                    stage_a_cand = Some((u_idx, v, d_idx));
                }
            } else if stage_b_cand.map_or(true, |(best_u, _, _)| u_idx > best_u) {
                stage_b_cand = Some((u_idx, v, d_idx));
            }
        }

        let at_inst_id = blk.insts[peak_pos].id.0;
        let live_vec: Vec<u32> = peak_set.iter().copied().collect();

        if let Some((u_idx, victim, d_idx)) = stage_a_cand {
            // Stage A: duplicate pure rematerializable op immediately before its distant use.
            let fresh_v = ValueId(*next_val);
            *next_val += 1;
            let fresh_i = InstId(*next_inst);
            *next_inst += 1;
            let remat_op = blk.insts[d_idx].op.clone();
            let origin = blk.insts[u_idx].origin;
            for inst in &mut blk.insts[u_idx..] {
                rewrite_inst_val(inst, victim, fresh_v.0);
            }
            blk.insts.insert(
                u_idx,
                Inst {
                    id: fresh_i,
                    results: vec![fresh_v],
                    pred: None,
                    op: remat_op,
                    origin,
                },
            );
            events.push(SpillEvent {
                value_id: victim,
                at_inst_id,
                peak_live_before: peak,
                live_set: live_vec,
                kind: SpillKind::Rematerialized,
            });
        } else if let Some((mut u_idx, victim, d_idx)) = stage_b_cand {
            // Stage B: Belady spill to a free scratch slot (insert store once after def, reload before distant use).
            let slot = match spilled_slot.get(&victim).copied() {
                Some(s) => s,
                None => {
                    let s = scratch.alloc().ok_or(ExportError::OutOfScratchSlots {
                        block: blk.id,
                        value_id: victim,
                    })?;
                    spilled_slot.insert(victim, s);
                    let store_i = InstId(*next_inst);
                    *next_inst += 1;
                    let origin = blk.insts[d_idx].origin;
                    blk.insts.insert(
                        d_idx + 1,
                        Inst {
                            id: store_i,
                            results: Vec::new(),
                            pred: None,
                            op: Op::StoreDirect {
                                addr: MemRef::Fixed(s),
                                val: Operand::Val(ValueId(victim)),
                            },
                            origin,
                        },
                    );
                    u_idx += 1;
                    s
                }
            };
            let fresh_v = ValueId(*next_val);
            *next_val += 1;
            let load_i = InstId(*next_inst);
            *next_inst += 1;
            let origin = blk.insts[u_idx].origin;
            for inst in &mut blk.insts[u_idx..] {
                rewrite_inst_val(inst, victim, fresh_v.0);
            }
            blk.insts.insert(
                u_idx,
                Inst {
                    id: load_i,
                    results: vec![fresh_v],
                    pred: None,
                    op: Op::LoadDirect(MemRef::Fixed(slot)),
                    origin,
                },
            );
            events.push(SpillEvent {
                value_id: victim,
                at_inst_id,
                peak_live_before: peak,
                live_set: live_vec,
                kind: SpillKind::Spilled { scratch_flat_addr: slot.to_flat() },
            });
        } else {
            return Err(ExportError::RegisterPressureExceeded {
                block: blk.id,
                peak_live: peak,
                live_set: live_vec,
            });
        }
    }

    let (final_peak, _, final_set) = measure_block_pressure(blk, live_in, live_out);
    if final_peak > cfg.max_live_regs {
        return Err(ExportError::RegisterPressureExceeded {
            block: blk.id,
            peak_live: final_peak,
            live_set: final_set.into_iter().collect(),
        });
    }
    Ok(SpillReport {
        block: blk.id.0,
        initial_peak_live: initial_peak,
        final_peak_live: final_peak,
        events,
    })
}

/// Sink pure `LoadDirect` instructions immediately before their first consumer whenever
/// no aliasing store intervenes. Single backward pass (O(N), guaranteed to terminate with
/// no ping-pong when two loads feed the same consumer).
fn sink_readonly_loads(blk: &mut Block, live_out: &BTreeSet<u32>) {
    let n = blk.insts.len();
    for i in (0..n).rev() {
        let Some(addr) = (match &blk.insts[i].op {
            Op::LoadDirect(MemRef::Fixed(a))
                if blk.insts[i].pred.is_none() && blk.insts[i].results.len() == 1 =>
            {
                Some(*a)
            }
            _ => None,
        }) else {
            continue;
        };
        let v = blk.insts[i].results[0].0;
        if live_out.contains(&v) {
            continue;
        }
        let Some(first_use) = ((i + 1)..n).find(|&j| inst_reads(&blk.insts[j]).contains(&v)) else {
            continue;
        };
        if first_use == i + 1 {
            continue;
        }
        let blocked = ((i + 1)..first_use).any(|j| match &blk.insts[j].op {
            Op::StoreDirect { addr: MemRef::Fixed(sa), .. } => *sa == addr,
            Op::StoreDirect { addr: MemRef::Sym { .. }, .. } => true,
            Op::StoreIndexed { bank, .. } | Op::StoreRegIndirect { bank, .. } => *bank == addr.bank,
            Op::TapRequest { .. } => addr.bank == MemBank::Bank2,
            Op::Opaque { .. } => true,
            _ => false,
        });
        if !blocked {
            let ld = blk.insts.remove(i);
            blk.insts.insert(first_use - 1, ld);
        }
    }
}

/// Remove dead pure `LoadDirect` / `Mov` instructions left behind after Stage A rematerialization.
fn prune_dead_pure_insts(blk: &mut Block, live_out: &BTreeSet<u32>) {
    let mut changed = true;
    while changed {
        changed = false;
        let mut used: BTreeSet<u32> = live_out.clone();
        for inst in &blk.insts {
            for v in inst_reads(inst) {
                used.insert(v);
            }
        }
        let before = blk.insts.len();
        blk.insts.retain(|inst| {
            if inst.pred.is_none() && inst.results.len() == 1 && !used.contains(&inst.results[0].0) {
                !matches!(inst.op, Op::LoadDirect(_) | Op::Mov(_))
            } else {
                true
            }
        });
        if blk.insts.len() < before {
            changed = true;
        }
    }
}
