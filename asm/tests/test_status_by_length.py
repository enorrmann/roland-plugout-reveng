"""Per-length class status: the 2026-12-10 isa.json grammar (task_G9_5 audit).

isa.json class entries carry an optional `status_by_length`: {body length:
status}, keyed exactly like `pattern`. The class `status` stays the default
for every length the object does not name, so class-level-only entries behave
exactly as before (byte-identical listings). The grammar refines the SCOPE of
a certification, never the ladder:

* the disasm honesty floor reads the (class, length) status with fallback to
  the class status (`ClassDef.status_for`),
* `isa.ALLOWED_TRANSITIONS` is the partition law: raw -> inferred/fitted,
  inferred/fitted -> measured, NEVER raw -> measured in one step,
* the 0x3b0 regression fixture (audit of FIT session 3, task_G9_5): the
  probe3 record certified 0x3b0/len6 12/12 and REFUTED the program-context
  transfer at len5 (4/12) and len7 (1/12); the real corpus lines below prove
  that the class-level promotion FAILS the law (it lists len5/len7 lines
  measured, a raw -> measured step) while per-length status lifts len6 only.

    python3 tests/test_status_by_length.py
"""

import json
import os
import re
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import disasm  # noqa: E402
import isa  # noqa: E402
import asm  # noqa: E402

ISA_PATH = os.path.join(os.path.dirname(HERE), "isa.json")
TABLE = isa.Table.load()


# ---------------------------------------------------------------------------
# the 0x3b0 fixture: real loader-catalog lines (segment 49 / 42 / 4), one per
# fitted body length; observed listing status at class status `inferred`
# (len5: inferred, len6: inferred, len7: raw - the reassembly self-check).
# ---------------------------------------------------------------------------
CLS_3B0 = 0x3b0
LINE_LEN5 = [0x7606, 0x1920, 0x1010, 0x9FE0, 0x1DB1, 0xA060]
LINE_LEN5_TEXT = "cond !12, 2, 0 | cond 8, 1, 0 | st r1, [a060]@0 | ldb5h7 r1, 1"
LINE_LEN6 = [0x7607, 0x00D0, 0x0831, 0x1FE0, 0x0FE2, 0x2169, 0xA006]
LINE_LEN7 = [0x7608, 0x40D0, 0x0910, 0xFFF2, 0xFFF4, 0x0464, 0x20CB, 0x30DB]


def table_with(cls_key="0x3b0", drop=False, **entry_updates):
    """the real table with class `cls_key`'s entry updated (None removes a
    key), or the whole entry removed (drop=True: the baseline law - a class
    the table does not have: its words decode raw)"""
    data = json.load(open(ISA_PATH))
    if drop:
        data["classes"].pop(cls_key, None)
        entry = {}
    else:
        entry = data["classes"][cls_key]
    for key, value in entry_updates.items():
        if value is None:
            entry.pop(key, None)
        else:
            entry[key] = value
    path = os.path.join(tempfile.mkdtemp(prefix="isatab-"), "isa.json")
    with open(path, "w") as fh:
        json.dump(data, fh)
    return isa.Table.load(path)


def listing_status(table, words):
    """the status tag `disasm.program` prints for this one-instruction
    program - the line-level law, including the reassembly self-check that
    keeps an un-reproducible line `raw`"""
    text, _ = disasm.program(words, table, "fixture")
    want = " ".join("%04x" % w for w in words)
    for line in text.splitlines():
        m = re.search(r";\s+\((\w+)\)\s+(%s)\s*$" % re.escape(want), line.strip())
        if m:
            return m.group(1)
    raise AssertionError("no listing line for %s" % want)


# ---------------------------------------------------------------------------
# grammar: parsing, fallback, serialization
# ---------------------------------------------------------------------------

