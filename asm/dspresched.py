"""Vendor reschedule: instruction words -> unit lines -> dspsched.schedule() -> words (the G9.5 lift ladder, rung 1).

The scheduler's acceptance law (dspsched.py docstring): a scheduled program gives the same samples as the unscheduled
one. This glue closes the gaps between a vendor listing and the scheduler's one-unit-per-line protocol:

  * `disasm.program` prints one instruction per line, units joined by ' | '. The line splits back into unit lines;
    the condition's skip numbers and the X9bY unit reference are per-instruction, so units that must share an
    instruction - a cond and the units it gates, a setflags and the unit whose flags it publishes - become ONE
    compound dspsched line (sub-units joined by dspsched.SEP, cross-references as p<k>), and the scheduler
    renumbers them to the instruction's final unit positions when it emits;
  * a `raw` line (a class the asm table lacks, the listing keeps the words verbatim) becomes one barrier unit
    carrying its `.class` pin: the barrier law serializes around it and its words reassemble unchanged;
  * a line whose split blocks cannot each emit an instruction of their own stays ONE compound: the slot array is
    instruction-scoped (spec 4.4), so an immediate reading a co-located unit's N/reference word (vendor law, proved
    by the scheduler's own assembles() gate) makes the instruction un-splittable - the scheduler packs it whole;
  * `.free` directives are dropped: bits a variant declares free have no semantic value (spec 14), and the reference
    model masks the fields they sit in (bit 3 of a MAC register Y: DISCREPANCIES D3); `.slot` / `.words` directives
    in a program to reschedule are refused (a program the rig walks is instruction streams, not a data-tail listing).

The transfer reference slots (`ld r1, [00a5]@0`) keep their slot index: within one instruction the slot array is
shared, and the scheduler's assembles() gate refuses a pack whose pins collide.

    words2, report = dspresched.reschedule(words, table)

Self-proving, offline: asm/tests/test_resched.py replays rescheduled vendor programs on the reference model against
the originals (the same samples); mc-1r1/tools/lift32_resched.py runs the same pipeline into the family goldens.
"""
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)
import asm                                     # noqa: E402
import disasm                                  # noqa: E402
import dspsched                                 # noqa: E402

# one instruction line of a disassembly: text, its status tag, its words
INSN = re.compile(r'^(?P<text>.*?)\s*;\s*\((?P<status>exact|measured|inferred|fitted|raw)\)\s+'
                  r'[0-9a-f]{4}(?: [0-9a-f]{4})*\s*$')
# the listing's per-instruction numbering (dspdec.h's unit list: ops, then transfers; the C word is not in it)
COND_LOCAL = re.compile(r'^cond\s+(!?)(\d{1,2}),\s*(\d+)\s*,\s*(\d+)$')
SETF_LOCAL = re.compile(r'^setflags\s+(\d+)\s*,\s*(\d+)$')


def _classify(part):
    """(kind, data) for one unit text: cond / setflags / xfer / op"""
    m = COND_LOCAL.match(part)
    if m:
        return 'cond', {'neg': m.group(1), 'cc': int(m.group(2)),
                        'gate_t': int(m.group(3)), 'gate_f': int(m.group(4))}
    m = SETF_LOCAL.match(part)
    if m:
        return 'setflags', {'group': int(m.group(1)), 'unit': int(m.group(2))}
    if re.match(r'^(ld|st)\s', part):
        return 'xfer', {}
    return 'op', {}


