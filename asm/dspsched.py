"""List scheduler for our DSP microcode (SYSTEM-1 and SYSTEM-8: same ISA). docs/vol3_voice_allocation_scheduling/microcode_optimization.md §5.

    import dspsched
    packed = dspsched.schedule(lines)          # one-unit lines (with "mov rN, rN" fillers) -> instruction texts

The input is the plain program the generators write: one op or one transfer per line, a load delay written as a
"mov rN, rN" filler, comments with ';'. The output does the same thing in fewer instructions: independent ops share
an instruction ("op1 | op2 | op3"), loads and stores go into op instructions, the fillers are gone, and the units are
reordered as far as the dependencies allow (pack() of make_synth.py only merged a line into the instruction before
it, in program order).

Semantics the schedule keeps (the emulator's, measured on the hardware; docs/vol2_dsp_core_isa/core_architecture.md, pack() comment):
  * every unit of an instruction reads before any unit writes;
  * a loaded register is usable from the next instruction on; a store reads the register as the instruction starts;
  * memory: a load after a store to the same address comes one instruction later; a store after a load may share
    the load's instruction; two stores to one address keep their order (one instruction apart).

Dependencies (i before j in program order -> minimum instruction distance):
  register read after write (op or load result) 1; write after read 0; write after write 1;
  same address (normalised: banks 0 / 1 / 5 repeat every 0x800, IOMD every 0x2000): store -> load 1, load -> store 0,
  store -> store 1. The condition and X9bY flag units follow their own law (below). Anything the scheduler does not
  understand (an unknown op) is a barrier: everything before it comes first, it gets an instruction of its own,
  everything after it comes after.

Conditions and flags (measured on the vendor core, docs/vol2_dsp_core_isa; the bit-exact interpreter
mc-1r1/dsp-model/src/program.rs exec is the semantics definition: conds evaluate against `flags` at the top of the
instruction; the window a setflags computes in instruction i is applied at the end of i + 1 (dspcore.c:91), readable
by conds from i + 2 on):
  * `cond [!]cc, t, f` gates unit t (cond true) / unit f (false) of its own instruction (1-based indices into the
    instruction's unit list: ops (A B M) first, then transfers; the C word is not in the list);
  * `setflags g, y` publishes unit y's result flags of its own instruction into condition group g (bits 4g .. 4g+3
    of `flags`; group 1..5, so cc >> 2 = g);
  * a setflags in i is read by a cond testing group g = cc >> 2 no earlier than i + 2; two setflags of one group
    keep their order, one instruction apart; a cond comes no later than any later setflags of the group it tests
    (the window replaces, so an overwriting nibble must stay after the read);
  * a cond and the units it gates, and a setflags and its unit, share one instruction: the glue writes those as one
    compound line - sub-units joined by tabs, cross-references as p<k> = the k-th sub-unit - and the scheduler
    renumbers them into the instruction's final unit positions when it emits.

Limits per instruction (the ones proven on the device with pack() / FUSE: C-S1SY8 .. C-S1SY11): at most 3 ops, all of
the one-destination kinds in OPS; at most 3 transfers, no address twice, bank-0 loads <= 2, bank-0 stores <= 2, any
other bank <= 1 load and <= 1 store; at most 1 condition word (the two-cond class 0x190 carries the skip-field quirk,
dspdec.h dsp_skipped_unit); and the instruction must assemble (asm.Assembler).

Priority: the longest dependency path to the end of the program (critical path), then program order. Validation:
the scheduled program must give the same samples as the unscheduled one in the emulator (make_synth.py --pack-check,
test_sched.py).
"""
import heapq
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)
import asm  # noqa: E402