class Grammar(unittest.TestCase):

    def test_fallback_law(self):
        """status_for(): the named length's status, else the class status"""
        t = table_with(status_by_length={"6": "measured"})
        c = t.classes[CLS_3B0]
        self.assertEqual(c.status, "inferred")          # class default untouched
        self.assertEqual(c.status_for(6), "measured")   # per-length scope
        self.assertEqual(c.status_for(5), "inferred")   # fallback law
        self.assertEqual(c.status_for(7), "inferred")
        self.assertEqual(c.status_for(99), "inferred")

    def test_class_level_only_entries_unchanged(self):
        """the compatibility law: every entry WITHOUT status_by_length answers
        its class status for every length - grammar-only = zero behavior
        change; entries that use the grammar are the named exceptions"""
        named = {cls for cls, c in TABLE.classes.items()
                 if c.status_by_length is not None}
        for cls, c in TABLE.classes.items():
            if cls in named:
                continue
            for body_len in (1, 5, 6, 7, 8, 14, 31):
                self.assertEqual(c.status_for(body_len), c.status)

    def test_live_table_0x3b0_promotion(self):
        """the live table records the 2026-12-10 promotion: 0x3b0/len6 is
        per-length measured (probe3 12/12), len5 (4/12) / len7 (1/12) stay
        inferred - the refuted lengths keep the class floor"""
        c = TABLE.classes[CLS_3B0]
        self.assertEqual(c.status, "inferred")
        self.assertEqual(c.status_by_length, {6: "measured"})
        self.assertEqual(listing_status(TABLE, LINE_LEN6), "measured")
        self.assertEqual(listing_status(TABLE, LINE_LEN5), "inferred")
        self.assertEqual(listing_status(TABLE, LINE_LEN7), "inferred")

    def test_serialization_round_trip(self):
        """mixed-status entries survive json.dump -> json.load -> Table.load,
        byte-identical re-serialization, and per-length reads"""
        data = json.load(open(ISA_PATH))
        entry = data["classes"]["0x3b0"]
        entry["status_by_length"] = {"5": "measured", "6": "fitted", "7": "raw"}
        text = json.dumps(data)
        re_data = json.loads(text)
        self.assertEqual(json.dumps(re_data), text)     # byte-identical
        path = os.path.join(tempfile.mkdtemp(prefix="isatab-"), "isa.json")
        with open(path, "w") as fh:
            fh.write(text)
        t = isa.Table.load(path)                        # validates
        c = t.classes[CLS_3B0]
        self.assertEqual(c.status, "inferred")
        self.assertEqual(c.status_for(5), "measured")
        self.assertEqual(c.status_for(6), "fitted")
        self.assertEqual(c.status_for(7), "raw")
        self.assertEqual(c.status_for(4), "inferred")   # unnamed length

    def test_validation(self):
        """the table refuses per-length nonsense: unknown status, a length the
        class cannot hold, an empty object"""
        with self.assertRaises(isa.TableError):
            table_with(status_by_length={"6": "proven"})
        with self.assertRaises(isa.TableError):
            table_with(status_by_length={"9": "measured"})   # not a 0x3b0 length
        with self.assertRaises(isa.TableError):
            table_with(status_by_length={})
        # a legal entry validates
        table_with(status_by_length={"6": "measured"})


# ---------------------------------------------------------------------------
# the honesty floor is per (class, length)
# ---------------------------------------------------------------------------

class Floor(unittest.TestCase):

    def setUp(self):
        self.per_len = table_with(status_by_length={"6": "measured"})

    def test_measured_length_emits_bare(self):
        """len6 (probe-certified): the floor stops at the units' own status -
        the line is listed bare, no inferred demotion"""
        plain = table_with(status_by_length=None)      # the class-level-only entry
        self.assertEqual(listing_status(plain, LINE_LEN6), "inferred")
        self.assertEqual(listing_status(self.per_len, LINE_LEN6), "measured")

    def test_other_lengths_keep_the_class_floor(self):
        """len5/len7 (refuted): the class status floors them - inferred, and
        the raw line stays raw; a per-length certification moves them zero"""
        self.assertEqual(listing_status(self.per_len, LINE_LEN5), "inferred")
        self.assertEqual(listing_status(self.per_len, LINE_LEN7), "inferred")

    def test_per_length_narrows_a_class_status_too(self):
        """scope, both directions: class measured with len5 named inferred
        floors the len5 line at inferred (a floor is never a weakening)"""
        t = table_with(status="measured", status_by_length={"5": "inferred"})
        self.assertEqual(listing_status(t, LINE_LEN5), "inferred")
        self.assertEqual(listing_status(t, LINE_LEN6), "measured")

    def test_allow_inferred_policy_per_length(self):
        """the emitter policy rides the units: a bare-measured len6 line (no
        inferred floor) assembles with allow_inferred=False; the same words
        listed at the inferred floor round-trip under allow_inferred=True
        (the disasm self-check law)"""
        line = disasm.disassemble_insn(self.per_len, LINE_LEN6)
        r = asm.Assembler(self.per_len, allow_inferred=False).assemble(line.text)
        self.assertEqual(r.errors, [])
        self.assertEqual(r.words, LINE_LEN6)
        lax = asm.Assembler(self.per_len, allow_inferred=True)
        for words in (LINE_LEN5, LINE_LEN6):
            dec = disasm.disassemble_insn(self.per_len, words)
            self.assertTrue(disasm.assembles_to(self.per_len, dec.text, words,
                                                dec.free, slots=dec.slots))


