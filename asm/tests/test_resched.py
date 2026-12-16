"""Scheduler extension for conditions and flags (dspsched COND/SETF protocol) and the vendor-reschedule glue.

Offline proofs (no device, no cargo):

* the compound Unit protocol: p<k> references, gate/reference validation, capacity counts, renumbered emission;
* the flag law in dependencies(): setflags -> cond distance 2, setflags -> setflags distance 1,
  cond -> later setflags of the same group;
* the glue's co-location law (cond gates, setflags reference, snapshot reader/writer merges);
* the full words -> schedule -> words pipeline on vendor programs: structure and re-decode consistency
  (the bit-exact golden replay of the rescheduled programs runs on the mc-1r1 rig: tools/lift32_resched.py).

    python3 -m pytest tests/test_resched.py -q
"""

import os
import re
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import asm            # noqa: E402
import dspsched       # noqa: E402
import dspresched     # noqa: E402
import isa            # noqa: E402

TABLE = isa.Table.load()
SEP = dspsched.SEP


def insn_of(texts, needle):
    for i, t in enumerate(texts):
        if needle in t:
            return i
    raise AssertionError('%r not scheduled' % needle)


class Protocol(unittest.TestCase):
    def test_cond_leaf(self):
        u = dspsched.Unit(0, 'cond !13, p0, p-')
        self.assertTrue(u.is_cond)
        self.assertTrue(u.neg)
        self.assertEqual(u.cc, 13)
        self.assertEqual(u.gates, [0, None])
        self.assertEqual(u.n_cond, 1)

    def test_compound_counts_and_refs(self):
        u = dspsched.Unit(0, SEP.join(['addxy r1, r2, #0', 'cmp r1, r0, -r2', 'setflags 3, p1',
                                       'ld r4, [00a5]']))
        self.assertEqual((u.n_ops, u.n_xfer, u.n_cond), (2, 2, 0))
        self.assertFalse(u.barrier)                      # a setflags part is no barrier in a compound
        self.assertIn(1, u.dests)                        # addxy writes r1
        self.assertFalse(u.parts[1].dests)               # cmp writes no register (setflags' partner)

    def test_bare_setflags_is_a_barrier(self):
        self.assertTrue(dspsched.Unit(0, 'setflags 3, p0').barrier)

    def test_bad_references_raise(self):
        with self.assertRaises(ValueError):              # gate outside the compound
            dspsched.Unit(0, SEP.join(['addxy r1, r2, #0', 'cond !13, p5, p-']))
        with self.assertRaises(ValueError):              # setflags referencing a transfer, not an op
            dspsched.Unit(0, SEP.join(['ld r4, [00a5]', 'setflags 3, p0']))

    def test_emit_renumbers(self):
        """the compound's p-references become the instruction's final unit numbers: ops (A B M) first, then transfers"""
        ins = dspsched.Ins()
        ins.add(dspsched.Unit(0, SEP.join(['addxy r1, r2, #0', 'mul r3, r1, r2', 'cond !13, p1, p-'])))
        ins.add(dspsched.Unit(1, 'ld r4, [00a5]'))
        self.assertEqual(ins.emit(),
                         'addxy r1, r2, #0 | mul r3, r1, r2 | cond !13, 2, 0 | ld r4, [00a5]')
        ins2 = dspsched.Ins()
        ins2.add(dspsched.Unit(0, SEP.join(['cmp r1, r0, -r2', 'setflags 3, p0'])))
        ins2.add(dspsched.Unit(1, 'ld r5, [c1f7]'))      # the setflags reference follows the ops, at unit 1
        self.assertEqual(ins2.emit(), 'cmp r1, r0, -r2 | setflags 3, 1 | ld r5, [c1f7]')