XFER = re.compile(r'^(ld|st) r(\d), \[([0-9a-f]{4})\](?:@\d+)?$')   # the listing pins a reference's slot (`@k`)
IDX = re.compile(r'^ldidx r(\d), (\d+)$')            # bank 0 [h6 + Y] (X28Y): after a hset h6 with one instruction between
IDX5 = re.compile(r'^ldb5(?:h7)? r(\d), (\d+)$')    # bank 5 [h6 / h7 + Y] (XdaY / XdbY): the same, a fixed table
HSET = re.compile(r'^hset h(\d), r(\d)$')
# instructions from a hset to the indexed loads that use it: 2 measured on the SYSTEM-8 master (dspverify); the
# environment's HSET_DIST overrides it (SYSTEM-1 ldb5 probe, docs/vol6_reference_designs_applications/mutable_memory.md §4.1)
HSET_DIST = int(os.environ.get('HSET_DIST', '2'))
# instructions between a hset and the next write of the register it reads (SYSTEM-1, IDX-PROBE 2026-11-05: a write in
# the very next instruction reached the hset); the environment's HSET_HOLD overrides it
HSET_HOLD = int(os.environ.get('HSET_HOLD', '2'))
LAT2 = os.environ.get('LAT2', '0') == '1'      # probe: loads and SFU results two instructions later (S1 wavetable)
FILLER = re.compile(r'^mov r(\d), r\1$')
REG = re.compile(r'\br(\d)\b')
OPS = {'mul', 'mad', 'addxy', 'subxy', 'add', 'min', 'max', 'mov', 'ph_wrap', 'ph_tri', 'ph_clamp', 'ymacd', 'f6'}
READS_DEST = {'mad', 'ymacd', 'add'}
# the scheduler's condition/flag protocol (the vendor-reschedule glue emits these): p<k> = the k-th sub-unit of the
# same compound line; a cond with p- gates nothing (a flag observer); a plain-numbered cond/setflags line (the
# listing's per-instruction numbering) has no meaning in flat lines and stays a barrier
COND = re.compile(r'^cond\s+(!?)(\d{1,2}),\s*(p\d+|p-)\s*,\s*(p\d+|p-)$')
SETF = re.compile(r'^setflags\s+([1-5])\s*,\s*(p\d+)$')
SEP = '\t'                                             # a compound line: sub-units that must share one instruction


# MAC forms (measured exact 2026-10-28 / -29): register coefficient, and the immediate coefficient K (c1/c2/c3:
# 16/24/32 bits, read at byte C of the slot array) with and without W
MAC_FORMS = frozenset({'mac_p1w', 'mac_p1p2w', 'mac_p1p2', 'mac_p1p2wp2'} |
                      {f'{b}c{k}' for b in ('mac_p1w', 'mac_p1p2w', 'mac_p1p2', 'mac_p1p2wp2') for k in (1, 2, 3)})


def _native(mn, r):
    """the native ops (docs/vol2_dsp_core_isa/core_architecture.md §5, measured exact on the SYSTEM-8 master with re/dspnative.py 2026-10-28):
    r = the operand registers in text order -> (registers written, registers read), or None for an unknown op.
    Several write more than their D: recipseed / atanhsplit r(D), r(D+1) and rY; newton r(D), r(D+1), rY"""
    d = r[0]
    if mn in ('shl', 'shr', 'shrn'):                     # shl rD, rX, rK: K is the 4-bit shift, not a register
        return {d}, {r[1]}
    if mn in ('floor', 'ceil', 'sign'):
        return {d}, {r[1]}
    if mn in ('expsplit', 'log2split'):                  # rD and rY
        return {d, r[1]}, {r[1]}
    if mn in ('recipseed', 'atanhsplit'):                # rD, r(D+1), rY
        return {d, (d + 1) & 7, r[1]}, {r[1]}
    if mn == 'frexp':                                    # frexp rD, rX, rY: rD <- m, rY <- e
        return {d, r[2]}, {r[1]}
    if mn == 'newton':                                   # rD <- rD r(D+1); r(D+1) <- 2 - r(D+1) rY; rY <- r(D+1) rY
        return {d, (d + 1) & 7, r[1]}, {d, (d + 1) & 7, r[1]}
    if mn == 'add3':                                     # rD <- rD + rX + Y
        return {d}, set(r)
    if mn == 'sum8':                                     # rD <- rX + rY + rR
        return {d}, set(r[1:])
    if mn == 'mac_p1':                                   # rD <- rX rY + rW (one product)
        return {d}, set(r[1:])
    if mn in MAC_FORMS:                                  # rD <- (+-) rX rY + c rZ (+ rW), c a register or a #K
        return {d}, set(r[1:])
    if mn == 'sqrtsplit':                                # rY <- m, r(D+1) <- seed, r(D+3) <- sign 2^-k (2026-10-29)
        return {(d + 1) & 7, (d + 3) & 7, r[1]}, {r[1]}
    return None


NATIVE = {'shl', 'shr', 'shrn', 'floor', 'ceil', 'sign', 'expsplit', 'log2split', 'recipseed', 'atanhsplit', 'frexp',
          'newton', 'add3', 'sum8', 'sqrtsplit', 'mac_p1'} | MAC_FORMS
