#!/usr/bin/env python3
"""
Joint VLIW Class Scheduler + Register Allocator for the Roland BMC DSP.

Three-tier scheduling pipeline:
  Tier 1 (always on inside CP-SAT): ASAP/ALAP window pruning (`es[i]..ls[i]`)
    cutting boolean variables by 5-20x with zero loss of optimality.
  Tier 2 (< 10 ms): Fast critical-path list-scheduler + linear-scan register
    allocator (fallback for huge blocks & initial warm-start for eDSL blocks).
  Tier 3 (blocks > 100 ops): Rolling-Window CP-SAT (Large Neighborhood Search)
    with 50% overlapping ~50-op windows and pinned boundary registers.

Hardware / ISA invariants enforced:
  - Loads certified non-quarantined VLIW classes (`quarantine="off"`) from `isa.json`
  - Parallel read-before-write on r0..r7 via half-open NoOverlap intervals
  - RMW, fixed-reg (`movr7` / `divseed` even-X), adjacent-reg (`newton`/SFU)
  - Same-cycle `SetFlags` co-scheduling (`exact_delta == 0`)
  - Exact `cond` `C`-unit count: `max(#true_ops, #false_ops)` per `cc` per cycle
  - Exact slot-array byte reachability including `2 * (n_mac + n_jmp + n_ref)`
    and the byte-7 cap for non-`...r` MAC `C` coefficients
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import defaultdict, deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

try:
    from ortools.sat.python import cp_model
    HAS_ORTOOLS = True
except ImportError:
    cp_model = None
    HAS_ORTOOLS = False

UNITS = ("A", "B", "M", "T", "C")
NUM_REGS = 8
MAX_BODY_WORDS = 31
MAX_REF_SLOTS = 8
MAX_IMM_START_BYTE = 15


# =============================================================================
# 1. ISA Class Loader (Reads `isa.json` Directly, quarantine="off")
# =============================================================================

@dataclass(frozen=True)
class CertifiedClass:
    class_id: int
    class_hex: str
    layout: str
    caps: tuple[int, int, int, int, int]  # (A, B, M, T, C)
    unit_words: int
    allowed_body_lengths: tuple[int, ...]


def load_certified_classes(isa_path: Path) -> list[CertifiedClass]:
    doc = json.loads(isa_path.read_text(encoding="utf-8"))
    classes_raw: dict[str, Any] = doc["classes"]
    out: list[CertifiedClass] = []

    for key, entry in classes_raw.items():
        if key.startswith("$") or not isinstance(entry, dict):
            continue
        if entry.get("quarantine"):
            continue
        layout = entry.get("layout", "")
        status = entry.get("status", "unknown")
        by_len: dict[str, str] = entry.get("status_by_length", {})

        a_cnt = layout.count("A")
        b_cnt = layout.count("B")
        m_cnt = layout.count("M")
        n_cnt = layout.count("N")
        t_cnt = layout.count("T")
        c_cnt = layout.count("C")
        if m_cnt != n_cnt:
            continue

        unit_words = a_cnt + b_cnt + 2 * m_cnt + t_cnt + c_cnt
        has_cert = status in ("exact", "measured") or any(
            st in ("exact", "measured") for st in by_len.values()
        )
        if not has_cert:
            continue
        # Silicon-verified class-ROM law (168/168, `isa.synthesize_class`): the 5-bit length
        # nibble is orthogonal to the class ID, so any certified class supports `unit_words..31`.
        lens = [0] if layout == "" else list(range(unit_words, MAX_BODY_WORDS + 1))

        out.append(
            CertifiedClass(
                class_id=int(key, 16),
                class_hex=key,
                layout=layout,
                caps=(a_cnt, b_cnt, m_cnt, t_cnt, c_cnt),
                unit_words=unit_words,
                allowed_body_lengths=tuple(lens),
            )
        )

    out.sort(key=lambda c: (c.unit_words, c.class_id))
    return out


# =============================================================================
# 2. Scheduler Input Schema (Exported per Basic Block from Rust `sched_export.rs`)
# =============================================================================

@dataclass(frozen=True)
class Candidate:
    """One certified ISA encoding choice for an IR instruction."""
    mnemonic: str
    unit: str  # "A", "B", "M", "T", "C", or "NONE" (for Nop)
    uses_ref: bool = False
    imm_byte_sizes: tuple[int, ...] = ()
    latency: int = 0
    rmw_pairs: tuple[tuple[int, int], ...] = ()
    fixed_regs: tuple[tuple[int, tuple[int, ...]], ...] = ()
    adj_regs: tuple[tuple[int, int, int], ...] = ()


@dataclass(frozen=True)
class InstNode:
    inst_id: int
    inputs: tuple[int, ...]
    outputs: tuple[int, ...]
    candidates: tuple[Candidate, ...]
    cond_cc: int | None = None
    cond_negate: bool = False
    mem_bank: int | None = None
    mem_is_write: bool = False
    mul_units: int = 0
    origin_bundle: int | None = None
    origin_regs: dict[int, int] = field(default_factory=dict)


@dataclass(frozen=True)
class DepEdge:
    src_inst: int
    dst_inst: int
    min_delta: int = 1
    exact_delta: int | None = None


@dataclass
class BlockProblem:
    name: str
    num_values: int
    insts: list[InstNode]
    deps: list[DepEdge] = field(default_factory=list)
    live_in: list[int] = field(default_factory=list)
    live_out: list[int] = field(default_factory=list)
    pinned_regs: dict[int, int] = field(default_factory=dict)
    stock_cycles: int | None = None


def parse_block_problem(raw: dict[str, Any]) -> BlockProblem:
    insts = []
    for item in raw["insts"]:
        cands = tuple(
            Candidate(
                mnemonic=c["mnemonic"],
                unit=c["unit"],
                uses_ref=bool(c.get("uses_ref", False)),
                imm_byte_sizes=tuple(c.get("imm_byte_sizes", ())),
                latency=int(c.get("latency", 0)),
                rmw_pairs=tuple((p[0], p[1]) for p in c.get("rmw_pairs", ())),
                fixed_regs=tuple((f[0], tuple(f[1])) for f in c.get("fixed_regs", ())),
                adj_regs=tuple((a[0], a[1], a[2]) for a in c.get("adj_regs", ())),
            )
            for c in item["candidates"]
        )
        insts.append(
            InstNode(
                inst_id=int(item["inst_id"]),
                inputs=tuple(item.get("inputs", ())),
                outputs=tuple(item.get("outputs", ())),
                candidates=cands,
                cond_cc=item.get("cond_cc"),
                cond_negate=bool(item.get("cond_negate", False)),
                mem_bank=item.get("mem_bank"),
                mem_is_write=bool(item.get("mem_is_write", False)),
                mul_units=int(item.get("mul_units", 0)),
                origin_bundle=item.get("origin_bundle"),
                origin_regs={int(k): int(v) for k, v in item.get("origin_regs", {}).items()},
            )
        )
    deps = [
        DepEdge(
            src_inst=int(d["src_inst"]),
            dst_inst=int(d["dst_inst"]),
            min_delta=int(d.get("min_delta", 1)),
            exact_delta=d.get("exact_delta"),
        )
        for d in raw.get("deps", ())
    ]
    return BlockProblem(
        name=raw["name"],
        num_values=int(raw["num_values"]),
        insts=insts,
        deps=deps,
        live_in=[int(v) for v in raw.get("live_in", ())],
        live_out=[int(v) for v in raw.get("live_out", ())],
        pinned_regs={int(k): int(v) for k, v in raw.get("pinned_regs", {}).items()},
        stock_cycles=raw.get("stock_cycles"),
    )


def _cand_is_non_r_mac_c(cand: Candidate) -> bool:
    """True if this MAC candidate carries an immediate C coefficient that must start at byte <= 7."""
    return (
        cand.unit == "M"
        and not cand.mnemonic.endswith("r")
        and "c" in cand.mnemonic
        and bool(cand.imm_byte_sizes)
    )


# =============================================================================
# 3. ASAP / ALAP Bounds (Tier 1 Window Pruning)
# =============================================================================

def compute_asap_alap(
    prob: BlockProblem,
    horizon: int,
) -> tuple[list[int], list[int]]:
    """
    Compute exact earliest (`es[i]`) and latest (`ls[i]`) cycle bounds for every
    instruction `i` via Bellman-Ford / fixed-point propagation over SSA RAW edges
    and `prob.deps` (including `exact_delta == 0` co-scheduling edges).
    """
    n = len(prob.insts)
    id_to_idx = {inst.inst_id: idx for idx, inst in enumerate(prob.insts)}
    val_def: dict[int, int] = {}
    for i, inst in enumerate(prob.insts):
        for v in inst.outputs:
            val_def[v] = i

    # Directed constraints: cycle[dst] >= cycle[src] + delta
    edges: list[tuple[int, int, int]] = []
    for i, inst in enumerate(prob.insts):
        min_lat = min(c.latency for c in inst.candidates)
        for v in inst.inputs:
            if v in val_def:
                d = val_def[v]
                d_min_lat = min(c.latency for c in prob.insts[d].candidates)
                edges.append((d, i, 1 + d_min_lat))
    for dep in prob.deps:
        s = id_to_idx[dep.src_inst]
        d = id_to_idx[dep.dst_inst]
        if dep.exact_delta is not None:
            edges.append((s, d, dep.exact_delta))
            edges.append((d, s, -dep.exact_delta))
        else:
            edges.append((s, d, dep.min_delta))

    es = [0] * n
    ls = [horizon - 1] * n
    for _ in range(n + 2):
        changed = False
        for s, d, w in edges:
            if es[d] < es[s] + w:
                es[d] = es[s] + w
                changed = True
            if ls[s] > ls[d] - w:
                ls[s] = ls[d] - w
                changed = True
        if not changed:
            break

    # Clamp defensively in case horizon is tight; CP-SAT will report INFEASIBLE if es > ls.
    es = [max(0, e) for e in es]
    ls = [min(horizon - 1, l) for l in ls]
    return es, ls


# =============================================================================
# 4. Tier 2: Fast Heuristic List-Scheduler + Linear-Scan Register Allocator
# =============================================================================

def _find_class_for_bundle(
    classes: list[CertifiedClass],
    unit_counts: list[int],
    n_mac: int,
    n_jmp: int,
    n_ref: int,
    imm_bytes: int,
    max_imm: int,
    n_non_r_mac_c: int,
) -> tuple[CertifiedClass, int] | None:
    slot_words = n_mac + n_jmp + n_ref
    if imm_bytes > 0 and (2 * slot_words + imm_bytes - max_imm > MAX_IMM_START_BYTE):
        return None
    if n_non_r_mac_c > 1 or (n_non_r_mac_c == 1 and 2 * slot_words > 7):
        return None
    imm_words = (imm_bytes + 1) // 2
    for cls in classes:
        if all(unit_counts[u] == cls.caps[u] for u in range(5)):
            blen = cls.unit_words + n_ref + n_jmp + imm_words
            if blen in cls.allowed_body_lengths:
                return cls, blen
    return None


def list_schedule_block(
    prob: BlockProblem,
    classes: list[CertifiedClass],
) -> dict[str, Any]:
    """
    Fast (< 10 ms) critical-path list scheduler + furthest-next-use register
    allocator. Produces a valid schedule JSON usable standalone (`--mode list`)
    or as the warm-start / initial solution for Tier 3 rolling-window CP-SAT.
    """
    n = len(prob.insts)
    if n == 0:
        return {"name": prob.name, "status": "FEASIBLE", "cycles": 0, "total_words": 0, "bundles": [], "value_regs": {}}

    id_to_idx = {inst.inst_id: idx for idx, inst in enumerate(prob.insts)}
    val_def: dict[int, int] = {}
    val_uses: dict[int, list[int]] = defaultdict(list)
    for i, inst in enumerate(prob.insts):
        for v in inst.outputs:
            val_def[v] = i
        for v in inst.inputs:
            val_uses[v].append(i)

    # Pick default candidate preferring non-RMW (avoids unnecessary linear-scan RMW clashes),
    # then lowest latency and smallest immediate footprint.
    chosen_cand = [
        min(
            range(len(inst.candidates)),
            key=lambda k: (
                len(inst.candidates[k].rmw_pairs),
                inst.candidates[k].latency,
                sum(inst.candidates[k].imm_byte_sizes),
            ),
        )
        for inst in prob.insts
    ]

    # Build dependency graph (grouping exact_delta==0 co-scheduled ops, e.g. Cmp + SetFlags).
    preds: list[list[tuple[int, int]]] = [[] for _ in range(n)]
    succs: list[list[tuple[int, int]]] = [[] for _ in range(n)]
    same_cycle_group: dict[int, list[int]] = defaultdict(list)
    same_cycle_rep: dict[int, int] = {}

    for i, inst in enumerate(prob.insts):
        for v in inst.inputs:
            if v in val_def:
                d = val_def[v]
                lat = 1 + prob.insts[d].candidates[chosen_cand[d]].latency
                preds[i].append((d, lat))
                succs[d].append((i, lat))

    for dep in prob.deps:
        s = id_to_idx[dep.src_inst]
        d = id_to_idx[dep.dst_inst]
        if dep.exact_delta == 0:
            same_cycle_group[s].append(d)
            same_cycle_rep[d] = s
        else:
            delta = dep.exact_delta if dep.exact_delta is not None else dep.min_delta
            preds[d].append((s, delta))
            succs[s].append((d, delta))

    # Critical-path backward height for priority ordering.
    height = [0] * n
    for _ in range(n):
        changed = False
        for u in range(n):
            for v, w in succs[u]:
                if height[u] < height[v] + w:
                    height[u] = height[v] + w
                    changed = True
        if not changed:
            break

    # Register-pressure-aware greedy cycle-by-cycle packing.
    # Track remaining unscheduled uses per value so we never blow past `NUM_REGS` live regs.
    rem_uses: dict[int, int] = defaultdict(int)
    for v in prob.live_out:
        rem_uses[v] += 1
    for i, inst in enumerate(prob.insts):
        for v in set(inst.inputs):
            rem_uses[v] += 1
    live_vals: set[int] = set(prob.live_in)

    def _delta_live(group_members: list[int], cur_live: set[int], cur_rem: dict[int, int]) -> tuple[int, int]:
        """Return (peak_live_after_outputs, net_delta) if `group_members` issue this cycle."""
        freed = 0
        seen_in: set[int] = set()
        for m in group_members:
            for v in set(prob.insts[m].inputs):
                if v in cur_live and v not in seen_in and cur_rem[v] <= 1:
                    freed += 1
                    seen_in.add(v)
        added = sum(len(prob.insts[m].outputs) for m in group_members)
        # Read-before-write: outputs can reuse registers freed by last-use inputs in the same cycle!
        after = len(cur_live) - freed + added
        return after, added - freed

    sched_cycle: list[int] = [-1] * n
    unscheduled = {i for i in range(n) if i not in same_cycle_rep}
    t = 0
    bundles_ops: list[tuple[CertifiedClass, int, list[int]]] = []

    while unscheduled:
        ready = []
        for i in unscheduled:
            group_members = [i] + same_cycle_group.get(i, [])
            ok = True
            for m in group_members:
                for p, w in preds[m]:
                    if p in group_members:
                        continue
                    if sched_cycle[p] < 0 or sched_cycle[p] + w > t:
                        ok = False
                        break
                if not ok:
                    break
            if ok:
                ready.append(i)

        # When register pressure is high, prioritize ops that free registers; otherwise critical path.
        if len(live_vals) >= NUM_REGS - 2:
            ready.sort(key=lambda i: (_delta_live([i] + same_cycle_group.get(i, []), live_vals, rem_uses)[1], -height[i], i))
        else:
            ready.sort(key=lambda i: (-height[i], i))

        cur_ops: list[int] = []
        cur_cls: CertifiedClass | None = None
        cur_blen = 0
        sim_live = set(live_vals)
        sim_rem = dict(rem_uses)

        for i in ready:
            group_members = [i] + same_cycle_group.get(i, [])
            after_live, net = _delta_live(group_members, sim_live, sim_rem)
            if after_live > NUM_REGS and cur_ops:
                continue
            if after_live > NUM_REGS and net > 0:
                continue

            trial_ops = cur_ops + group_members
            unit_counts = [0, 0, 0, 0, 0]
            n_mac = n_jmp = n_ref = imm_bytes = max_imm = 0
            n_non_r_mac_c = 0
            cc_true: dict[int, int] = defaultdict(int)
            cc_false: dict[int, int] = defaultdict(int)
            bank_ports: dict[tuple[int, bool], int] = defaultdict(int)

            for m in trial_ops:
                cand = prob.insts[m].candidates[chosen_cand[m]]
                if cand.unit in UNITS:
                    unit_counts[UNITS.index(cand.unit)] += 1
                if cand.unit == "M":
                    n_mac += 1
                if cand.mnemonic == "jmp":
                    n_jmp += 1
                if cand.uses_ref:
                    n_ref += 1
                if cand.imm_byte_sizes:
                    imm_bytes += sum(cand.imm_byte_sizes)
                    max_imm = max(max_imm, max(cand.imm_byte_sizes))
                if _cand_is_non_r_mac_c(cand):
                    n_non_r_mac_c += 1
                if prob.insts[m].mem_bank is not None:
                    bank_ports[(prob.insts[m].mem_bank, prob.insts[m].mem_is_write)] += 1
                cc = prob.insts[m].cond_cc
                if cc is not None:
                    if prob.insts[m].cond_negate:
                        cc_true[cc] += 1
                    else:
                        cc_false[cc] += 1

            for cc in set(cc_true) | set(cc_false):
                unit_counts[4] += max(cc_true[cc], cc_false[cc])

            total_mul = sum(prob.insts[m].mul_units for m in trial_ops)
            port_ok = all(
                cnt <= (1 if bank == 5 and not is_wr else 2)
                for (bank, is_wr), cnt in bank_ports.items()
            )
            if total_mul > 2 or not port_ok:
                fit = None
            else:
                fit = _find_class_for_bundle(
                    classes, unit_counts, n_mac, n_jmp, n_ref, imm_bytes, max_imm, n_non_r_mac_c
                )
            if fit is not None:
                cur_ops = trial_ops
                cur_cls, cur_blen = fit
                for m in group_members:
                    for v in set(prob.insts[m].inputs):
                        sim_rem[v] = sim_rem.get(v, 0) - 1
                        if sim_rem[v] <= 0:
                            sim_live.discard(v)
                    for v in prob.insts[m].outputs:
                        if sim_rem.get(v, 0) > 0:
                            sim_live.add(v)

        if not cur_ops:
            if ready:
                # Greedy pressure gating deadlocked; fall back immediately to guaranteed-feasible in-order schedule.
                return _inorder_schedule_block(prob, classes, chosen_cand, preds, same_cycle_group, same_cycle_rep)
            noop_cls = next((c for c in classes if c.unit_words == 0 and 0 in c.allowed_body_lengths), classes[0])
            bundles_ops.append((noop_cls, noop_cls.allowed_body_lengths[0], []))
        else:
            live_vals = sim_live
            rem_uses = sim_rem
            for m in cur_ops:
                sched_cycle[m] = t
                unscheduled.discard(m)
            assert cur_cls is not None
            bundles_ops.append((cur_cls, cur_blen, cur_ops))
        t += 1
        if t > n * 4 + 32:
            return _inorder_schedule_block(prob, classes, chosen_cand, preds, same_cycle_group, same_cycle_rep)

    # Linear-scan register allocation with read-before-write & RMW/fixed/adj affinity.
    solved_regs = _linear_scan_regalloc(prob, chosen_cand, sched_cycle, len(bundles_ops))
    if solved_regs is not None:
        return _build_schedule_output(prob, bundles_ops, chosen_cand, solved_regs, "FEASIBLE")

    # Guaranteed-feasible fallback: in-order sequential packing (preserves `sched_export.rs`'s
    # verified `peak_live <= 8` IR order so `_linear_scan_regalloc` always succeeds; Tier 3
    # Rolling-Window CP-SAT then compacts it).
    return _inorder_schedule_block(prob, classes, chosen_cand, preds, same_cycle_group, same_cycle_rep)


def _inorder_schedule_block(
    prob: BlockProblem,
    classes: list[CertifiedClass],
    chosen_cand: list[int],
    preds: list[list[tuple[int, int]]],
    same_cycle_group: dict[int, list[int]],
    same_cycle_rep: dict[int, int],
) -> dict[str, Any]:
    """
    In-order greedy VLIW packer: packs consecutive independent IR ops into the same
    bundle whenever dependencies and exact certified classes allow, without reordering
    ops across each other (so `sched_export.rs`'s `peak_live <= 8` guarantee holds).
    """
    n = len(prob.insts)

    def _pack_pass(max_bundle_ops: int, lookahead: int, reg_budget: int = 8) -> dict[str, Any] | None:
        sched_cycle: list[int] = [-1] * n
        bundles_ops: list[tuple[CertifiedClass, int, list[int]]] = []
        unscheduled = [i for i in range(n) if i not in same_cycle_rep]
        unsched_set = set(unscheduled)

        # Track live values so greedy packing never exceeds `reg_budget` and causes
        # `_linear_scan_regalloc` to reject the whole schedule.
        rem_uses: dict[int, int] = defaultdict(int)
        for inst in prob.insts:
            for v in set(inst.inputs):
                rem_uses[v] += 1
        for v in prob.live_out:
            rem_uses[v] += 1
        live_vals: set[int] = {v for v in prob.live_in if rem_uses.get(v, 0) > 0}

        t = 0
        while unscheduled:
            # Anchor at the earliest unscheduled op in IR order to keep live ranges tight,
            # then scan up to `lookahead` unscheduled ops ahead to pair independent lanes (A/B).
            window = unscheduled[:lookahead]

            ready_in_win: list[int] = []
            for cand_i in window:
                grp = [cand_i] + same_cycle_group.get(cand_i, [])
                ok = True
                for m in grp:
                    for p, w in preds[m]:
                        if p in grp:
                            continue
                        if sched_cycle[p] < 0 or sched_cycle[p] + w > t:
                            ok = False
                            break
                    if not ok:
                        break
                if ok:
                    ready_in_win.append(cand_i)

            if not ready_in_win:
                noop_cls = next((c for c in classes if c.unit_words == 0 and 0 in c.allowed_body_lengths), classes[0])
                bundles_ops.append((noop_cls, noop_cls.allowed_body_lengths[0], []))
                t += 1
                if t > n * 4 + 32:
                    return None
                continue

            # Prefer ops that reduce/preserve live-register count before ops that increase it,
            # while keeping earlier IR ops first on ties.
            def _net_delta(ci: int) -> int:
                grp = [ci] + same_cycle_group.get(ci, [])
                freed = sum(
                    1
                    for m in grp
                    for v in set(prob.insts[m].inputs)
                    if rem_uses.get(v, 0) == 1
                )
                added = sum(
                    1
                    for m in grp
                    for v in prob.insts[m].outputs
                    if rem_uses.get(v, 0) > 0
                )
                return added - freed

            if len(ready_in_win) > 1:
                ready_in_win.sort(key=lambda ci: (0 if _net_delta(ci) <= 0 else 1, ci))

            cur_ops: list[int] = []
            cur_cls: CertifiedClass | None = None
            cur_blen = 0
            picked: list[int] = []
            sim_live = set(live_vals)
            sim_rem = dict(rem_uses)

            for cand_i in ready_in_win:
                if len(cur_ops) >= max_bundle_ops:
                    break
                grp = [cand_i] + same_cycle_group.get(cand_i, [])
                cand_live = set(sim_live)
                cand_rem = dict(sim_rem)
                for m in grp:
                    for v in set(prob.insts[m].inputs):
                        cand_rem[v] = cand_rem.get(v, 0) - 1
                        if cand_rem[v] <= 0:
                            cand_live.discard(v)
                    for v in prob.insts[m].outputs:
                        if cand_rem.get(v, 0) > 0:
                            cand_live.add(v)
                if cur_ops and len(cand_live) > reg_budget:
                    continue

                trial_ops = cur_ops + grp
                unit_counts = [0, 0, 0, 0, 0]
                n_mac = n_jmp = n_ref = imm_bytes = max_imm = n_non_r_mac_c = 0
                cc_true: dict[int, int] = defaultdict(int)
                cc_false: dict[int, int] = defaultdict(int)
                bank_ports: dict[tuple[int, bool], int] = defaultdict(int)
                for m in trial_ops:
                    cand = prob.insts[m].candidates[chosen_cand[m]]
                    if cand.unit in UNITS:
                        unit_counts[UNITS.index(cand.unit)] += 1
                    if cand.unit == "M":
                        n_mac += 1
                    if cand.mnemonic == "jmp":
                        n_jmp += 1
                    if cand.uses_ref:
                        n_ref += 1
                    if cand.imm_byte_sizes:
                        imm_bytes += sum(cand.imm_byte_sizes)
                        max_imm = max(max_imm, max(cand.imm_byte_sizes))
                    if _cand_is_non_r_mac_c(cand):
                        n_non_r_mac_c += 1
                    if prob.insts[m].mem_bank is not None:
                        bank_ports[(prob.insts[m].mem_bank, prob.insts[m].mem_is_write)] += 1
                    cc = prob.insts[m].cond_cc
                    if cc is not None:
                        if prob.insts[m].cond_negate:
                            cc_true[cc] += 1
                        else:
                            cc_false[cc] += 1
                for cc in set(cc_true) | set(cc_false):
                    unit_counts[4] += max(cc_true[cc], cc_false[cc])

                total_mul = sum(prob.insts[m].mul_units for m in trial_ops)
                port_ok = all(
                    cnt <= (1 if bank == 5 and not is_wr else 2)
                    for (bank, is_wr), cnt in bank_ports.items()
                )
                if total_mul > 2 or not port_ok:
                    fit = None
                else:
                    fit = _find_class_for_bundle(
                        classes, unit_counts, n_mac, n_jmp, n_ref, imm_bytes, max_imm, n_non_r_mac_c
                    )
                if fit is not None:
                    cur_ops = trial_ops
                    cur_cls, cur_blen = fit
                    picked.append(cand_i)
                    sim_live = cand_live
                    sim_rem = cand_rem

            if cur_cls is None:
                return None
            live_vals = sim_live
            rem_uses = sim_rem
            for m in cur_ops:
                sched_cycle[m] = t
            for p_i in picked:
                unsched_set.discard(p_i)
            unscheduled = [i for i in unscheduled if i in unsched_set]
            bundles_ops.append((cur_cls, cur_blen, cur_ops))
            t += 1

        solved_regs = _linear_scan_regalloc(prob, chosen_cand, sched_cycle, len(bundles_ops))
        if solved_regs is None:
            return None
        return _build_schedule_output(prob, bundles_ops, chosen_cand, solved_regs, "FEASIBLE")

    # Try bounded-lookahead VLIW packing (pairs stereo A/B lanes) before falling back to tighter bounds.
    for cap, la, bud in ((8, 24, 8), (8, 16, 8), (8, 16, 7), (6, 12, 8), (4, 8, 8), (4, 1, 8), (2, 1, 8), (1, 1, 8)):
        res = _pack_pass(cap, la, bud)
        if res is not None:
            return res
    return {"name": prob.name, "status": "INFEASIBLE", "cycles": None, "bundles": []}


def _linear_scan_regalloc(
    prob: BlockProblem,
    chosen_cand: list[int],
    sched_cycle: list[int],
    total_cycles: int,
) -> dict[int, int] | None:
    """Assign r0..r7 respecting half-open [def, last_use) intervals, pins, RMW, fixed, and adj constraints."""
    live_in_set = set(prob.live_in)
    live_out_set = set(prob.live_out)
    val_def: dict[int, int] = {}
    val_last_use: dict[int, int] = {}
    for i, inst in enumerate(prob.insts):
        c = sched_cycle[i]
        for v in inst.outputs:
            val_def[v] = c
            val_last_use.setdefault(v, c + 1 + inst.candidates[chosen_cand[i]].latency)
        for v in inst.inputs:
            val_last_use[v] = max(val_last_use.get(v, 0), c)

    active_vals = sorted(live_in_set | live_out_set | set(val_def.keys()) | set(val_last_use.keys()))
    intervals: dict[int, tuple[int, int]] = {}
    for v in active_vals:
        s = -1 if v in live_in_set else val_def[v]
        e = total_cycles if v in live_out_set else max(s + 1, val_last_use.get(v, s + 1))
        intervals[v] = (s, e)

    # Collect RMW & fixed-reg hints.
    rmw_from: dict[int, int] = {}
    fixed_allowed: dict[int, set[int]] = {}
    for i, inst in enumerate(prob.insts):
        cand = inst.candidates[chosen_cand[i]]
        for in_v, out_v in cand.rmw_pairs:
            rmw_from[out_v] = in_v
        for v, allowed in cand.fixed_regs:
            fixed_allowed[v] = fixed_allowed.get(v, set(range(NUM_REGS))) & set(allowed)

    reg_of: dict[int, int] = {}
    reg_intervals: list[list[tuple[int, int]]] = [[] for _ in range(NUM_REGS)]

    def overlaps(r: int, s: int, e: int) -> bool:
        return any(not (e <= os or oe <= s) for os, oe in reg_intervals[r])

    # Assign pinned values first, then chronological by interval start.
    order = sorted(active_vals, key=lambda v: (0 if v in prob.pinned_regs else 1, intervals[v][0], v))
    for v in order:
        s, e = intervals[v]
        if v in prob.pinned_regs:
            r = prob.pinned_regs[v]
            if overlaps(r, s, e):
                return None
            reg_of[v] = r
            reg_intervals[r].append((s, e))
            continue

        allowed = sorted(fixed_allowed.get(v, set(range(NUM_REGS))))
        # Prefer RMW partner register if already assigned.
        if v in rmw_from and rmw_from[v] in reg_of:
            pref = reg_of[rmw_from[v]]
            if pref in allowed and not overlaps(pref, s, e):
                reg_of[v] = pref
                reg_intervals[pref].append((s, e))
                continue
            return None

        chosen = None
        for r in allowed:
            if not overlaps(r, s, e):
                chosen = r
                break
        if chosen is None:
            return None
        reg_of[v] = chosen
        reg_intervals[chosen].append((s, e))

    return reg_of


# =============================================================================
# 5. Tier 1 CP-SAT Joint Scheduler + Register Allocator (with ASAP/ALAP Pruning)
# =============================================================================

def schedule_block_cpsat(
    prob: BlockProblem,
    classes: list[CertifiedClass],
    time_limit_s: float = 10.0,
    num_workers: int = 8,
    max_cycles: int | None = None,
    strict_no_regression: bool = True,
    warm_start: tuple[dict[int, int], dict[int, int]] | None = None,
) -> dict[str, Any]:
    if not HAS_ORTOOLS:
        raise RuntimeError("ortools is not installed; run with --mode list or install ortools")

    n_insts = len(prob.insts)
    if n_insts == 0:
        return {"name": prob.name, "status": "OPTIMAL", "cycles": 0, "total_words": 0, "bundles": [], "value_regs": {}}

    id_to_idx = {inst.inst_id: idx for idx, inst in enumerate(prob.insts)}

    # Horizon: cap at stock_cycles or warm_start cycles when available, else Tier 2 list-schedule bound.
    ls_fallback: dict[str, Any] | None = None
    if max_cycles is not None:
        horizon = max_cycles
    elif strict_no_regression and prob.stock_cycles is not None:
        horizon = prob.stock_cycles
    elif warm_start is not None:
        horizon = max(warm_start[0].values(), default=0) + 1
    else:
        ls_res = list_schedule_block(prob, classes)
        if ls_res["status"] in ("OPTIMAL", "FEASIBLE") and ls_res["cycles"]:
            ls_fallback = ls_res
            horizon = ls_res["cycles"]
            ws_cycles = {}
            for b in ls_res["bundles"]:
                for o in b["ops"]:
                    ws_cycles[o["inst_id"]] = b["cycle"]
            warm_start = (ws_cycles, ls_res["value_regs"])
        else:
            horizon = sum(1 + max(c.latency for c in inst.candidates) for inst in prob.insts)

    # Tier 1: ASAP/ALAP window pruning.
    es, ls = compute_asap_alap(prob, horizon)
    if any(es[i] > ls[i] for i in range(n_insts)):
        return {"name": prob.name, "status": "INFEASIBLE", "cycles": None, "bundles": []}

    model = cp_model.CpModel()

    # --- A. Pruned Instruction Cycle & Candidate Selection Variables ---
    cycle = [model.NewIntVar(es[i], ls[i], f"c_{i}") for i in range(n_insts)]
    exec_at: list[dict[int, cp_model.IntVar]] = []
    for i in range(n_insts):
        row = {t: model.NewBoolVar(f"at_{i}_{t}") for t in range(es[i], ls[i] + 1)}
        model.AddExactlyOne(list(row.values()))
        model.Add(cycle[i] == sum(t * var for t, var in row.items()))
        exec_at.append(row)

    active_cand: list[list[cp_model.IntVar]] = []
    exec_cand: list[list[dict[int, cp_model.IntVar]]] = []
    inst_latency: list[cp_model.IntVar] = []

    for i, inst in enumerate(prob.insts):
        k_cnt = len(inst.candidates)
        if k_cnt == 1:
            one = model.NewConstant(1)
            active_cand.append([one])
            exec_cand.append([exec_at[i]])
            inst_latency.append(model.NewConstant(inst.candidates[0].latency))
        else:
            ac = [model.NewBoolVar(f"cand_{i}_{k}") for k in range(k_cnt)]
            model.AddExactlyOne(ac)
            active_cand.append(ac)
            ec = [
                {t: model.NewBoolVar(f"ec_{i}_{k}_{t}") for t in range(es[i], ls[i] + 1)}
                for k in range(k_cnt)
            ]
            for t in range(es[i], ls[i] + 1):
                model.Add(sum(ec[k][t] for k in range(k_cnt)) == exec_at[i][t])
            for k in range(k_cnt):
                model.Add(sum(ec[k][t] for t in range(es[i], ls[i] + 1)) == ac[k])
            exec_cand.append(ec)

            max_lat = max(c.latency for c in inst.candidates)
            if max_lat == 0:
                inst_latency.append(model.NewConstant(0))
            else:
                lat = model.NewIntVar(0, max_lat, f"lat_{i}")
                model.Add(lat == sum(c.latency * ac[k] for k, c in enumerate(inst.candidates)))
                inst_latency.append(lat)

    makespan = model.NewIntVar(1, horizon, "makespan")
    for i in range(n_insts):
        model.Add(makespan >= cycle[i] + 1)

    # --- B. SSA RAW & Effect/Memory Dependencies ---
    val_def_inst: dict[int, int] = {}
    val_uses: dict[int, list[int]] = defaultdict(list)
    for i, inst in enumerate(prob.insts):
        for v in inst.outputs:
            val_def_inst[v] = i
        for v in inst.inputs:
            val_uses[v].append(i)

    for v, uses in val_uses.items():
        if v in val_def_inst:
            d = val_def_inst[v]
            for u in uses:
                model.Add(cycle[u] >= cycle[d] + 1 + inst_latency[d])

    for edge in prob.deps:
        s = id_to_idx[edge.src_inst]
        d = id_to_idx[edge.dst_inst]
        if edge.exact_delta is not None:
            model.Add(cycle[d] == cycle[s] + edge.exact_delta)
        else:
            model.Add(cycle[d] >= cycle[s] + edge.min_delta)

    # --- C. Register Allocation via Half-Open NoOverlap Intervals ---
    live_in_set = set(prob.live_in)
    live_out_set = set(prob.live_out)
    active_vals = sorted(live_in_set | live_out_set | set(val_def_inst.keys()) | set(val_uses.keys()))

    reg_var: dict[int, cp_model.IntVar] = {}
    is_reg: dict[int, list[cp_model.IntVar]] = {}
    intervals_by_reg: list[list[cp_model.IntervalVar]] = [[] for _ in range(NUM_REGS)]

    for v in active_vals:
        rv = model.NewIntVar(0, NUM_REGS - 1, f"r_{v}")
        ir = [model.NewBoolVar(f"ir_{v}_{r}") for r in range(NUM_REGS)]
        model.AddExactlyOne(ir)
        model.Add(rv == sum(r * ir[r] for r in range(NUM_REGS)))
        reg_var[v] = rv
        is_reg[v] = ir

        if v in prob.pinned_regs:
            model.Add(rv == prob.pinned_regs[v])

        if v in live_in_set:
            start_v = model.NewConstant(-1)
        else:
            d = val_def_inst[v]
            start_v = cycle[d]

        if v in live_out_set:
            end_v = makespan
        else:
            end_v = model.NewIntVar(0, horizon, f"end_{v}")
            if v in live_in_set:
                model.Add(end_v >= 0)
            else:
                d = val_def_inst[v]
                model.Add(end_v >= cycle[d] + 1 + inst_latency[d])
            for u in val_uses.get(v, ()):
                model.Add(end_v >= cycle[u])

        size_v = model.NewIntVar(1, horizon + 1, f"sz_{v}")
        model.Add(start_v + size_v == end_v)

        for r in range(NUM_REGS):
            iv = model.NewOptionalIntervalVar(start_v, size_v, end_v, ir[r], f"iv_{v}_{r}")
            intervals_by_reg[r].append(iv)

    for r in range(NUM_REGS):
        if intervals_by_reg[r]:
            model.AddNoOverlap(intervals_by_reg[r])

    for i, inst in enumerate(prob.insts):
        multi = len(inst.candidates) > 1
        for k, cand in enumerate(inst.candidates):
            gate = [active_cand[i][k]] if multi else []
            for in_v, out_v in cand.rmw_pairs:
                c = model.Add(reg_var[out_v] == reg_var[in_v])
                if gate:
                    c.OnlyEnforceIf(gate)
            for v, allowed in cand.fixed_regs:
                if len(allowed) == 1:
                    c = model.Add(reg_var[v] == allowed[0])
                    if gate:
                        c.OnlyEnforceIf(gate)
                else:
                    c = model.Add(sum(is_reg[v][r] for r in allowed) == 1)
                    if gate:
                        c.OnlyEnforceIf(gate)
            for base_v, other_v, offset in cand.adj_regs:
                wrap = model.NewBoolVar(f"wrap_{i}_{k}_{base_v}_{other_v}")
                c = model.Add(reg_var[other_v] - reg_var[base_v] + NUM_REGS * wrap == offset)
                if gate:
                    c.OnlyEnforceIf(gate)

    # --- D. Per-Cycle VLIW Class Selection, Exact `cond` C-Units & Slot Packing ---
    num_classes = len(classes)
    class_cap_table: list[tuple[int, int, int, int, int, int, int]] = [(0, 0, 0, 0, 0, 0, 0)]
    class_len_table: list[tuple[int, int]] = [(0, 0)]
    for idx, cls in enumerate(classes, start=1):
        class_cap_table.append((idx, *cls.caps, cls.unit_words))
        for blen in cls.allowed_body_lengths:
            class_len_table.append((idx, blen))

    # Group predicated ops by (cc, polarity) so each `cond` word gates <= 1 true + <= 1 false op.
    insts_by_cc_true: dict[int, list[int]] = defaultdict(list)
    insts_by_cc_false: dict[int, list[int]] = defaultdict(list)
    for i, inst in enumerate(prob.insts):
        if inst.cond_cc is not None:
            if inst.cond_negate:
                insts_by_cc_true[inst.cond_cc].append(i)
            else:
                insts_by_cc_false[inst.cond_cc].append(i)
    all_ccs = sorted(set(insts_by_cc_true) | set(insts_by_cc_false))

    # Hardware per-bank transfer port law:
    # Banks 0/1/3/6 support <= 2 reads and <= 2 writes per cycle; Bank 5 (DPC) supports <= 1 read.
    insts_by_bank_rw: dict[tuple[int, bool], list[int]] = defaultdict(list)
    for i, inst in enumerate(prob.insts):
        if inst.mem_bank is not None:
            insts_by_bank_rw[(inst.mem_bank, inst.mem_is_write)].append(i)
    active_bank_rws = [
        (key, 1 if key == (5, False) else 2, idxs)
        for key, idxs in insts_by_bank_rw.items()
        if len(idxs) > (1 if key == (5, False) else 2)
    ]

    # Silicon-verified 2-multiplier hardware budget: 2-product MACs (`mac_p1w*`/`mac_p1p2*`,
    # `mul_units = 2`) consume both multipliers and cannot co-issue with `mul`/`mad`/`ymacd`/`mac_p1`
    # (`mul_units = 1`). Total `sum(mul_units) <= 2` per cycle.
    mul_insts: list[tuple[int, int]] = [
        (i, inst.mul_units) for i, inst in enumerate(prob.insts) if inst.mul_units > 0
    ]

    ref_cands: list[tuple[int, int]] = []
    jmp_cands: list[tuple[int, int]] = []
    non_r_mac_c_cands: list[tuple[int, int]] = []
    imm_cands: list[tuple[int, int, int, int]] = []
    unit_cands: dict[str, list[tuple[int, int]]] = {u: [] for u in UNITS}

    for i, inst in enumerate(prob.insts):
        for k, cand in enumerate(inst.candidates):
            if cand.unit in unit_cands:
                unit_cands[cand.unit].append((i, k))
            if cand.uses_ref:
                ref_cands.append((i, k))
            if cand.mnemonic == "jmp":
                jmp_cands.append((i, k))
            if _cand_is_non_r_mac_c(cand):
                non_r_mac_c_cands.append((i, k))
            if cand.imm_byte_sizes:
                imm_cands.append((i, k, sum(cand.imm_byte_sizes), max(cand.imm_byte_sizes)))

    class_var: list[cp_model.IntVar] = []
    body_len_var: list[cp_model.IntVar] = []
    total_words_terms: list[cp_model.LinearExpr] = []

    for t in range(horizon):
        active_t = model.NewBoolVar(f"act_{t}")
        model.Add(t < makespan).OnlyEnforceIf(active_t)
        model.Add(t >= makespan).OnlyEnforceIf(active_t.Not())

        cls_t = model.NewIntVar(0, num_classes, f"cls_{t}")
        model.Add(cls_t >= 1).OnlyEnforceIf(active_t)
        model.Add(cls_t == 0).OnlyEnforceIf(active_t.Not())
        class_var.append(cls_t)

        caps_t = [model.NewIntVar(0, 6, f"cap_{u}_{t}") for u in UNITS]
        uwords_t = model.NewIntVar(0, MAX_BODY_WORDS, f"uw_{t}")
        blen_t = model.NewIntVar(0, MAX_BODY_WORDS, f"bl_{t}")
        body_len_var.append(blen_t)

        model.AddAllowedAssignments([cls_t, *caps_t, uwords_t], class_cap_table)
        model.AddAllowedAssignments([cls_t, blen_t], class_len_table)

        for u_idx, u in enumerate(("A", "B", "M", "T")):
            terms = [exec_cand[i][k][t] for i, k in unit_cands[u] if t in exec_cand[i][k]]
            model.Add((sum(terms) if terms else 0) == caps_t[u_idx])

        # Unit C capacity: explicit C ops + exact `cond` count = max(#true, #false) per cc.
        c_terms: list[cp_model.LinearExpr] = [
            exec_cand[i][k][t] for i, k in unit_cands["C"] if t in exec_cand[i][k]
        ]
        for cc in all_ccs:
            t_terms = [exec_at[i][t] for i in insts_by_cc_true.get(cc, ()) if t in exec_at[i]]
            f_terms = [exec_at[i][t] for i in insts_by_cc_false.get(cc, ()) if t in exec_at[i]]
            if t_terms or f_terms:
                need_cc = model.NewIntVar(0, max(len(t_terms), len(f_terms)), f"cc_{cc}_{t}")
                if t_terms:
                    model.Add(need_cc >= sum(t_terms))
                if f_terms:
                    model.Add(need_cc >= sum(f_terms))
                c_terms.append(need_cc)
        model.Add((sum(c_terms) if c_terms else 0) == caps_t[4])

        # Per-bank transfer port cap: <= 2 reads / <= 2 writes per bank (Bank 5 DPC <= 1 read).
        for _, cap, idxs in active_bank_rws:
            terms = [exec_at[i][t] for i in idxs if t in exec_at[i]]
            if len(terms) > cap:
                model.Add(sum(terms) <= cap)

        # Shared 2-multiplier budget across M and A units: sum(mul_units) <= 2 per cycle.
        mul_terms = [w * exec_at[i][t] for i, w in mul_insts if t in exec_at[i]]
        if mul_terms:
            model.Add(sum(mul_terms) <= 2)

        # Slot-array prefix words: MAC `N` words + ref words + jmp words.
        mac_terms = [exec_cand[i][k][t] for i, k in unit_cands["M"] if t in exec_cand[i][k]]
        n_mac_t = model.NewIntVar(0, 4, f"nmac_{t}")
        model.Add(n_mac_t == (sum(mac_terms) if mac_terms else 0))

        jmp_terms = [exec_cand[i][k][t] for i, k in jmp_cands if t in exec_cand[i][k]]
        n_jmp_t = model.NewIntVar(0, 2, f"njmp_{t}")
        model.Add(n_jmp_t == (sum(jmp_terms) if jmp_terms else 0))

        ref_terms = [exec_cand[i][k][t] for i, k in ref_cands if t in exec_cand[i][k]]
        ref_t = model.NewIntVar(0, MAX_REF_SLOTS, f"ref_{t}")
        model.Add(ref_t == (sum(ref_terms) if ref_terms else 0))

        imm_terms = [tot_b * exec_cand[i][k][t] for i, k, tot_b, _ in imm_cands if t in exec_cand[i][k]]
        imm_bytes_t = model.NewIntVar(0, 2 * MAX_BODY_WORDS, f"ib_{t}")
        model.Add(imm_bytes_t == (sum(imm_terms) if imm_terms else 0))

        max_imm_t = model.NewIntVar(0, 4, f"mimm_{t}")
        has_sz: dict[int, cp_model.IntVar] = {}
        for sz in (2, 3, 4):
            matching = [exec_cand[i][k][t] for i, k, _, m_sz in imm_cands if m_sz == sz and t in exec_cand[i][k]]
            b = model.NewBoolVar(f"himm{sz}_{t}")
            if matching:
                model.AddBoolOr(matching).OnlyEnforceIf(b)
                for m in matching:
                    model.Add(m == 0).OnlyEnforceIf(b.Not())
            else:
                model.Add(b == 0)
            has_sz[sz] = b
        model.Add(max_imm_t == 4).OnlyEnforceIf(has_sz[4])
        model.Add(max_imm_t == 3).OnlyEnforceIf([has_sz[4].Not(), has_sz[3]])
        model.Add(max_imm_t == 2).OnlyEnforceIf([has_sz[4].Not(), has_sz[3].Not(), has_sz[2]])
        model.Add(max_imm_t == 0).OnlyEnforceIf([has_sz[4].Not(), has_sz[3].Not(), has_sz[2].Not()])

        has_any_imm = model.NewBoolVar(f"anyimm_{t}")
        model.AddBoolOr([has_sz[2], has_sz[3], has_sz[4]]).OnlyEnforceIf(has_any_imm)
        model.Add(imm_bytes_t == 0).OnlyEnforceIf(has_any_imm.Not())

        # Exact byte-start bound including MAC N words, jmp words, and ref words.
        slot_prefix_bytes = 2 * (n_mac_t + n_jmp_t + ref_t)
        model.Add(slot_prefix_bytes + imm_bytes_t - max_imm_t <= MAX_IMM_START_BYTE).OnlyEnforceIf(has_any_imm)

        # Non-`...r` MAC C coefficients must start at byte <= 7 (and at most 1 per bundle so
        # a second 24-bit/poked-aligned C cannot spill past byte 7).
        nr_terms = [exec_cand[i][k][t] for i, k in non_r_mac_c_cands if t in exec_cand[i][k]]
        if nr_terms:
            model.Add(sum(nr_terms) <= 1)
            has_nr = model.NewBoolVar(f"nrmacc_{t}")
            model.AddBoolOr(nr_terms).OnlyEnforceIf(has_nr)
            for m in nr_terms:
                model.Add(m == 0).OnlyEnforceIf(has_nr.Not())
            model.Add(slot_prefix_bytes <= 7).OnlyEnforceIf(has_nr)

        # body_len = unit_words + ref_words + jmp_words + ceil(imm_bytes / 2).
        imm_words_t = model.NewIntVar(0, MAX_BODY_WORDS, f"iw_{t}")
        model.Add(2 * imm_words_t >= imm_bytes_t)
        model.Add(2 * imm_words_t <= imm_bytes_t + 1)
        model.Add(blen_t == uwords_t + ref_t + n_jmp_t + imm_words_t)

        total_words_terms.append(active_t + blen_t)

    # --- E. Warm-Start Hints ---
    for i, inst in enumerate(prob.insts):
        hint_c = None
        if warm_start is not None and inst.inst_id in warm_start[0]:
            hint_c = warm_start[0][inst.inst_id]
        elif inst.origin_bundle is not None:
            hint_c = inst.origin_bundle
        if hint_c is not None and es[i] <= hint_c <= ls[i]:
            model.AddHint(cycle[i], hint_c)
        for v, phys_r in inst.origin_regs.items():
            if v in reg_var and 0 <= phys_r < NUM_REGS:
                model.AddHint(reg_var[v], phys_r)
    if warm_start is not None:
        for v, phys_r in warm_start[1].items():
            if v in reg_var and 0 <= phys_r < NUM_REGS:
                model.AddHint(reg_var[v], phys_r)

    # --- F. Objective ---
    total_words = model.NewIntVar(0, horizon * (MAX_BODY_WORDS + 1), "total_words")
    model.Add(total_words == sum(total_words_terms))
    model.Minimize(makespan * 4096 + total_words)

    solver = cp_model.CpSolver()
    solver.parameters.max_time_in_seconds = time_limit_s
    solver.parameters.num_search_workers = num_workers

    status = solver.Solve(model)
    status_name = solver.StatusName(status)
    if status not in (cp_model.OPTIMAL, cp_model.FEASIBLE):
        if ls_fallback is not None:
            return ls_fallback
        return {"name": prob.name, "status": status_name, "cycles": None, "bundles": []}

    solved_cycles = int(solver.Value(makespan))
    solved_regs = {v: int(solver.Value(rv)) for v, rv in reg_var.items()}
    chosen_cand = [
        next(k for k in range(len(inst.candidates)) if int(solver.Value(active_cand[i][k])) == 1)
        for i, inst in enumerate(prob.insts)
    ]
    bundles_ops = []
    for t in range(solved_cycles):
        cls = classes[int(solver.Value(class_var[t])) - 1]
        blen = int(solver.Value(body_len_var[t]))
        ops_t = [i for i in range(n_insts) if int(solver.Value(cycle[i])) == t]
        bundles_ops.append((cls, blen, ops_t))

    return _build_schedule_output(prob, bundles_ops, chosen_cand, solved_regs, status_name)


# =============================================================================
# 6. Tier 3: Rolling-Window CP-SAT (Large Neighborhood Search for > 100 Ops)
# =============================================================================

def schedule_block_rolling(
    prob: BlockProblem,
    classes: list[CertifiedClass],
    window_cycles: int = 36,
    overlap_cycles: int = 18,
    max_window_ops: int = 55,
    window_time_s: float = 1.5,
    num_workers: int = 8,
) -> dict[str, Any]:
    """
    Rolling-Window CP-SAT (LNS) over a global initial schedule from Tier 2
    list scheduling. Steps forward in overlapping windows capped at ~55 ops
    (per NEW_BUILD_TOOLS.md), pinning boundary `live_in`/`live_out` registers
    and monotonically improving makespan + words.
    """
    init = list_schedule_block(prob, classes)
    if init["status"] not in ("OPTIMAL", "FEASIBLE") or not HAS_ORTOOLS:
        return init

    id_to_idx = {inst.inst_id: idx for idx, inst in enumerate(prob.insts)}
    cur_bundles = list(init["bundles"])
    cur_regs: dict[int, int] = dict(init["value_regs"])

    # Precompute SSA producer/consumer maps for boundary liveness.
    val_def_id: dict[int, int] = {}
    val_use_ids: dict[int, set[int]] = defaultdict(set)
    for inst in prob.insts:
        for v in inst.outputs:
            val_def_id[v] = inst.inst_id
        for v in inst.inputs:
            val_use_ids[v].add(inst.inst_id)

    step = max(1, window_cycles - overlap_cycles)
    win_start = 0

    while win_start < len(cur_bundles):
        # Grow `win_end` up to `window_cycles` OR `max_window_ops` (whichever hits first)
        # so dense already-packed bundles don't bloat a window to 100+ ops and time out CP-SAT.
        win_end = win_start
        win_inst_ids: list[int] = []
        win_orig_cycle: dict[int, int] = {}
        while win_end < len(cur_bundles) and (win_end - win_start) < window_cycles:
            ops_b = cur_bundles[win_end]["ops"]
            if win_inst_ids and len(win_inst_ids) + len(ops_b) > max_window_ops:
                break
            for op in ops_b:
                iid = op["inst_id"]
                win_inst_ids.append(iid)
                win_orig_cycle[iid] = win_end - win_start
            win_end += 1

        if len(win_inst_ids) >= 2:
            win_set = set(win_inst_ids)
            win_insts = [prob.insts[id_to_idx[iid]] for iid in win_inst_ids]
            win_deps = [d for d in prob.deps if d.src_inst in win_set and d.dst_inst in win_set]

            # Values defined outside (or live_in) and used inside -> window live_in.
            win_live_in: set[int] = set()
            win_live_out: set[int] = set()
            for inst in win_insts:
                for v in inst.inputs:
                    if v not in val_def_id or val_def_id[v] not in win_set:
                        win_live_in.add(v)
                for v in inst.outputs:
                    if v in prob.live_out or any(u not in win_set for u in val_use_ids[v]):
                        win_live_out.add(v)
            # Any globally live value spanning completely across the window must stay pinned too.
            for v, reg in cur_regs.items():
                d_id = val_def_id.get(v)
                def_before = (v in prob.live_in) or (d_id is not None and d_id not in win_set and any(
                    o["inst_id"] == d_id for b in cur_bundles[:win_start] for o in b["ops"]
                ))
                use_after = (v in prob.live_out) or any(
                    u not in win_set and any(o["inst_id"] == u for b in cur_bundles[win_end:] for o in b["ops"])
                    for u in val_use_ids.get(v, ())
                )
                if def_before and use_after:
                    win_live_in.add(v)
                    win_live_out.add(v)

            pinned = {v: cur_regs[v] for v in (win_live_in | win_live_out) if v in cur_regs}
            for v, r in prob.pinned_regs.items():
                if v in win_live_in or v in win_live_out or any(v in inst.outputs or v in inst.inputs for inst in win_insts):
                    pinned[v] = r

            sub_prob = BlockProblem(
                name=f"{prob.name}_w{win_start}_{win_end}",
                num_values=prob.num_values,
                insts=win_insts,
                deps=win_deps,
                live_in=sorted(win_live_in),
                live_out=sorted(win_live_out),
                pinned_regs=pinned,
                stock_cycles=win_end - win_start,
            )
            sub_res = schedule_block_cpsat(
                sub_prob,
                classes,
                time_limit_s=window_time_s,
                num_workers=num_workers,
                max_cycles=win_end - win_start,
                strict_no_regression=True,
                warm_start=(win_orig_cycle, cur_regs),
            )
            if sub_res["status"] in ("OPTIMAL", "FEASIBLE") and sub_res["cycles"] <= (win_end - win_start):
                old_words = sum(b["word_len"] for b in cur_bundles[win_start:win_end])
                new_words = sum(b["word_len"] for b in sub_res["bundles"])
                if sub_res["cycles"] < (win_end - win_start) or new_words < old_words:
                    cur_bundles = cur_bundles[:win_start] + sub_res["bundles"] + cur_bundles[win_end:]
                    cur_regs.update(sub_res["value_regs"])
                    # Advance by half of the *post-compression* window length so we never skip
                    # over uncompressed bundles that slid into `[win_start + new_len ..]`.
                    new_len = sub_res["cycles"]
                    if win_start + new_len >= len(cur_bundles):
                        break
                    win_start += max(1, new_len // 2)
                    continue

        if win_end >= len(cur_bundles):
            break
        # Never jump past `win_end` when `max_window_ops` capped the window shorter than `window_cycles`.
        win_start += min(step, max(1, (win_end - win_start) // 2))

    # Renumber cycle indices cleanly.
    for idx, b in enumerate(cur_bundles):
        b["cycle"] = idx
    return {
        "name": prob.name,
        "status": "FEASIBLE",
        "cycles": len(cur_bundles),
        "stock_cycles": prob.stock_cycles,
        "total_words": sum(b["word_len"] for b in cur_bundles),
        "value_regs": cur_regs,
        "bundles": cur_bundles,
    }


def _build_schedule_output(
    prob: BlockProblem,
    bundles_ops: list[tuple[CertifiedClass, int, list[int]]],
    chosen_cand: list[int],
    solved_regs: dict[int, int],
    status_name: str,
) -> dict[str, Any]:
    bundles_out = []
    total_words = 0
    for t, (cls, body_len, ops_t) in enumerate(bundles_ops):
        scheduled_ops = []
        ref_ops = []
        imm_entries: list[tuple[int, int, int]] = []
        n_mac = n_jmp = 0

        for i in ops_t:
            inst = prob.insts[i]
            cand = inst.candidates[chosen_cand[i]]
            if cand.unit == "M":
                n_mac += 1
            if cand.mnemonic == "jmp":
                n_jmp += 1
            if cand.uses_ref:
                ref_ops.append(inst.inst_id)
            for idx_b, bsz in enumerate(cand.imm_byte_sizes):
                imm_entries.append((bsz, inst.inst_id, idx_b))
            scheduled_ops.append(
                {
                    "inst_id": inst.inst_id,
                    "unit": cand.unit,
                    "mnemonic": cand.mnemonic,
                    "in_regs": [solved_regs[v] for v in inst.inputs],
                    "out_regs": [solved_regs[v] for v in inst.outputs],
                    "cond_cc": inst.cond_cc,
                    "cond_negate": inst.cond_negate,
                }
            )

        ref_offsets = {inst_id: 2 * (n_mac + idx) for idx, inst_id in enumerate(ref_ops)}
        cursor = 2 * (n_mac + len(ref_ops) + n_jmp)
        imm_offsets: dict[str, int] = {}
        for bsz, inst_id, imm_idx in sorted(imm_entries, key=lambda x: (x[0], x[1], x[2])):
            imm_offsets[f"{inst_id}:{imm_idx}"] = cursor
            cursor += bsz

        word_len = 1 + body_len
        total_words += word_len
        bundles_out.append(
            {
                "cycle": t,
                "class_hex": cls.class_hex,
                "layout": cls.layout,
                "body_len": body_len,
                "word_len": word_len,
                "ops": scheduled_ops,
                "ref_byte_offsets": ref_offsets,
                "imm_byte_offsets": imm_offsets,
            }
        )

    return {
        "name": prob.name,
        "status": status_name,
        "cycles": len(bundles_out),
        "stock_cycles": prob.stock_cycles,
        "total_words": total_words,
        "value_regs": solved_regs,
        "bundles": bundles_out,
    }


def schedule_block(
    prob: BlockProblem,
    classes: list[CertifiedClass],
    mode: str = "auto",
    time_limit_s: float = 10.0,
    num_workers: int = 8,
    max_cycles: int | None = None,
    strict_no_regression: bool = True,
    window_threshold: int = 100,
) -> dict[str, Any]:
    if mode == "list" or not HAS_ORTOOLS:
        return list_schedule_block(prob, classes)
    if mode == "rolling" or (mode == "auto" and len(prob.insts) > window_threshold):
        return schedule_block_rolling(
            prob, classes, window_time_s=min(1.5, time_limit_s), num_workers=num_workers
        )
    return schedule_block_cpsat(
        prob,
        classes,
        time_limit_s=time_limit_s,
        num_workers=num_workers,
        max_cycles=max_cycles,
        strict_no_regression=strict_no_regression,
    )


# =============================================================================
# 7. CLI Entry Point
# =============================================================================

def main() -> int:
    ap = argparse.ArgumentParser(description="3-tier CP-SAT VLIW scheduler + regalloc for BMC DSP")
    ap.add_argument("--isa", type=Path, required=True, help="Path to isa.json")
    ap.add_argument("--block", type=Path, required=True, help="Path to BlockProblem or ExportedKernel JSON")
    ap.add_argument("--out", type=Path, help="Output schedule JSON (default: stdout)")
    ap.add_argument("--mode", choices=("auto", "cpsat", "rolling", "list"), default="auto")
    ap.add_argument("--time-limit", type=float, default=10.0, help="CP-SAT timeout in seconds")
    ap.add_argument("--workers", type=int, default=8, help="CP-SAT parallel search workers")
    ap.add_argument("--max-cycles", type=int, default=None, help="Explicit cycle horizon override")
    ap.add_argument("--allow-regression", action="store_true", help="Do not cap at stock_cycles")
    args = ap.parse_args()

    classes = load_certified_classes(args.isa)
    raw = json.loads(args.block.read_text(encoding="utf-8"))

    # Accept either a single BlockProblem or an ExportedKernel (`{"blocks": [...]}`).
    if "blocks" in raw:
        results = [
            schedule_block(
                parse_block_problem(b),
                classes,
                mode=args.mode,
                time_limit_s=args.time_limit,
                num_workers=args.workers,
                max_cycles=args.max_cycles,
                strict_no_regression=not args.allow_regression,
            )
            for b in raw["blocks"]
        ]
        ok = all(r["status"] in ("OPTIMAL", "FEASIBLE") for r in results)
        payload = json.dumps({"name": raw.get("name", ""), "blocks": results}, indent=2)
    else:
        prob = parse_block_problem(raw)
        result = schedule_block(
            prob,
            classes,
            mode=args.mode,
            time_limit_s=args.time_limit,
            num_workers=args.workers,
            max_cycles=args.max_cycles,
            strict_no_regression=not args.allow_regression,
        )
        ok = result["status"] in ("OPTIMAL", "FEASIBLE")
        payload = json.dumps(result, indent=2)

    if args.out:
        args.out.write_text(payload + "\n", encoding="utf-8")
    else:
        print(payload)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