def sched_lines_of(text, max_ops=4, max_xfer=6):
    """one instruction's unit text -> dspsched lines: parts that must share an instruction merge into one compound
    line (the cond/setflags local unit numbers re-anchored to p<k> references inside it)"""
    parts = [p.strip() for p in text.split(' | ')]
    kinds = [_classify(p) for p in parts]
    units = [dspsched.Unit(0, p) for p in parts]      # parses every part: its register reads and writes
    # unit numbers of the listing: non-cond parts in text order, 1-based (ops first, then transfers)
    numbered = [i for i, (k, _) in enumerate(kinds) if k != 'cond']
    at = {n + 1: i for n, i in enumerate(numbered)}

    def anchor(n):                            # listing unit number -> part index (0: gates nothing)
        return None if n == 0 else at.get(n)

    # blocks: units that must share the instruction:
    #   (a) a cond and the units it gates, a setflags and the unit whose flags it publishes (their numbers mean
    #       nothing outside the instruction);
    #   (b) a reader and every same-instruction writer of a register it reads: units read the registers as the
    #       instruction starts, so the reader's value EXCLUDES those writes; a compound keeps them co-located,
    #       a split would silently include them (the vendor packs cmp beside the op writing its source register,
    #       and a load beside an op consuming that register's old value)
    parent = list(range(len(parts)))

    def find(a):
        while parent[a] != a:
            parent[a] = parent[parent[a]]
            a = parent[a]
        return a

    def union(a, b):
        ra, rb = find(a), find(b)
        parent[rb] = ra

    for i, (k, d) in enumerate(kinds):
        if k == 'cond':
            for n in (d['gate_t'], d['gate_f']):
                j = anchor(n)
                if j is not None:
                    union(i, j)
        elif k == 'setflags':
            j = anchor(d['unit'])
            if j is not None:
                union(i, j)
    for i in range(len(parts)):
        for j in range(len(parts)):
            if i != j and units[i].reads & units[j].dests:
                union(i, j)

    blocks = {}
    for i in range(len(parts)):
        blocks.setdefault(find(i), []).append(i)

    def compound_of(block):
        """the block's parts as one compound line (cond/setflags re-anchored to p<k>)"""
        pos = {p: n for n, p in enumerate(block)}
        subs = []
        for p in block:
            k, d = kinds[p]
            if k == 'cond':
                g = [anchor(d['gate_t']), anchor(d['gate_f'])]
                subs.append('cond %s%d, %s' % (d['neg'], d['cc'],
                                               ', '.join('p-' if x is None else 'p%d' % pos[x] for x in g)))
            elif k == 'setflags':
                subs.append('setflags %d, p%d' % (d['group'], pos[anchor(d['unit'])]))
            else:
                subs.append(parts[p])
        return dspsched.SEP.join(subs)

    def emits_alone(block):
        """can the block be scheduled as an instruction of its own? The slot array is
        instruction-scoped (spec 4.4): an immediate's bytes may live in a co-located
        unit's N/reference word (the vendor packs them that way), and a block split
        from that unit cannot emit alone. The scheduler's own gate decides."""
        line = compound_of(block)
        if len(block) < 2:
            return dspsched.assembles(line)
        unit = dspsched.Unit(0, line)
        ins = dspsched.Ins()
        ins.add(unit)
        return dspsched.assembles(ins.emit())

    if not all(emits_alone(blocks[find(i)]) for i in range(len(parts))):
        # an un-splittable instruction: the whole vendor line stays one compound,
        # packed by its own class (the scheduler places it as one instruction)
        line = compound_of(sorted(range(len(parts))))
        cap = dspsched.Unit(0, line)
        if cap.n_ops > max_ops or cap.n_xfer > max_xfer or cap.n_cond > 1:
            raise ValueError('an un-splittable instruction exceeds the limits '
                             '(ops %d, transfers %d, conds %d): %r'
                             % (cap.n_ops, cap.n_xfer, cap.n_cond, line))
        return [line]

    out, emitted = [], set()
    for i in range(len(parts)):
        if i in emitted:
            continue
        block = blocks[find(i)]
        emitted.update(block)
        if len(block) < 2:
            out.append(parts[i])
            continue
        compound = compound_of(block)
        cap = dspsched.Unit(0, compound)
        if cap.n_ops > max_ops or cap.n_xfer > max_xfer or cap.n_cond > 1:
            raise ValueError('a co-located group exceeds the instruction limits '
                             '(ops %d, transfers %d, conds %d): %r'
                             % (cap.n_ops, cap.n_xfer, cap.n_cond, compound))
        out.append(compound)
    return out


def unit_lines(words, table, max_ops=4, max_xfer=6):
    """a program's words -> the scheduler's unit lines (compounds merged, raw lines pinned barriers)"""
    txt, rep = disasm.program(words, table, 'vendor')
    if rep.get('reassembly'):
        raise ValueError('the listing did not re-assemble %d line(s)' % rep['reassembly'])
    lines, pending_class, freed = [], None, 0
    for raw_line in txt.splitlines():
        s = raw_line.strip()
        if not s or s.startswith(';'):
            continue
        if s.startswith('.free'):
            freed += 1                        # free bits: no semantic value (spec 14; DISCREPANCIES D3)
            continue
        if s.startswith('.class'):
            if pending_class is not None:
                raise ValueError('two .class pins in a row: %r' % s)
            pending_class = s
            continue
        if s.startswith('.slot') or s.startswith('.words'):
            raise ValueError('no data tail in a reschedulable program: %r' % s)
        m = INSN.match(s)
        if not m:
            raise ValueError('not an instruction line: %r' % s)
        if m.group('status') == 'raw':        # a class the asm table lacks: verbatim, pinned, a scheduler barrier
            if pending_class is None:
                raise ValueError('a raw line with no .class pin: %r' % s)
            lines.append('%s\n%s' % (pending_class, m.group('text').strip()))
            pending_class = None
            continue
        if pending_class is not None:
            raise ValueError('.class pin before a decoded line: %r' % pending_class)
        lines.extend(sched_lines_of(m.group('text'), max_ops, max_xfer))
    if pending_class is not None:
        raise ValueError('trailing .class pin')
    return lines, {'instructions': rep['instructions'], 'raw': rep['raw'], 'free_bits_dropped': freed}


def reschedule(words, table, allowed=None, max_ops=4, max_xfer=6):
    """words -> words: disassemble, schedule, re-assemble (allowed: dspsched's proven-forms set, None = any).

    max_ops / max_xfer: the packing density the hardware has demonstrated on THIS core: the vendor programs run 4 ops
    and 6 transfers per instruction (their classes are in the table: VERIFIED across the family 32 streams). The
    SYSTEM-1/8 FUSE caps (3, 3: C-S1SY8 .. C-S1SY11) stay the dspsched default for S1 code. The bad_forms law is
    the S1 probe's too: the MC-101 vendor streams pack "bad" pairs (mac_p1p2c2 | addxy) that re-assemble and run
    on this core, so the reschedule runs with Ins.bad_forms = False.
    """
    old = (dspsched.MAX_OPS, dspsched.MAX_XFER, dspsched.Ins.bad_forms)
    dspsched.MAX_OPS, dspsched.MAX_XFER, dspsched.Ins.bad_forms = max_ops, max_xfer, False
    try:
        lines, rep = unit_lines(words, table, max_ops, max_xfer)
        texts = dspsched.schedule(lines, allowed)
        r = asm.Assembler(table, allow_inferred=True).assemble('\n'.join(texts))
        if not r.ok:
            raise ValueError('the scheduled program does not assemble: %s' % (r.errors[:3],))
    finally:
        dspsched.MAX_OPS, dspsched.MAX_XFER, dspsched.Ins.bad_forms = old
    rep.update(lines=len(lines), instructions=len(texts), words=len(r.words))
    return r.words, rep