MAX_OPS, MAX_XFER = 3, 3
# op families (docs/vol2_dsp_core_isa/core_architecture.md §5.2-5.4), for the patterns of asm/bad_forms.txt (`family:minmax + family:minmax`)
B_FAMILY = {**{m: 'macp2' for m in MAC_FORMS},          # the MAC ops with a P2 term
            **{m: 'minmax' for m in ('min', 'max', 'minn', 'maxn', 'absx', 'absy')},
            **{m: 'e' for m in ('cmp', 'bic', 'divseed', 'ph_add', 'ph_sub', 'ph_abs', 'ph_clamp', 'ph_wrap', 'ph_tri',
                                'ph_mod2', 'ph_neg')},
            **{m: 'shift' for m in ('shl', 'shr', 'shrn', 'frexp')},
            **{m: 'sfu' for m in ('floor', 'ceil', 'sign', 'recipseed', 'expsplit', 'log2split', 'sqrtsplit',
                                  'atanhsplit')},
            **{m: 'abs' for m in ('absadd', 'subabs')}}

_TABLE = []
_ASSEMBLES = {}


def assembles(text):
    if text not in _ASSEMBLES:
        if not _TABLE:
            _TABLE.append(asm.Assembler(allow_inferred=True).table)
        _ASSEMBLES[text] = asm.Assembler(_TABLE[0], allow_inferred=True).assemble(text + '\n').ok
    return _ASSEMBLES[text]


def mem_key(addr):
    """the memory word an address reaches (dspcore.h rd / wr: banks 0, 1, 5 take 11 bits, IOMD 13)"""
    bank, off = addr >> 13, addr & 0x1FFF
    return bank, off & 0x7FF if bank in (0, 1, 5) else off