class FlagLaw(unittest.TestCase):
    """the window a setflags computes lands at the end of the next instruction (dsp-model exec):
    a cond of that group is readable from setflags + 2 on"""

    def setUp(self):
        self.maxDiff = None
        self.w = 'addxy r1, r1, #0\tsubxy r4, r4, #0\tcmp r1, r0, -r2\tcond !13, p1, p-\tsetflags 3, p2'
        self.c = 'mul r6, r6, r6\tcond !13, p0, p-'      # reads group 3 (cc 13 >> 2 == 3)

    def tearDown(self):
        dspsched.MAX_OPS, dspsched.MAX_XFER = 3, 3

    def schedule(self, lines):
        dspsched.MAX_OPS, dspsched.MAX_XFER = 4, 6       # the vendor cores' proven packing
        return dspsched.schedule(lines)

    def test_setflags_to_cond_distance_two(self):
        texts = self.schedule([self.w, self.w, self.c])
        producers = [i for i, t in enumerate(texts) if 'setflags' in t]
        self.assertGreaterEqual(producers[1], producers[0] + 1)     # one group's producers keep their order
        reader = max(i for i, t in enumerate(texts) if 'mul r6, r6, r6 | cond' in t)
        self.assertGreaterEqual(reader, producers[-1] + 2)

    def test_cond_before_same_group_setflags(self):
        texts = self.schedule([self.c, self.w])
        self.assertLessEqual(insn_of(texts, 'mul r6, r6, r6 | cond'), insn_of(texts, 'setflags'))

    def test_max_one_cond_per_instruction(self):
        a = 'mul r1, r2, r3\tcond !13, p0, p-'
        b = 'mul r4, r5, r5\tcond !9, p0, p-'
        texts = self.schedule([a, b])
        self.assertTrue(all(t.count('cond') <= 1 for t in texts), texts)

    def test_plain_numbered_cond_stays_a_barrier(self):
        u = dspsched.Unit(0, 'cond !13, 2, 0')
        self.assertTrue(u.barrier)


class Glue(unittest.TestCase):
    def test_vendor_line_is_one_compound(self):
        line = 'addxy r1, r1, #0 | subxy r4, r4, #0 | cmp r1, r0, -r2 | cond !13, 2, 0 | setflags 3, 3'
        out = dspresched.sched_lines_of(line)
        self.assertEqual(len(out), 1)
        parts = out[0].split(SEP)
        self.assertEqual(len(parts), 5)
        self.assertIn('cond !13, p1, p-', parts)          # gate unit 2 = subxy = part 1
        self.assertIn('setflags 3, p2', parts)            # reference unit 3 = cmp = part 2

    def test_snapshot_reader_merges_writer(self):
        """units read registers as the instruction starts: a reader merges with every same-instruction writer
        (a store reads its register's old value; a load's write is a WAW the scheduler's distance-1 law orders)"""
        self.assertEqual(len(dspresched.sched_lines_of('addxy r1, r2, #0 | st r1, [00a5]')), 1)
        self.assertEqual(len(dspresched.sched_lines_of('mul r3, r1, r2 | ld r1, [00a5]')), 1)   # mul reads r1: the load
        self.assertEqual(len(dspresched.sched_lines_of('addxy r1, r2, #0 | ld r1, [00a5]')), 2)  # WAW: scheduler law

    def test_two_writers_stay_separate(self):
        out = dspresched.sched_lines_of('addxy r1, r2, #0 | mul r1, r2, r3')
        self.assertEqual(len(out), 2)                     # WAW: the scheduler's distance-1 law orders them

    def test_capacity_guard(self):
        line = ' | '.join('addxy r%d, r2, #0' % (d % 8 + 1) for d in range(5))
        with self.assertRaises(ValueError):               # 5 ops > max_ops
            dspresched.sched_lines_of(line)


_VENDOR_SDRAM1 = os.environ.get(
    'MC101_SDRAM1',
    os.path.join(os.path.dirname(os.path.dirname(HERE)), '..', 'mc-101-re', 'vendor',
                 'mc101_sys_v182', 'extracts', 'RPG69_C1A', 'sdram1.bin'),
)


@unittest.skipUnless(os.path.exists(_VENDOR_SDRAM1), 'vendor sdram image not present')
class VendorReschedule(unittest.TestCase):
    """words -> schedule -> words on the real programs: the result re-decodes cleanly (the golden
    replay, which pins the semantics, runs on the mc-1r1 rig)"""

    @classmethod
    def setUpClass(cls):
        sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(HERE)), '..', 'mc-1r1', 'tools'))
        try:
            from gen_prog_golden import program_insns
            cls.insns = program_insns(1054)
        except ImportError:
            raise unittest.SkipTest('mc-1r1/tools/gen_prog_golden.py not reachable')

    def test_reschedule_redecodes(self):
        words = [w for x in self.insns for w in x]
        new, rep = dspresched.reschedule(words, TABLE)
        self.assertGreater(rep['instructions'], 80)       # the scheduler's programs differ from the vendor packing
        import disasm
        txt, r2 = disasm.program(new, TABLE, 'vendor')
        self.assertFalse(r2.get('reassembly'))          # everything re-assembles
        conds = len(re.findall(r'\bcond\b', txt))
        setfs = len(re.findall(r'\bsetflags\b', txt))
        # 17 -> 18: 2026-12-13 silicon-verified class-ROM layout fix (0x0d0 BC)
        # decodes one more program that stayed verbatim under heuristic AA — its cond now counts
        self.assertEqual(conds, 18)                       # the family's conditions and flag publishes survive
        self.assertEqual(setfs, 17)


if __name__ == '__main__':
    unittest.main()
