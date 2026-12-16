"""Tests for the closed-form silicon class-ROM header synthesizer (isa.py / asm.py)."""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import asm
import isa

TABLE = isa.Table.load()


class SynthesizerLaw(unittest.TestCase):

    def test_k1_through_k5_landmarks(self):
        cases = [
            ("", 0x000),
            ("M", 0x040),
            ("A", 0x048),
            ("B", 0x050),
            ("C", 0x058),
            ("T", 0x060),
            ("MM", 0x080),
            ("TT", 0x0F0),
            ("MMB", 0x100),
            ("TTT", 0x1F0),
            ("MMMC", 0x200),
            ("MMAC", 0x208),
            ("MAAC", 0x240),
            ("AAAC", 0x2C8),
            ("AABB", 0x2D0),
            ("TTTT", 0x3C0),
            ("MMMBC", 0x400),
            ("MMBBT", 0x440),
            ("MABTT", 0x4C0),
            ("MABTTTTT", 0x4C6),
            ("MATTTTTT", 0x4E6),
            ("AAACT", 0x570),
            ("AABTTTTT", 0x5A6),
            ("AATTT", 0x5C0),
            ("ABCCT", 0x600),
            ("ATTTT", 0x638),
            ("BBBBB", 0x680),
            ("BCTTT", 0x6E8),
            ("TTTTT", 0x720),
            ("TTTTTTTT", 0x726),
        ]
        for units, expected_cls in cases:
            self.assertEqual(isa.synthesize_class(units), expected_cls, units)
            self.assertEqual(isa.synthesize_layout(expected_cls), units, hex(expected_cls))

    def test_exclusion_predicate(self):
        # Excluded: (#M+#A >= 4) or (#M+#A == 3 and #C == 0)
        for bad in ("MMM", "MMA", "MAA", "AAA", "MMMM", "AAAA", "MMAT", "AAAB", "AAAT", "MMMMM", "AAAAA", "MMATT"):
            self.assertIsNone(isa.synthesize_class(bad), bad)
        # Allowed: (#M+#A == 3 and #C >= 1)
        for good in ("MMMC", "MMAC", "MAAC", "AAAC", "MMMBC", "MMACT", "AAACT"):
            self.assertIsNotNone(isa.synthesize_class(good), good)

    def test_bits_7_6_alias_below_0x400_and_bit5_ignored(self):
        for off in (0, 2, 4, 6):
            self.assertEqual(isa.synthesize_layout(0x048 + off), "A")
            self.assertEqual(isa.synthesize_layout(0x110 + off), "MMT")
            self.assertEqual(isa.synthesize_layout(0x2F8 + off), "AATT")
        # Bit 5 (cls & 1) ignored on silicon
        self.assertEqual(isa.synthesize_layout(0x049), "A")
        self.assertEqual(isa.synthesize_layout(0x4E7), "MATTTTTT")

    def test_unmapped_gaps_and_0x014_removed(self):
        self.assertNotIn(0x014, TABLE.classes)
        self.assertIsNone(isa.synthesize_layout(0x014))
        for gap_cls in (0x008, 0x038, 0x640, 0x678, 0x728, 0x9999):
            self.assertIsNone(isa.synthesize_layout(gap_cls), hex(gap_cls))


class AssemblerSynthesis(unittest.TestCase):

    def test_assembles_unseen_hardware_bundles_without_isa_entry(self):
        a = asm.Assembler(TABLE)
        # 0x4e6 = MATTTTTT (unseen in vendor firmware, silicon-verified live)
        self.assertNotIn(0x4E6, TABLE.classes)
        r = a.assemble(
            "mac_p1w2 r3, r0, #0.5@2:16, r2 | addxy r4, r0, r1 | "
            "ld r5, [0010] | ld r6, [0011] | ld r7, [0012] | "
            "st r0, [0013] | st r1, [0014] | st r2, [0015]"
        )
        self.assertTrue(r.ok, r.errors)
        self.assertEqual(r.words[0] >> 5, 0x4E6)
        self.assertEqual(r.words[0] & 0x1F, len(r.words))

        # 0x726 = TTTTTTTT (8 transfers, unseen in vendor firmware, silicon-verified)
        self.assertNotIn(0x726, TABLE.classes)
        r2 = a.assemble(" | ".join("ld r%d, [%04x]" % (i, 0x0010 + i) for i in range(8)))
        self.assertTrue(r2.ok, r2.errors)
        self.assertEqual(r2.words[0] >> 5, 0x726)
        self.assertEqual(r2.words[0] & 0x1F, len(r2.words))

    def test_synthesize_only_mode_bypasses_isa_classes(self):
        a = asm.Assembler(TABLE, synthesize_only=True)
        r = a.assemble("addxy r3, r0, r1")
        self.assertTrue(r.ok, r.errors)
        self.assertEqual(r.words, [0x0902, 0x3C01])

        r2 = a.assemble("mul r3, r0, r1 | bic r4, r0, r1 | ld r5, [0010] | ld r6, [0011]")
        self.assertTrue(r2.ok, r2.errors)
        self.assertEqual(r2.words[0] >> 5, isa.synthesize_class("ABTT"))

    def test_disasm_synthesize_fallback_decodes_unseen_classes(self):
        import disasm
        a = asm.Assembler(TABLE, synthesize_only=True)
        r = a.assemble("ld r0, [0010] | ld r1, [0011] | ld r2, [0012] | ld r3, [0013] | "
                       "ld r4, [0014] | ld r5, [0015] | ld r6, [0016] | ld r7, [0017]")
        self.assertTrue(r.ok, r.errors)
        # Default (synthesize=False) keeps 0x726 raw since it is absent from isa.json
        _, rep0 = disasm.program(r.words, TABLE)
        self.assertEqual(rep0["raw"], 1)
        # synthesize=True decodes 0x726 cleanly via the closed-form ROM
        txt, rep1 = disasm.program(r.words, TABLE, synthesize=True)
        self.assertEqual(rep1["decoded"], 1)
        self.assertIn("ld r7, [0017]@7", txt)


if __name__ == "__main__":
    unittest.main()
