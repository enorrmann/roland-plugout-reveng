"""One test per defect the 2026-10-20 review found and fixed.

Each case is a word sequence taken from the corpus (or the spec) that the old
code got wrong. The check is the round trip -- disassemble, assemble, get the
same words back -- plus the text where the text itself was the defect.

    cd asm && python3 -m unittest discover -s tests
"""

import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import asm  # noqa: E402
import disasm  # noqa: E402
import isa  # noqa: E402

TABLE = isa.Table.load()
ASM = asm.Assembler(TABLE, allow_inferred=True)


def listing(words):
    text, report = disasm.program(words, TABLE, "regression")
    return text, report


def body_lines(text):
    return [l for l in text.splitlines() if l and not l.startswith((";", "."))]


def round_trips(test, words):
    text, report = listing(words)
    r = ASM.assemble(text)
    test.assertEqual(r.errors, [], text)
    test.assertEqual(r.words, words, text)
    return text, report


class RoundTripCases(unittest.TestCase):
    """the defects, each one a line that must come back identical"""

    def test_missing_isa_import_in_disassembler(self):
        # the unit-B nibble path reached isa.TableError without the import
        round_trips(self, [0x0A03, 0xD550, 0x0000])            # max r5, r5, #0@0:16

    def test_unit_b_keeps_bit_two_of_x_in_the_nibble(self):
        # X[2] lives in the nibble of a unit-B word (spec 5.1); the X field must
        # not clear it (codec.encode wrote the field over it)
        text, _ = round_trips(self, [0x0A03, 0xD550, 0x0000])
        self.assertIn("max r5, r5, #0@0:16", text)

    def test_setflags_keeps_its_condition_group(self):
        # X9bY: the group is X - 8 (spec 5.3). The old listing printed r(X & 7),
        # which lost the 8 and gave 'setflags r1' for both 9 and 1
        text, _ = round_trips(self, [0x1803, 0x2C0A, 0x99B1])
        self.assertIn("setflags 1, 1", text)

    def test_hset_uses_the_register_it_names(self):
        # the assembler chose the first hset variant (h4) for every hset
        text, _ = round_trips(self, [0x0B03, 0x4050, 0x0101])
        self.assertIn("hset h5", text)

    def test_hidden_register_value_is_integer_over_16384(self):
        # spec 9.0: h4 = 0x410000 / 16384 = 260, read at byte 2
        text, _ = round_trips(self, [0x1D06, 0x4022, 0x7FE0, 0xC17C, 0x4100, 0x0000])
        self.assertIn("hset h4, #260@2:24", text)

    def test_mac_coefficient_immediate_spec_4_4(self):
        # the spec's own worked example: Y at byte 2, the coefficient at byte
        # C + 8 = 8 (C = 0, bit 9 set: measured 2026-10-29, D8), W at byte 11
        words = [0x540C, 0x1C12, 0xAF1B, 0xAFE4, 0xCFE6, 0x7A2B, 0x3000, 0x0638,
                 0x063D, 0x2333, 0x33C4, 0xC008]
        text, _ = round_trips(self, words)
        self.assertIn("#1@2:16, #0.2@0, r7", text)

    def test_mac_coefficient_with_register_y_is_read_at_byte_c(self):
        # spec 4.4 "or at byte c when Y is a register": the coefficient is read
        # at the byte the C field names (6), not after Y
        words = [0x2B09, 0x2C8F, 0x6FE2, 0x7FE4, 0x5983, 0x0407, 0x0403, 0xA2AA, 0xAA00]
        text, report = round_trips(self, words)
        self.assertIn("#-0.16666603@6", text)
        self.assertEqual(report["raw"], 0)

    def test_two_macs_need_two_n_words(self):
        # class 0x45a holds MMBTTTNNIII...: the table had one N
        round_trips(self, [0x8B4F, 0x3454, 0x2518, 0xEEE6, 0xDFEA, 0x1FEC, 0x5FEE,
                           0x0016, 0x0002, 0x800D, 0x0222, 0x3000, 0x040D, 0x0442, 0x043A])

    def test_class_0x328_layout_is_absb_tt_rr(self):
        # the table had AABTT: the B word of the first two was an A, a transfer
        # word read as B had no mnemonic
        self.assertEqual(TABLE.classes[0x328].layout[:5], "ABTTR")
        round_trips(self, [0x6507, 0x28C4, 0x8C30, 0xCFE0, 0x1FE2, 0x0229, 0xC027])

    def test_class_0xe0_is_a_jump_with_its_slot_word(self):
        # spec 5.4b: `1c04 0090 1a10 0003` = jump (slot 0 = 0003) unless cond13
        text, _ = round_trips(self, [0x1C04, 0x0090, 0x1A10, 0x0003])
        self.assertIn("jmp .+3@0", text)

    def test_class_0x4aa_is_known(self):
        # 12 corpus instances of 0x4aa had no class at all
        self.assertIn(0x4AA, TABLE.classes)

    def test_register_coefficient_with_bit_nine_clear(self):
        # the mac_p1 family with bit 9 clear decoded to nothing (143 instances)
        round_trips(self, [0x0807, 0x4D24, 0xB4A7, 0x3000, 0x051E, 0xB800, 0x0000])

    def test_free_bits_are_restored_per_word(self):
        # `.free` used to apply one mask to every word: a bit of the B word
        # leaked into the MAC's N word
        round_trips(self, [0x2808, 0x1652, 0xDF2A, 0x2FE6, 0x0014, 0x4200, 0x3000, 0x0611])

    def test_unread_stream_words_are_stated_with_slot(self):
        # a stream word that no operand reads is kept by `.slot @k`
        text, _ = round_trips(self, [0x0904, 0x1050, 0x2800, 0xABCD])
        self.assertIn(".slot @1 abcd", text)

    def test_immediate_text_reads_back_to_the_same_bits(self):
        # 0.2 is the 24-bit field 233333 (its RAW word is 23333333): the text must
        # be the short decimal, not raw.233333
        text, _ = round_trips(self, [0x540C, 0x1C12, 0xAF1B, 0xAFE4, 0xCFE6, 0x7A2B,
                                     0x3000, 0x0638, 0x063D, 0x2333, 0x33C4, 0xC008])
        self.assertNotIn("raw.", text)

    def test_truncated_tail_is_kept(self):
        # the dump ends inside an instruction: its words are kept, not dropped
        text, report = listing([0x0904, 0x1430])
        round_trips(self, [0x0904, 0x1430])
        self.assertIn(".words 0904 1430", text)

    def test_length_zero_header_keeps_the_rest(self):
        text, _ = listing([0x0000, 0x3C01])
        self.assertIn(".words 0000 3c01", text)

    def test_001f_is_one_word_barrier_and_does_not_desync(self):
        # 0x001F is a 1-word barrier, not a 31-word class-0 instruction;
        # walking it as len=31 used to desynchronize seg0001..4/25/28/42.
        words = [0x0001, 0x001F, 0x0902, 0x8042]
        text, report = round_trips(self, words)
        self.assertIn(".words 001f", text)
        self.assertIn("sum8", text)
        self.assertEqual(report["decoded"], 2)

    def test_tapreq_h4_h6_h7_and_tapreq1_roundtrip(self):
        # 0xa8/0xaa/0xab (3-word) and 0x9c..0x9f (1-word) delay-tap requests (R < 8)
        for op, mn in ((0x6A80, "tapreq_h4"), (0x6A90, "tapreq"),
                       (0x6AA0, "tapreq_h6"), (0x6AB0, "tapreq_h7"),
                       (0x69C0, "tapreq1_h4"), (0x69D0, "tapreq1_h5"),
                       (0x69E0, "tapreq1_h6"), (0x69F0, "tapreq1_h7")):
            text, report = round_trips(self, [0x0C02, op])
            self.assertIn(mn, text)
            self.assertEqual(report["raw"], 0)
        # R >= 8 on 0x9c is st_dspm9c (DSP6/DSPM 4x4 hardware write); 0x9e..0x9f remain raw
        text, report = round_trips(self, [0x0C02, 0xE9C0])
        self.assertIn("st_dspm9c r6, 0", text)
        self.assertEqual(report["raw"], 0)
        text, report = listing([0x0C02, 0xE9E0])
        self.assertEqual(report["raw"], 1)

    def test_0x1d8_ccc_and_hset_h6_before_jmp(self):
        # 0x1D8 is CCC (not CCCCC): 3b04 00f8 1710 4044 must decode cleanly
        text, report = round_trips(self, [0x3B04, 0x00F8, 0x1710, 0x4044])
        self.assertEqual(report["raw"], 0)
        self.assertIn("hset h5, r4", text)
        # 0x4094 in C position is hset h6, #imm16@4, NOT jmp (tag=9 collision)
        text, report = round_trips(self, [0x0B03, 0x4090, 0x0110])
        self.assertIn("hset h6", text)
        self.assertNotIn("jmp", text)
        text, _ = round_trips(self, [0x8E8F, 0x140B, 0x550B, 0x4094, 0x8FE6, 0xCFE8,
                                     0x0FEA, 0x4FEC, 0x0001, 0x0005, 0x0110,
                                     0x20F0, 0x2100, 0x2521, 0x2531])
        self.assertIn("hset h6", text)
        self.assertNotIn("jmp", text)

    def test_pow2_and_bank0_bank1_indexed_roundtrip(self):
        for op, mn in ((0x0F10, "pow2_lo"), (0x0F20, "pow2"),
                       (0x0200, "ldidx_h4"), (0x8200, "stidx_h4"),
                       (0x0240, "ldidx_h5"), (0x8240, "stidx_h5"),
                       (0x02C0, "ldidx_h7"), (0x82C0, "stidx_h7"),
                       (0x0600, "ldb1idx_h4"), (0x8600, "stb1idx_h4"),
                       (0x0640, "ldb1idx_h5"), (0x8640, "stb1idx_h5"),
                       (0x0680, "ldb1idx_h6"), (0x8680, "stb1idx_h6")):
            text, report = round_trips(self, [0x0C02, op])
            self.assertIn(mn, text)
            self.assertEqual(report["raw"], 0)


