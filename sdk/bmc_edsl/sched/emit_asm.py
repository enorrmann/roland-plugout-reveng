#!/usr/bin/env python3
"""
Emit dspasm source + binary halfwords + Cortex-M4F PokedImm relocations
from `cpsat_sched.py` schedules, verified directly through `asm.py`.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

# Auto-locate `asm/` relative to `sdk/bmc_edsl/sched/emit_asm.py` if needed.
_ASM_DIR = Path(__file__).resolve().parent.parent.parent.parent / "asm"
if _ASM_DIR.is_dir() and str(_ASM_DIR) not in sys.path:
    sys.path.insert(0, str(_ASM_DIR))

import asm as dsp_asm  # noqa: E402
import isa as dsp_isa  # noqa: E402
import layout as dsp_layout  # noqa: E402


def fmt_reg(reg: int, negated: bool = False) -> str:
    return f"-r{reg}" if negated else f"r{reg}"


def fmt_raw_imm(raw_u32: int, width_bits: int, at_byte: int) -> str:
    hex_digits = width_bits // 4
    top = f"{raw_u32 & 0xFFFFFFFF:08x}"[:hex_digits]
    return f"#raw.{top}@{at_byte}:{width_bits}"


def fmt_hreg_imm(raw_u32: int, width_bits: int, at_byte: int, table: Any) -> str:
    # `asm.py` rejects `#raw.` on `hset` (requires numeric multiple of 1/16384).
    val = table.raw_decode(raw_u32)
    return f"#{val!r}@{at_byte}:{width_bits}"


def pack_bundle_slots(
    bundle: dict[str, Any],
    inst_meta: dict[int, dict[str, Any]],
    table: Any,
) -> tuple[str, list[dict[str, Any]]]:
    """
    Assign non-overlapping slot indices and byte offsets for one scheduled bundle.
    Returns `(dspasm_text_for_bundle, poke_sites_relative_to_bundle_start)`.
    """
    cls_id = int(bundle["class_hex"], 16)
    cls_def = table.classes.get(cls_id) or dsp_isa.synthesized_class_def(cls_id)
    prefix_len = dsp_layout.prefix_length(cls_def.layout)

    ops = list(bundle["ops"])
    if not ops:
        return "__NOP_0001__", []

    n_mac = sum(1 for o in ops if o["unit"] == "M")

    # Sort ops in `asm.py`'s exact `unit_rank` order: M/A/B (rank 0), C (rank 1), T (rank 2).
    unit_rank = {"M": 0, "A": 1, "B": 2, "C": 3, "T": 4}
    ops.sort(key=lambda o: (unit_rank.get(o["unit"], 9), o["inst_id"]))

    # Slot allocation: [0..n_mac-1] = N words, then R refs (only when variant uses_slot), then jmp slot.
    next_slot = n_mac
    ref_slots: dict[int, int] = {}
    jmp_slots: dict[int, int] = {}
    for o in ops:
        meta = inst_meta[o["inst_id"]]
        mn = o["mnemonic"]
        v_uses_slot = (
            mn in table.variants_by_mnemonic
            and bool(table.variants_by_mnemonic[mn][0].uses_slot)
        )
        if meta.get("ref_addr") is not None and v_uses_slot:
            ref_slots[o["inst_id"]] = next_slot
            next_slot += 1
        elif mn == "jmp":
            jmp_slots[o["inst_id"]] = next_slot
            next_slot += 1

    # Resolve effective immediate field names per op (if CP-SAT commuted p1/p2 on a MAC
    # variant requiring immediate C (`coef_bits`), remap the `Y` imm to `C`).
    eff_imms_by_op: dict[int, list[dict[str, Any]]] = {}
    for o in ops:
        iid = o["inst_id"]
        meta = inst_meta[iid]
        imms = [dict(im) for im in meta.get("imms", ())]
        mn = o["mnemonic"]
        if meta.get("family") == "mac" and mn in table.variants_by_mnemonic:
            cbits = table.variants_by_mnemonic[mn][0].coef_bits
            if cbits is not None:
                fields = {im["field"] for im in imms}
                if "C" not in fields and "Y" in fields:
                    for im in imms:
                        if im["field"] == "Y":
                            im["field"] = "C"
                            im["bits"] = cbits
                            break
                else:
                    for im in imms:
                        if im["field"] == "C":
                            im["bits"] = cbits
        eff_imms_by_op[iid] = imms

    # Immediate byte allocation starting right after N + R + jmp words.
    # Place non-`...r` MAC `C` coefficients first (must start at byte <= 7),
    # align PokedImms to even bytes so Cortex-M4F pokes stay word-aligned.
    imm_reqs: list[tuple[int, int, int, dict[str, Any], str]] = []
    for o in ops:
        for imm in eff_imms_by_op[o["inst_id"]]:
            is_low_mac_c = (
                o["unit"] == "M"
                and imm["field"] == "C"
                and not o["mnemonic"].endswith("r")
            )
            priority = 0 if is_low_mac_c else (1 if imm.get("poked_id") is not None else 2)
            imm_reqs.append((priority, imm["bits"], o["inst_id"], imm, o["mnemonic"]))

    imm_reqs.sort(key=lambda x: (x[0], x[1], x[2]))
    cursor = 2 * next_slot
    assigned_bytes: dict[tuple[int, str], int] = {}
    poke_sites: list[dict[str, Any]] = []

    for _, bits, inst_id, imm, mnemonic in imm_reqs:
        is_mac_c = inst_meta[inst_id]["family"] == "mac" and imm["field"] == "C"
        is_r_mac = mnemonic.endswith("r")

        if imm.get("poked_id") is not None and (cursor & 1) == 1:
            cursor += 1  # keep poked immediates 16-bit halfword-aligned

        if is_mac_c and is_r_mac:
            # `...r` variants read byte `c + 8` (bytes 8..15); `asm.py:920` adds +8 to `at_byte`.
            if cursor < 8:
                cursor = 8
            at_field_val = cursor - 8
            assert 0 <= at_field_val <= 7, f"{mnemonic}: C byte {cursor} out of 8..15"
            assigned_bytes[(inst_id, imm["field"])] = at_field_val
        elif is_mac_c:
            assert cursor <= 7, f"{mnemonic}: non-r MAC C byte {cursor} > 7"
            assigned_bytes[(inst_id, imm["field"])] = cursor
        else:
            assert cursor <= 15, f"{mnemonic}: imm byte {cursor} > 15"
            assigned_bytes[(inst_id, imm["field"])] = cursor

        if imm.get("poked_id") is not None:
            poke_sites.append(
                {
                    "poked_id": imm["poked_id"],
                    "name": imm["poked_name"],
                    "rel_word_offset": 1 + prefix_len + (cursor // 2),
                    "byte_in_word": cursor & 1,
                    "width_bits": bits,
                }
            )
        cursor += bits // 8

    # Split formatted ops into rank-0 (M/A/B), rank-1 (explicit C), and rank-2 (T)
    # so generated `cond` units are placed at rank 1 (matching `table.unit_rank`).
    compute_strs: list[str] = []
    explicit_c_strs: list[str] = []
    xfer_strs: list[str] = []
    cond_groups: dict[int, tuple[list[int], list[int]]] = {}  # cc -> (1-based skip_true, skip_false)

    # 1-based non-cond op index in emitted order (M/A/B -> C -> T).
    op_1based = 0
    for o in ops:
        iid = o["inst_id"]
        meta = inst_meta[iid]
        mnem = o["mnemonic"]
        if mnem == "noop":
            compute_strs.append("noop")
            continue

        op_1based += 1
        cc = o.get("cond_cc")
        if cc is not None:
            st, sf = cond_groups.setdefault(cc, ([], []))
            # If op executes when cond is true, skip it when cond is false (and vice versa).
            if meta.get("cond_negate", o.get("cond_negate", False)):
                st.append(op_1based)
            else:
                sf.append(op_1based)

        tok = format_unit_tokens(
            o, meta, eff_imms_by_op[iid], ref_slots.get(iid), jmp_slots.get(iid), assigned_bytes, table
        )
        if o["unit"] in ("M", "A", "B"):
            compute_strs.append(tok)
        elif o["unit"] == "C":
            explicit_c_strs.append(tok)
        else:
            xfer_strs.append(tok)

    # Emit one `cond` word per (skip_true, skip_false) pair (0 = skip nothing; 1..N = 1-based unit index).
    cond_strs: list[str] = []
    for cc, (skip_true, skip_false) in sorted(cond_groups.items()):
        n_words = max(len(skip_true), len(skip_false))
        for k in range(n_words):
            st_idx = skip_true[k] if k < len(skip_true) else 0
            sf_idx = skip_false[k] if k < len(skip_false) else 0
            cond_strs.append(f"cond {cc}, {st_idx}, {sf_idx}")

    unit_strs = compute_strs + explicit_c_strs + cond_strs + xfer_strs
    line = f".class {bundle['class_hex']}\n" + " | ".join(unit_strs)
    return line, poke_sites


def format_unit_tokens(
    op: dict[str, Any],
    meta: dict[str, Any],
    eff_imms: list[dict[str, Any]],
    ref_slot: int | None,
    jmp_slot: int | None,
    assigned_bytes: dict[tuple[int, str], int],
    table: Any,
) -> str:
    mnem = op["mnemonic"]
    iid = op["inst_id"]
    if mnem == "jmp":
        return f"jmp __JMP_BLK_{meta['jump_target_block']}__@{jmp_slot}"

    variant = table.variants_by_mnemonic[mnem][0]
    shown = variant.shows if variant.shows is not None else variant.form.operand_names
    in_regs = list(op["in_regs"])
    in_neg = list(meta.get("in_neg", [False] * len(in_regs)))
    out_regs = list(op["out_regs"])
    imms_by_field = {im["field"]: im for im in eff_imms}
    nums = meta.get("numbers", {})

    # Count how many `shown` fields will consume `in_regs` so unary B-unit ops
    # (`ph_clamp`, `absy`, `ph_wrap`, `ph_tri`, etc.) whose `shows` is `['D', 'X', 'Y']`
    # emit `r0` for the unused `X` field and `in_regs[0]` for `Y`.
    reg_fields = [
        fn for fn in shown
        if fn != "D"
        and not (fn == "R" and meta["family"] == "transfer" and out_regs)
        and fn != "ref"
        and not (fn == "index" and meta["family"] == "hreg")
        and not (mnem == "setflags" and fn == "Y")
        and not (meta["family"] == "transfer" and fn == "Y" and meta.get("ref_addr") is not None)
        and fn not in imms_by_field
        and fn not in nums
    ]
    unused_x = (
        len(reg_fields) == 2
        and reg_fields == ["X", "Y"]
        and len(in_regs) == 1
    )

    # `ymacd rD, rX, Y` computes `rD <- Y + rX * rD` (`dest_read(D)` is one of the two
    # multiply factors in `in_regs[0..2]`, and `in_regs[2]` is the `Y` accumulator).
    if mnem == "ymacd" and out_regs:
        d_reg = out_regs[0]
        if len(in_regs) == 3:
            # visit_inputs order for Op::Mad { x, y, acc } is [x, y, acc]
            if in_regs[0] == d_reg and not in_neg[0]:
                in_regs = [in_regs[1], in_regs[2]]
                in_neg = [in_neg[1], in_neg[2]]
            else:
                in_regs = [in_regs[0], in_regs[2]]
                in_neg = [in_neg[0], in_neg[2]]
        elif len(in_regs) == 2 and "Y" in imms_by_field:
            # acc is an immediate in `Y`; drop the `dest_read(D)` factor
            if in_regs[0] == d_reg and not in_neg[0]:
                in_regs = [in_regs[1]]
                in_neg = [in_neg[1]]
            else:
                in_regs = [in_regs[0]]
                in_neg = [in_neg[0]]

    # `ph_clamp` hardware encoding requires `Y >= 8` (negated reg `-rY`: `clamp(-rY, -1, 1)`).
    if mnem == "ph_clamp" and in_neg:
        in_neg[0] = True

    # For `mac_p1p2` (`shows = [D, X, Y, Z, C, W]`), `visit_inputs` supplies `[X, Y, W, C, Z]`
    # (and only `Z` supports a negated register, never `C`). Reorder into `shows` order and
    # keep any negation on `Z`.
    if mnem in ("mac_p1p2", "mac_p1p2h") and len(in_regs) == 5:
        x_r, y_r, w_r, p2a_r, p2b_r = in_regs
        x_n, y_n, w_n, p2a_n, p2b_n = in_neg[:5]
        if p2a_n and not p2b_n:
            z_r, z_n, c_r, c_n = p2a_r, True, p2b_r, False
        else:
            z_r, z_n, c_r, c_n = p2b_r, p2b_n, p2a_r, p2a_n
        in_regs = [x_r, y_r, z_r, c_r, w_r]
        in_neg = [x_n, y_n, z_n, c_n, w_n]
    elif mnem.startswith("mac_p1p2c") and len(in_regs) >= 2 and list(shown)[-2:] == ["Z", "W"]:
        # `mac_p1p2c{1,2,3}[r]` has `shows = [D, X, Y, C, Z, W]`, while `visit_inputs`
        # supplies `[..., W, Z]`; swap the last two register inputs to `[..., Z, W]`.
        in_regs[-2], in_regs[-1] = in_regs[-1], in_regs[-2]
        in_neg[-2], in_neg[-1] = in_neg[-1], in_neg[-2]

    in_cursor = 0
    tokens: list[str] = []
    for fname in shown:
        if fname == "D" and mnem == "cmp":
            # `alu_b.cmp` reads `rD` (`flags of rD + Y`, nothing written); `X` is unused.
            r = in_regs[in_cursor]
            neg = in_neg[in_cursor] if in_cursor < len(in_neg) else False
            in_cursor += 1
            tokens.append(fmt_reg(r, neg))
        elif fname == "D" or (fname == "R" and meta["family"] == "transfer" and out_regs):
            tokens.append(fmt_reg(out_regs[0]))
        elif fname == "ref":
            tokens.append(f"[{meta['ref_addr']:04x}]@{ref_slot}")
        elif fname == "index" and meta["family"] == "hreg":
            tokens.append(f"h{meta['hreg']}")
        elif fname in imms_by_field:
            im = imms_by_field[fname]
            at_b = assigned_bytes[(iid, fname)]
            if meta["family"] == "hreg":
                tokens.append(fmt_hreg_imm(im["raw"], im["bits"], at_b, table))
            else:
                tokens.append(fmt_raw_imm(im["raw"], im["bits"], at_b))
        elif fname in nums:
            tokens.append(str(nums[fname]))
        elif meta["family"] == "transfer" and fname == "Y" and meta.get("ref_addr") is not None:
            tokens.append(str(meta["ref_addr"] & 0xF))
        elif meta["family"] == "transfer" and fname == "N" and meta.get("ref_addr") is not None:
            tokens.append(str((meta["ref_addr"] >> 4) & 0xF))
        elif mnem == "setflags" and fname == "Y":
            # 0-based unit slot of the co-scheduled producer/cmp in this bundle (rank-0 op 0).
            tokens.append("0")
        elif (unused_x or mnem == "cmp") and fname == "X":
            tokens.append("r0")
        else:
            r = in_regs[in_cursor]
            neg = in_neg[in_cursor] if in_cursor < len(in_neg) else False
            in_cursor += 1
            tokens.append(fmt_reg(r, neg))

    return f"{mnem} " + ", ".join(tokens) if tokens else mnem


def emit_kernel(
    blocks: list[dict[str, Any]],
    inst_meta: dict[int, dict[str, Any]],
    prg_base_word: int = 0,
) -> dict[str, Any]:
    """Two-pass emitter: Pass 1 fixes per-block word offsets; Pass 2 patches jumps & assembles."""
    table = dsp_isa.Table.load(quarantine="off")
    assembler = dsp_asm.Assembler(table=table, allow_inferred=False, multiset=True, synthesize=True)

    # Pass 1: format all bundles and measure exact word lengths via `asm.py` (with dummy jmp .+0).
    block_lines: list[list[tuple[str, int, list[dict[str, Any]], int]]] = []
    block_start_word: dict[int, int] = {}
    cur_word = prg_base_word

    for b_idx, blk in enumerate(blocks):
        block_start_word[b_idx] = cur_word
        entries = []
        for bundle in blk["bundles"]:
            text, pokes = pack_bundle_slots(bundle, inst_meta, table)
            if text == "__NOP_0001__":
                entries.append((text, cur_word, pokes, 1))
                cur_word += 1
                continue
            probe_text = re.sub(r"__JMP_BLK_\d+__", ".+0", text) if "__JMP_BLK_" in text else text
            res = assembler.assemble(probe_text)
            if not res.ok:
                raise RuntimeError(f"asm.py rejected bundle:\n{probe_text}\nerrors: {res.errors}")
            wlen = len(res.words)
            entries.append((text, cur_word, pokes, wlen))
            cur_word += wlen
        block_lines.append(entries)

    # Pass 2: substitute exact `.+N` / `.-N` jump offsets and assemble each bundle.
    final_lines: list[str] = []
    final_words: list[int] = []
    relocations: list[dict[str, Any]] = []

    for entries in block_lines:
        for text, start_w, pokes, wlen in entries:
            if text == "__NOP_0001__":
                final_lines.append("; 1-word stall NOP (0x0001)")
                final_words.append(0x0001)
                continue
            end_w = start_w + wlen

            def _repl(m: re.Match[str]) -> str:
                target_b = int(m.group(1))
                delta = block_start_word[target_b] - end_w
                return f".{delta:+d}"

            patched = re.sub(r"__JMP_BLK_(\d+)__", _repl, text)
            res = assembler.assemble(patched)
            if not res.ok:
                raise RuntimeError(f"final assembly failed:\n{patched}\nerrors: {res.errors}")
            final_lines.append(patched)
            final_words.extend(res.words)
            for p in pokes:
                relocations.append(
                    {
                        "poked_id": p["poked_id"],
                        "name": p["name"],
                        "prg_word_offset": start_w + p["rel_word_offset"],
                        "byte_in_word": p["byte_in_word"],
                        "width_bits": p["width_bits"],
                    }
                )

    source = "\n".join(final_lines) + "\n"
    return {
        "asm": source,
        "words": final_words,
        "word_count": len(final_words),
        "poked_relocations": relocations,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Emit dspasm + binary words + PokedImm relocations")
    ap.add_argument("--schedule", type=Path, required=True, help="Schedule JSON from cpsat_sched.py")
    ap.add_argument("--bundle", type=Path, required=True, help="ExportedKernel JSON (with inst_meta)")
    ap.add_argument("--prg-base", type=int, default=0, help="PRG RAM base word offset")
    ap.add_argument("--out", type=Path, help="Output JSON path (default: stdout)")
    args = ap.parse_args()

    sched = json.loads(args.schedule.read_text(encoding="utf-8"))
    bundle = json.loads(args.bundle.read_text(encoding="utf-8"))

    blocks = sched["blocks"] if "blocks" in sched else [sched]
    inst_meta = {int(k): v for k, v in bundle["inst_meta"].items()}
    result = emit_kernel(blocks, inst_meta, prg_base_word=args.prg_base)

    payload = json.dumps(result, indent=2)
    if args.out:
        args.out.write_text(payload + "\n", encoding="utf-8")
    else:
        print(payload)
    return 0


if __name__ == "__main__":
    sys.exit(main())