class Unit:
    __slots__ = ('i', 'text', 'kind', 'reg', 'addr', 'dest', 'dests', 'reads', 'barrier', 'idx', 'hset', 'b5', 'h',
                 'parts', 'is_cond', 'is_setflags', 'cc', 'neg', 'gates', 'group', 'ref',
                 'n_ops', 'n_xfer', 'n_cond', 'op_texts')

    def __init__(self, i, text):
        self.i, self.text = i, text
        self.barrier = False
        self.addr = None
        self.idx = self.hset = self.b5 = False
        self.h = None                          # the hidden register an indexed load reads / a hset writes
        self.parts = None                      # a compound line's sub-units (must share one instruction)
        self.is_cond = self.is_setflags = False
        self.cc = self.neg = self.group = None
        self.gates = []                        # cond: [gated part index | None, ...]
        self.ref = None                        # setflags: the part index whose flags it publishes
        self.n_ops = self.n_xfer = self.n_cond = 0
        self.op_texts = []
        if SEP in text:                        # compound: the co-located group (see the module docstring)
            self.parts = [Unit(i, s.strip()) for s in text.split(SEP) if s.strip()]
            for s in self.parts:
                if s.parts:
                    raise ValueError('nested compound: %r' % text)
                if s.hset:
                    raise ValueError('a hset shares no instruction: %r' % text)
            self.kind = 'op'
            self.reg = None
            # a setflags sub-unit is no barrier here: it is a reference-bearing T word, validated by _check_refs
            self.barrier = any(s.barrier for s in self.parts if not s.is_setflags)
            self.dests = set().union(*(s.dests for s in self.parts))
            self.reads = set().union(*(s.reads for s in self.parts))
            if self.barrier:                   # an unknown sub-unit: the whole compound is a barrier
                self.dest, self.dests, self.reads = None, set(), set(range(8))
            self.is_cond = any(s.is_cond for s in self.parts)
            self.is_setflags = any(s.is_setflags for s in self.parts)
            self.n_ops = sum(1 for s in self.parts if s.kind == 'op')
            self.n_xfer = sum(1 for s in self.parts if s.kind in ('ld', 'st') or s.is_setflags)
            self.n_cond = sum(1 for s in self.parts if s.is_cond)
            self.op_texts = [s.text for s in self.parts
                             if s.kind == 'op' and not s.is_cond and not s.is_setflags]
            self._check_refs()
            return
        m = COND.match(text)
        if m:                                  # a condition: gates parts of its own compound (p<k>)
            self.kind, self.is_cond = 'cond', True
            self.neg, self.cc = int(m.group(1) != ''), int(m.group(2))
            self.gates = [self._part(m.group(3)), self._part(m.group(4))]
            self.dest, self.dests, self.reads = None, set(), set()
            self.n_cond = 1
            return
        m = SETF.match(text)
        if m:                                  # X9bY: only meaningful inside a compound (the p-reference)
            self.kind, self.is_setflags = 'setflags', True
            self.group, self.ref = int(m.group(1)), self._part(m.group(2))
            self.dest, self.dests, self.reads = None, set(), set()
            self.n_xfer = 1
            self.barrier = True                # alone: the reference resolves in no instruction: the barrier law
            return
        m = IDX.match(text) or IDX5.match(text)
        if m:                                  # an indexed load (bank 0, or bank 5: b5): no static address
            self.kind, self.reg, self.idx, self.b5 = 'ld', int(m.group(1)), True, text.startswith('ldb5')
            self.h = 7 if text.startswith('ldb5h7') else 6
            self.dest, self.dests, self.reads = self.reg, {self.reg}, set()
            self.n_xfer = 1
            return
        m = HSET.match(text)
        if m:                                  # a hidden-register load: alone in its instruction, ordered only with
            self.hset, self.h = True, int(m.group(1))   # its register and the indexed loads, not a barrier
            self.kind, self.reg, self.dest, self.dests, self.reads = 'op', None, None, set(), {int(m.group(2))}
            self.n_ops = 1
            self.op_texts = [text]             # (the signature law keeps seeing it, as before)
            return
        m = XFER.match(text)
        if m:
            self.kind, self.reg, self.addr = m.group(1), int(m.group(2)), int(m.group(3), 16)
            self.dest = self.reg if self.kind == 'ld' else None
            self.dests = {self.dest} if self.kind == 'ld' else set()
            self.reads = set() if self.kind == 'ld' else {self.reg}
            self.n_xfer = 1
            return
        self.kind = 'op'
        mn = text.split()[0]
        regs = [int(r) for r in REG.findall(text)]
        if mn in ('cmp', 'f7') and regs and '|' not in text:
            # unit-B flag-family ops (isa.json alu_b / f_words): cmp writes no register (it is setflags' partner:
            # "flags of rD + Y, nothing written"); f7 is a section marker, no effect. Neither may claim a dest:
            # a false WAW would split the vendor's cmp-beside-its-op packing
            self.dest, self.dests = None, set()
            self.reads = set() if mn == 'f7' else set(regs[1:])
            self.n_ops = 1
            self.op_texts = [text]
            return
        if mn in NATIVE and regs and '|' not in text:
            self.dests, self.reads = _native(mn, regs)
            self.dest = regs[0]
            self.n_ops = 1
            self.op_texts = [text]
            return
        if mn.startswith('mac') and regs and '|' not in text:
            # the MAC unit's forms (isa.json, letter M): rD = sum of products; reads treated conservatively as ALL
            # registers on the line (coefficients, operand windows; some forms accumulate rD) - over-constraining
            # only costs scheduling freedom, never semantics
            self.dest, self.dests, self.reads = regs[0], {regs[0]}, set(regs)
            self.n_ops = 1
            self.op_texts = [text]
            return
        if mn not in OPS or not regs or '|' in text:
            self.barrier = True
            self.dest, self.dests, self.reads = None, set(), set(range(8))
            self.n_ops = 1
            return
        self.dest = regs[0]
        self.dests = {self.dest}
        self.n_ops = 1
        self.op_texts = [text]
        if mn in ('ph_wrap', 'ph_tri', 'ph_clamp'):      # `ph_wrap rD, r3, rY`: that r3 is part of the opcode
            regs = regs[:1] + regs[2:]
        self.reads = set(regs[1:]) | ({regs[0]} if mn in READS_DEST else set())

    @staticmethod
    def _part(text):
        return None if text == 'p-' else int(text[1:])

    def _check_refs(self):
        """a compound's p-references must name real sub-units: gates any numbered unit, setflags an op unit
        (only A/B/M ops produce the result flags X9bY reads, dspdec.h: only ops carry unit numbers)"""
        n = len(self.parts)
        for s in self.parts:
            for g in s.gates:
                if g is not None and not (0 <= g < n and not self.parts[g].is_cond):
                    raise ValueError('cond gate p%d outside the compound: %r' % (g, self.text))
            if s.is_setflags:
                t = self.parts[s.ref]
                if not (0 <= s.ref < n and t.kind == 'op' and not t.is_setflags):
                    raise ValueError('setflags reference p%d is not an op unit: %r' % (s.ref, self.text))

    def render(self, numbering, parts=None):
        """this unit's text with p-references resolved through numbering[id(part)] = the instruction unit number
        (`parts` of the owning compound: gates and references name sub-units by index)"""
        if self.barrier and not self.parts and parts is None:
            return self.text                   # verbatim: a black box (raw words with `.class`, bare cond/setflags)
        if self.parts:                          # aggregates is_cond / is_setflags: must branch before the leaves
            return ' | '.join(s.render(numbering, self.parts) for s in self.parts)
        if self.is_cond:
            return 'cond %s%d, %d, %d' % ('!' if self.neg else '', self.cc,
                                          *[numbering[id(parts[g])] if g is not None else 0 for g in self.gates])
        if self.is_setflags:
            return 'setflags %d, %d' % (self.group, numbering[id(parts[self.ref])])
        return self.text