class Policy(unittest.TestCase):
    """the table and the layout rules, as the review left them"""

    def test_no_odd_class_ids_in_table(self):
        # Header bit 5 (class bit 0) is 0 on 100% of real MC-101 instructions;
        # the only odd classes previously present (0x2ff, 0x37f) were 0x001F
        # desynchronization artifacts from seg0002.
        odd = [hex(c) for c in sorted(TABLE.classes) if c & 1]
        self.assertEqual(odd, [])

    def test_unit_a_with_destination_eight_or_more_is_not_mov(self):
        # D >= 8 is the special A form r(D-8) <- X + Y + r[op] (spec 6.1, measured
        # 2026-10-20 on the device). The old table read 0x8042 as `mov r0, r2`.
        text, report = listing([0x0902, 0x8042])
        self.assertNotIn("mov r0, r2", text)
        self.assertIn("sum8", text)

    def test_wrong_bit_pattern_is_refused_not_guessed(self):
        r = ASM.assemble(".class 0x0040\n.free @1 0x0004\nmac_p1w2 r0, r0, r1, r0")
        self.assertFalse(r.ok)

    def test_slot_directive_refuses_a_word_a_read_uses(self):
        r = ASM.assemble(".class 0x0048\n.slot @0 1234\nmul r1, r0, #0.5@0:32")
        self.assertFalse(r.ok)


if __name__ == "__main__":
    unittest.main()