# ---------------------------------------------------------------------------
# the 0x3b0 regression (audit of FIT session 3, task_G9_5):
# a class-level promotion that touches the refuted lengths FAILS the
# partition law; per-length status is the green path (len6 only)
# ---------------------------------------------------------------------------

class Audit0x3b0(unittest.TestCase):

    def setUp(self):
        # the promotion as committed (reveng ebc1d67): class status measured
        self.promoted_class = table_with(status="measured", status_by_length=None)
        # the grammar fix (len6 certified; len5 4/12 + len7 1/12 refuted)
        self.per_len = table_with(status_by_length={"6": "measured"})
        # baseline: the class absent from the table (pre mask-promotion):
        # its words decode raw
        self.baseline = table_with(drop=True)

    def baseline_status(self, words):
        """the baseline listing status of the fixture line (class absent)"""
        return listing_status(self.baseline, words)

    def test_class_level_promotion_fails_the_law(self):
        """the audit case: class-level measured lists the REFUTED lengths
        measured - raw -> measured is never one step, so the partition
        checker must reject every such line (the 133 violations).
        P6-Q5 note: this len5 line's leading cond word (0x1920) sets no
        harvest bit (cond harvest = bits 15-14 only; bits 13-12 are cc
        operand bits), so the audit fixture lists `measured` unchanged: the
        audit law is untouched by the harvest."""
        self.assertEqual(self.baseline_status(LINE_LEN5), "raw")
        self.assertEqual(listing_status(self.promoted_class, LINE_LEN5), "measured")
        self.assertFalse(isa.transition_allowed("raw", "measured"))
        # the certified length ALSO moves raw -> measured at class level:
        # the law does not know len6 was certified, so the class-level step
        # is blocked as a whole (the recorded root cause)
        self.assertEqual(listing_status(self.promoted_class, LINE_LEN6), "measured")
        self.assertFalse(isa.transition_allowed("raw", "measured"))

    def test_per_length_promotion_is_the_green_path(self):
        """with per-length status only len6 lines move: their raw -> measured
        decomposes into the two legal rungs (raw -> inferred syntax fit,
        inferred -> measured probe certification); len5/len7 stay put"""
        for words in (LINE_LEN5, LINE_LEN6, LINE_LEN7):
            self.assertEqual(self.baseline_status(words), "raw")
        s6 = listing_status(self.per_len, LINE_LEN6)
        self.assertEqual(s6, "measured")
        self.assertTrue(isa.transition_allowed("raw", "inferred"))    # mask step
        self.assertTrue(isa.transition_allowed("inferred", "measured"))  # probe step
        # len5: raw -> inferred (the mask step), never touched by the probe step
        self.assertEqual(listing_status(self.per_len, LINE_LEN5), "inferred")
        self.assertTrue(isa.transition_allowed("raw", "inferred"))
        # len7: stays raw (the line's own reassembly check), untouched
        self.assertEqual(listing_status(self.per_len, LINE_LEN7), "inferred")

    def test_ladder(self):
        """the law set itself, verbatim from the partition checker"""
        self.assertTrue(isa.transition_allowed("raw", "inferred"))
        self.assertTrue(isa.transition_allowed("raw", "fitted"))
        self.assertTrue(isa.transition_allowed("inferred", "measured"))
        self.assertTrue(isa.transition_allowed("fitted", "measured"))
        self.assertFalse(isa.transition_allowed("raw", "measured"))
        self.assertFalse(isa.transition_allowed("raw", "exact"))
        self.assertFalse(isa.transition_allowed("inferred", "exact"))
        self.assertFalse(isa.transition_allowed("measured", "inferred"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