def units_of(lines):
    out = []
    for x in lines:
        x = x.split(';')[0].strip()
        if not x or FILLER.match(x):
            continue
        out.append(Unit(len(out), x))
    return out


def _cond_groups(u):
    """the flag groups (cc >> 2) the unit's cond parts test"""
    return [s.cc >> 2 for s in (u.parts or [u]) if s.is_cond]


def _setflags_groups(u):
    """the flag groups the unit's setflags parts write"""
    return [s.group for s in (u.parts or [u]) if s.is_setflags]


def dependencies(units):
    """preds[j] = [(i, minimum distance)]"""
    n = len(units)
    preds = [[] for _ in range(n)]
    last_write = {}            # reg -> unit
    reads_since = {}           # reg -> [units] reading it since its last write
    last_store, loads_since = {}, {}
    barrier = None
    last_hset, any_store, idx_since = {}, None, {}      # per hidden register h6 / h7
    hset_src = {}                                        # h -> (the register its last hset read, that hset)
    last_setflags, conds_reading = {}, {}                # per flag group g: its last setflags / pending conds
    for j, u in enumerate(units):
        dep = {}

        def need(i, d):
            if i is not None and dep.get(i, -1) < d:
                dep[i] = d
        if u.barrier:
            for i in range(barrier + 1 if barrier is not None else 0, j):
                need(i, 1)
            if barrier is not None:
                need(barrier, 1)
        elif barrier is not None:
            need(barrier, 1)
        for g in _cond_groups(u):                        # cond: its group's last setflags is two instructions back,
            need(last_setflags.get(g), 2)                # the window a setflags computes lands at the end of i+1
            conds_reading.setdefault(g, []).append(j)
        for g in _setflags_groups(u):                    # one group's setflags keep their order, one apart; and no
            need(last_setflags.get(g), 1)                # cond that reads the group may sit behind the overwrite
            for c in conds_reading.get(g, ()):
                need(c, 0)
            conds_reading[g] = []
            last_setflags[g] = j
        for r in u.reads:
            lw = last_write.get(r)
            # LAT2 (probe): a load's or an SFU op's result used two instructions later, not the next one
            need(lw, 2 if LAT2 and lw is not None and (units[lw].kind == 'ld' or
                                                      units[lw].text.split()[0] in NATIVE) else 1)
        for w in u.dests:
            need(last_write.get(w), 1)
            for i in reads_since.get(w, ()):
                need(i, HSET_HOLD if units[i].hset else 0)
            # SYSTEM-1 (IDX-PROBE / WT-SLAVE5, 2026-11-05, docs/vol6_reference_designs_applications/mutable_memory.md §4.2): an indexed load uses the
            # register its hset named AS IT IS when the load runs: that register is not written before the last
            # indexed load of the hset (same instruction included)
            for h, (src, hj) in hset_src.items():
                if src == w:
                    need(hj, HSET_HOLD)
                    for i in idx_since.get(h, ()):
                        need(i, 1)
        if u.addr is not None:
            k = mem_key(u.addr)
            if u.kind == 'ld':
                need(last_store.get(k), 1)
            else:
                need(last_store.get(k), 1)
                for i in loads_since.get(k, ()):
                    need(i, 0)
        if u.idx:                              # any bank-0 word: after every bank-0 store, two after the hset
            if not u.b5:                       # (bank 5: a table nobody stores into)
                need(any_store, 1)
            need(last_hset.get(u.h), HSET_DIST)
        if u.kind == 'st' and u.addr >> 13 == 0:   # a bank-0 store after an indexed load of bank 0
            for i in idx_since.get(6, []):
                if not units[i].b5:
                    need(i, 0)
        if u.hset:                             # a new h: after the indexed loads that used the old one
            for i in idx_since.get(u.h, []):
                need(i, 1)
        dep.pop(j, None)
        preds[j] = list(dep.items())
        for r in u.reads:
            reads_since.setdefault(r, []).append(j)
        for w in u.dests:
            last_write[w] = j
            reads_since[w] = []
        if u.idx:
            idx_since.setdefault(u.h, []).append(j)
        if u.kind == 'st' and u.addr >> 13 == 0:   # the indexed loads read bank 0 only
            any_store = j
        if u.hset:
            last_hset[u.h], idx_since[u.h] = j, []
            hset_src[u.h] = (next(iter(u.reads)), j)
        for w in u.dests:                      # its register written: the hset's loads are all before (above)
            for h in [h for h, (src, _) in hset_src.items() if src == w and not u.hset]:
                del hset_src[h]
        if u.barrier:
            barrier = j
            for r in range(8):
                last_write[r] = j
                reads_since[r] = []
        if u.addr is not None:
            k = mem_key(u.addr)
            if u.kind == 'ld':
                loads_since.setdefault(k, []).append(j)
            else:
                last_store[k] = j
                loads_since[k] = []
    return preds


def op_signature(op_texts):
    """the form of a group of ops in one instruction: sorted (mnemonic, operand kind) with kind reg / imm / i32"""
    out = []
    for t in op_texts:
        mn = t.split()[0]
        out.append(f'{mn}:{"i32" if ":32" in t else "imm" if "#" in t else "reg"}')
    return tuple(sorted(out))


def signatures(scheduled):
    """Counter of the op groups (op_signature) that share an instruction in scheduled lines (texts joined by ' | ')"""
    import collections
    out = collections.Counter()
    for line in scheduled:
        if not line.strip() or line.startswith(';'):
            continue
        ops = [u.strip() for u in line.split('|') if u.strip().split()[0] not in ('ld', 'st', 'ldidx', 'ldb5', 'ldb5h7')]
        if len(ops) > 1:
            out[op_signature(ops)] += 1
    return out


def form_text(sig):
    """an op signature as asm/proven_forms.txt writes it: 'mad:reg + mul:imm'"""
    return ' + '.join(sig)


def parse_forms(text):
    """'mad:reg + mul:imm; add:imm + mov:i32' -> set of signatures"""
    return {tuple(sorted(x.strip() for x in f.split('+'))) for f in text.split(';') if f.strip()}


def candidate_forms(lines, proven):
    """op groups the device has not run that would shorten this program: [(signature, instructions saved alone,
    times used when every encodable group is allowed)], the proven-only length and the every-group length"""
    base = schedule(lines, proven)
    free = schedule(lines, None)
    used = {s: c for s, c in signatures(free).items() if s not in proven}
    out = []
    for sig, c in used.items():
        out.append((sig, len(base) - len(schedule(lines, proven | {sig})), c))
    Ins.allowed = proven
    return sorted(out, key=lambda x: (-x[1], -x[2])), len(base), len(free)


def load_bad(path=None):
    """op groups that hung the device (asm/bad_forms.txt): never fused, not even when every group is allowed"""
    return load_proven(path or os.path.join(HERE, 'bad_forms.txt'))


def load_bad_patterns(path=None):
    """asm/bad_forms.txt: one group per line, terms joined by ' + '; a term is `mnemonic:kind` (fnmatch wildcards:
    `mac_*:*`) or `family:NAME` (B_FAMILY). A group of ops is bad when some of its ops match every term"""
    path = path or os.path.join(HERE, 'bad_forms.txt')
    out = []
    if os.path.exists(path):
        for line in open(path):
            line = line.split('#')[0].strip()
            if line:
                out.append(tuple(t.strip() for t in line.split(' + ')))
    return out


def _term_matches(term, op):
    import fnmatch
    mn = op.split(':')[0]
    if term.startswith('family:'):
        return B_FAMILY.get(mn) == term[7:]
    return fnmatch.fnmatchcase(op, term)


def _pattern_matches(pattern, sig):
    """some distinct ops of sig match the pattern's terms, one each"""
    import itertools
    if len(pattern) > len(sig):
        return False
    return any(all(_term_matches(t, op) for t, op in zip(pattern, ops)) for ops in itertools.permutations(sig, len(pattern)))


_BADP = []


def is_bad(sig):
    """a group (op_signature) that asm/bad_forms.txt forbids"""
    if not _BADP:
        _BADP.append(load_bad_patterns())
    return any(_pattern_matches(p, sig) for p in _BADP[0])


def evidence_text(sig):
    """Roland's use of a group (asm/roland_forms.py), or '' without the local corpora"""
    try:
        import roland_forms
        return roland_forms.text(sig)
    except Exception:                                                   # noqa: BLE001
        return ''


def load_proven(path=None):
    """op groups proven on the device (asm/proven_forms.txt: one signature per line, ops joined by ' + ')"""
    path = path or os.path.join(HERE, 'proven_forms.txt')
    out = set()
    for line in open(path):
        line = line.split('#')[0].strip()
        if line:
            out.add(tuple(sorted(line.split(' + '))))
    return out


def _bank_name(addr):
    """as asm/s1rules.py bank()"""
    return {0x0: '0', 0x1: '1', 0x3: 'io', 0x5: '5', 0x6: '6', 0x7: 'e'}.get(addr >> 13, f'{addr >> 13:x}')


_BAD = []


def _bad():
    if not _BAD:
        _BAD.append(load_bad() if os.path.exists(os.path.join(HERE, 'bad_forms.txt')) else set())
    return _BAD[0]


def emit_text(ops, xf):
    """one instruction's text: units in list order, with every compound's cond/setflags p-references renumbered to
    the instruction's unit numbers (1-based: ops first, then transfers, the C word not counted - dspdec.h's L.units
    list; the scheduler's ops + xf order is the assembler's sort: unit_rank A/B/M 0, C 1, T 2)"""
    numbering, n = {}, 0
    for u in ops + xf:
        for s in (u.parts or [u]):
            if not s.is_cond:
                n += 1
                numbering[id(s)] = n
    return ' | '.join(u.render(numbering) for u in ops + xf)


class Ins:
    allowed = None                     # set of op signatures that may share an instruction (None: any)
    bad_forms = True                   # False: skip asm/bad_forms.txt - those are the SYSTEM-1/8 FUSE probe results,
                                       # not universal; a core whose own vendor programs pack a "bad" pair (the
                                       # MC-101 lift programs: mac_p1p2c2 | addxy, re-assembling words) runs by
                                       # its own measured law (dspresched.reschedule turns this off)
    one_bank5 = False                  # True: one bank-5 access per instruction, load or store (the SYSTEM-1 rule 5,
                                       # examples/system_1_jx/README.md §5; a load with a store of bank 5 was in
                                       # the half of C-S1JX's MAIN3 that hung the device)
    shapes = None                      # [(Counter of 'ld5' / 'st0' ..., number of ops)]: an instruction may only be
                                       # part of one of these (asm/s1rules.py proven_shapes); None: any

    def __init__(self):
        self.ops, self.xf = [], []

    def text(self):
        return ' | '.join([u.text for u in self.ops] + [u.text for u in self.xf])

    def emit(self):
        return emit_text(self.ops, self.xf)

    def _n_cond(self):
        return sum(x.n_cond for x in self.ops + self.xf)

    def fits(self, u):
        if not self._fits(u):
            return False
        if self.shapes is None or u.barrier or u.hset:
            return True
        if u.parts or u.is_cond or u.is_setflags or \
                any(x.parts or x.is_cond or x.is_setflags for x in self.ops + self.xf):
            return False               # the proven shapes are ops + ld/st shapes: a cond/flag unit is not one
        import collections
        acc = collections.Counter(f'{x.kind}{("5" if x.b5 else "0") if x.idx else _bank_name(x.addr)}'
                                  for x in self.xf + ([u] if u.kind not in ('op', 'cond', 'setflags') else []))
        ops = len(self.ops) + (u.kind == 'op')
        return any(ops <= p_ops and not (acc - p_acc) for p_acc, p_ops in self.shapes)

    def _fits(self, u):
        if u.barrier or u.hset:
            return not self.ops and not self.xf
        if any(x.hset for x in self.ops) or any(x.barrier for x in self.ops):
            return False
        if self._n_cond() + u.n_cond > 1:        # at most one condition word per instruction (the 0x190 quirk)
            return False
        if sum(x.n_xfer for x in self.ops + self.xf) + u.n_xfer > MAX_XFER:
            return False                         # transfer capacity: compounds sit in ops, their T words count too
        if u.is_cond:                            # the C word: no op, transfer and bank laws of its own
            return True
        if u.kind == 'op':
            if sum(x.n_ops for x in self.ops) + u.n_ops > MAX_OPS:
                return False
            texts = [t for x in self.ops for t in x.op_texts] + u.op_texts
            if len(texts) > 1:                   # asm/bad_forms.txt (signatures and patterns: families, wildcards):
                sig = op_signature(texts)        # never, whatever is allowed (on the cores that law measures: Ins.bad_forms)
                if self.bad_forms and is_bad(sig):
                    return False
                if self.allowed is not None:
                    return sig in self.allowed
            return True
        if u.is_setflags:                        # a T word with no address: the group law is in dependencies()
            return True
        xf = [x for x in self.ops + self.xf for x in ([x] if x.kind in ('ld', 'st') else x.parts or ())
              if x.kind in ('ld', 'st')]         # every transfer word in the instruction, compounds unpacked
        if u.idx and any(x.idx for x in xf):  # one indexed load per instruction: two in one (ldidx 0 | ldidx 1)
            return False                       # both read the second's word on the SYSTEM-1 (IDX-PROBE, §4.2)
        if u.b5:                               # an indexed bank-5 load: no other bank-5 access in the instruction
            return not any(x.b5 or (x.addr is not None and not x.idx and x.addr >> 13 == 5) for x in xf)
        if u.idx:                              # a bank-0 load: at most 2 per instruction with the literal ones
            return sum(1 for x in xf if x.kind == 'ld' and
                       ((x.idx and not x.b5) or (x.addr is not None and not x.idx and x.addr >> 13 == 0))) < 2
        if any(x.addr is not None and not x.idx and mem_key(x.addr) == mem_key(u.addr) for x in xf):
            return False
        bank = u.addr >> 13
        if bank == 5 and any(x.b5 for x in xf):
            return False
        if self.one_bank5 and bank == 5 and any(x.addr is not None and not x.idx and x.addr >> 13 == 5
                                                for x in xf):
            return False
        same = sum(1 for x in xf if x.addr is not None and x.kind == u.kind
                   and ((5 if x.b5 else 0) if x.idx else x.addr >> 13) == bank)
        return same < (2 if bank == 0 else 1)

    def add(self, u):
        (self.ops if u.kind == 'op' else self.xf).append(u)

    def remove(self, u):
        (self.ops if u.kind == 'op' else self.xf).remove(u)


MAC_ALT = True                                         # mad -> mac_p1 when that lets it share an instruction


def mac_alt(u):
    """`mad rD, rX, Y` as the MAC's `mac_p1 rD, rX, Y, rD` (rD <- rX Y + rD) and `mul rD, rX, Y` as
    `mac_p1 rD, rX, Y, #0` (the same values; docs/vol2_dsp_core_isa/core_architecture.md §5.4): the MAC unit beside A / B ops, as Roland's
    SYSTEM-1 programs do (class MA, a one-product MAC). None for any other unit"""
    if not MAC_ALT or u.kind != 'op':
        return None
    m = re.match(r'^mad r(\d), r(\d), (r\d|#\S+)$', u.text)     # Y a register or an immediate (Roland's S1:
    if m:                                                         # `mac_p1:imm + mul:reg` x80, asm/roland_forms.py)
        d, x, y = m.groups()
        return Unit(u.i, f'mac_p1 r{d}, r{x}, {y}, r{d}')
    m = re.match(r'^mul r(\d), r(\d), (r\d|#\S+)$', u.text)     # a product: rX Y + #0 (Roland's class MA:
    if m:                                                         # Y and W immediates, x67)
        d, x, y = m.groups()
        return Unit(u.i, f'mac_p1 r{d}, r{x}, {y}, #0.0')
    return None


def schedule(lines, allowed=None):
    """one-unit lines -> scheduled instruction texts (see the module docstring). allowed: the op groups that may
    share an instruction (load_proven(): the ones proven on the device); None = every encodable group"""
    Ins.allowed = allowed
    units = units_of(lines)
    n = len(units)
    if not n:
        return []
    preds = dependencies(units)
    succs = [[] for _ in range(n)]
    for j, ps in enumerate(preds):
        for i, d in ps:
            succs[i].append((j, d))
    height = [0] * n                                   # critical path: longest distance to the end
    for i in range(n - 1, -1, -1):
        height[i] = max((d + height[j] for j, d in succs[i]), default=0) + 1
    npred = [len(p) for p in preds]
    earliest = [0] * n
    at = [None] * n
    ready = [j for j in range(n) if not npred[j]]      # all predecessors placed
    out, done, c = [], 0, 0
    while done < n:
        ins = Ins()
        heap = [(-height[j], j) for j in ready if earliest[j] <= c]
        rest = [j for j in ready if earliest[j] > c]
        heapq.heapify(heap)
        later = []
        while heap:
            _, j = heapq.heappop(heap)
            u = units[j]
            # a predecessor in this same instruction is only allowed at distance 0
            if any(d >= 1 and at[i] == c for i, d in preds[j]):
                later.append(j)
                continue
            placed = False
            for cand in (u, mac_alt(u)):              # a mad that does not fit as an A op: on the MAC (mac_p1)
                if cand is None or not ins.fits(cand):
                    continue
                ins.add(cand)
                if assembles(ins.emit()):
                    units[j] = cand
                    placed = True
                    break
                ins.remove(cand)
            if not placed:
                later.append(j)
                continue
            at[j] = c
            done += 1
            for s_, d in succs[j]:
                npred[s_] -= 1
                earliest[s_] = max(earliest[s_], c + d)
                if not npred[s_]:
                    if earliest[s_] <= c:
                        heapq.heappush(heap, (-height[s_], s_))   # may still join this instruction
                    else:
                        rest.append(s_)
        if not ins.ops and not ins.xf and not later and rest:   # only waits (a hset's distance 2): one filler
            out.append('mov r0, r0')
            ready = rest
            c += 1
            continue
        if not ins.ops and not ins.xf:
            raise RuntimeError(f'scheduler stuck at instruction {c}: {[units[j].text for j in later[:4]]}')
        out.append(ins.emit())
        ready = later + rest
        c += 1
    return out


def count(lines):
    return sum(1 for x in lines if x.split(';')[0].strip())
