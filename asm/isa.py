"""The ISA table as objects. Pure interpreter: nothing here knows a mnemonic.

    table = isa.Table.load()          # reads isa.json next to this file
    table.classes[0x048]              # -> Class(layout='A', status='measured', ...)
    table.mnemonics['mul']            # -> Variant(...)
    table.constraints                 # per-form rules the codec applies

Everything the codec needs comes from the JSON: field positions, variant
selectors, fixed bits, operand wiring and status tags.
"""

import itertools
import json
import os

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT = os.path.join(HERE, "isa.json")

STATUSES = ("exact", "measured", "inferred", "fitted", "unknown", "raw")

# Confidence policy (what the assembler may emit by default). The spec defines
# [exact] as reproduced with random operands and zero error, [measured] as
# limited but consistent measurements. Anything weaker needs an explicit opt-in.
EMIT_DEFAULT = ("exact", "measured")
EMIT_OPT_IN = ("inferred", "fitted")
EMIT_NEVER = ("unknown", "raw")

# a variant is decodable if its status is in this set (the disassembler decodes
# everything it can name, but tags what it found)
DECODABLE = ("exact", "measured", "inferred", "fitted")

# The promotion law (2026-12-10, after the 0x3b0 audit): a class's claim may
# climb only these rungs. `raw -> measured` is NEVER one step: the measured
# rung is probe-evidence territory and the ladder below it must be traversed.
# mc-1r1/tools/check_promotion_partition.py enforces this per (class, length)
# over the loader catalog; a class entry's `status_by_length` is what lets a
# probe certification of ONE length (0x3b0/len6 12/12, len5/len7 refuted) be
# promoted without lifting the class's other lengths.
ALLOWED_TRANSITIONS = frozenset({
    ("raw", "inferred"),      # syntax fit (mask-pattern promotion)
    ("raw", "fitted"),
    ("inferred", "measured"),  # probe certification
    ("fitted", "measured"),
})


def transition_allowed(s0, s1):
    """is s0 -> s1 one legal rung of the promotion ladder?"""
    return (s0, s1) in ALLOWED_TRANSITIONS


class TableError(Exception):
    """isa.json is inconsistent"""


# ---------------------------------------------------------------------------
# bit fields
# ---------------------------------------------------------------------------

def header_of(cls, length):
    """the header word of §4.1: class << 5 | length"""
    return (cls << 5) | (length & 0x1F)


def get_bits(word, spec):
    msb, lsb = spec["msb"], spec["lsb"]
    return (word >> lsb) & ((1 << (msb - lsb + 1)) - 1)


def put_bits(word, spec, value):
    msb, lsb = spec["msb"], spec["lsb"]
    width = msb - lsb + 1
    if not 0 <= value < (1 << width):
        raise ValueError("%d does not fit in bits %d..%d" % (value, msb, lsb))
    mask = ((1 << width) - 1) << lsb
    return (word & ~mask & 0xFFFF) | (value << lsb)


# ---------------------------------------------------------------------------
# table objects
# ---------------------------------------------------------------------------

def parse_pattern(raw):
    """a class entry's `pattern`: {body length: [[mask, value] | null, ...]}

    A word matches a patterned class only if, for every body word i,
    `(word & mask) == value` (a null pair pins nothing; words past the list
    pin nothing). The pair pins the class's fitted constant-bit signature:
    letter layouts alone do not separate a promoted class from the measured
    classes that share its unit prefix (a 2026-12-09 suite finding: `ld r0,
    [0400] | st r1, [0401]` became ambiguous 0x0f0/0x560 when the 120 G9.5
    classes entered as letters). A class with a pattern is also pinned to
    the lengths its pattern names."""
    if raw is None:
        return None
    if not isinstance(raw, dict) or not raw:
        raise TableError("pattern must be a non-empty object of length keys")
    out = {}
    for key, pairs in raw.items():
        try:
            body_len = int(key)
        except ValueError:
            raise TableError("pattern key %r is not a body length" % (key,))
        if not isinstance(pairs, list):
            raise TableError("pattern[%s] is not a list of [mask, value]" % (key,))
        clean = []
        for pair in pairs:
            if pair is None:
                clean.append(None)
                continue
            if (not isinstance(pair, list) or len(pair) != 2
                    or not all(isinstance(v, int) and 0 <= v <= 0xFFFF for v in pair)):
                raise TableError("pattern[%s]: pair %r is not [mask, value] of 16-bit ints"
                                 % (key, pair))
            mask, value = pair
            if value & ~mask:
                raise TableError("pattern[%s]: value %#06x has bits outside mask %#06x"
                                 % (key, value, mask))
            clean.append([mask, value])
        out[body_len] = clean
    return out


def parse_status_by_length(raw):
    """a class entry's `status_by_length`: {body length: status} (2026-12-10).

    Status keyed per length, with the same length keys as `pattern`: the class
    `status` stays the default for every length the object does not name, so
    entries without this key behave exactly as before (byte-identical listings).
    A per-length status refines the SCOPE of a certification, never the ladder:
    the honesty floor in disasm uses the length's status (fallback the class
    status) as the class-level one was used, and `raw -> measured` stays
    unreachable in one step (see ALLOWED_TRANSITIONS)."""
    if raw is None:
        return None
    if not isinstance(raw, dict) or not raw:
        raise TableError("status_by_length must be a non-empty object of length keys")
    out = {}
    for key, status in raw.items():
        try:
            body_len = int(key)
        except ValueError:
            raise TableError("status_by_length key %r is not a body length" % (key,))
        if not isinstance(status, str) or status not in STATUSES:
            raise TableError("status_by_length[%s]: unknown status %r" % (key, status))
        out[body_len] = status
    return out


class ClassDef:
    """one template class of spec §12"""

    def __init__(self, cls, entry):
        self.cls = cls
        self.layout = entry["layout"]
        self.status = entry.get("status", "unknown")
        # the instruction sizes measured for this class (header excluded); used
        # to tell apart classes whose layouts give the same unit prefix
        self.body_lengths = entry.get("body_lengths")
        # the class's constant-word-pattern signature (see parse_pattern);
        # None = a letter-only entry, the pre-2026-12-09 grammar
        self.pattern = parse_pattern(entry.get("pattern"))
        # per-length status (see parse_status_by_length); None = the
        # pre-2026-12-10 grammar: the class `status` covers every length
        self.status_by_length = parse_status_by_length(entry.get("status_by_length"))

    def status_for(self, body_len):
        """the class's status for one body length: its `status_by_length`
        entry when named, the class `status` otherwise (the fallback law:
        entries without `status_by_length` answer the class status for every
        length, exactly as they do today)"""
        if self.status_by_length is not None:
            s = self.status_by_length.get(body_len)
            if s is not None:
                return s
        return self.status

    def allows(self, body_len):
        if self.pattern is not None:
            return body_len in self.pattern
        return self.body_lengths is None or body_len in self.body_lengths

    def matches(self, body):
        """do these body words carry this class's pinned constant bits?"""
        if self.pattern is None:
            return True
        pairs = self.pattern.get(len(body))
        if pairs is None:
            return False
        for pair, word in zip(pairs, body):
            if pair is None:
                continue
            if (word & pair[0]) != pair[1]:
                return False
        return True

    def __repr__(self):
        return "Class(%#05x, %r)" % (self.cls, self.layout)


# ---------------------------------------------------------------------------
# closed-form silicon class-ROM synthesizer (measured 2026-12-13, 168/168 live)
# ---------------------------------------------------------------------------
# Header word layout:
#   bits 15..8 (hi8 = cls >> 3) : lexicographical {M, A, B, C, T} multiset index
#                                 for k = 1..5, filtered by (#M+#A <= 2) or
#                                 (#M+#A == 3 and #C >= 1), with an 8-slot
#                                 alignment jump (0x640..0x678) before {B,C,T}^5
#                                 at 0x680 (hi8 = 0xD0).
#   bits  7..6 (cls & 6)        : when cls >= 0x400 (k=5), appends +0/+1/+2/+3
#                                 extra T units (6..8-unit bundles); when
#                                 cls < 0x400 (k=1..4), ignored (aliases +0).
#   bit      5 (cls & 1)        : ignored on silicon (10-bit class decode).
#   bits  4..0 (w0 & 0x1F)      : 5-bit instruction word length (0x001F barrier).

UNIT_ORDER = ("M", "A", "B", "C", "T")
_UNIT_RANK = {u: i for i, u in enumerate(UNIT_ORDER)}


def class_allowed(units):
    """True iff a k<=5 base multiset over {M, A, B, C, T} exists in the
    hardware decode ROM."""
    ma = units.count("M") + units.count("A")
    return ma <= 2 or (ma == 3 and units.count("C") >= 1)


def _build_rom_tables():
    by_prefix = {"": 0x000}
    by_class = {0x000: ""}
    for k, start_hi8 in ((1, 0x08), (2, 0x10), (3, 0x20), (4, 0x40)):
        combos = ["".join(c)
                  for c in itertools.combinations_with_replacement(UNIT_ORDER, k)
                  if class_allowed(c)]
        for i, pref in enumerate(combos):
            base_cls = (start_hi8 + i) << 3
            by_prefix[pref] = base_cls
            # bits 7..6 are ignored on silicon for k=1..4 (alias to +0)
            for off in (0, 2, 4, 6):
                by_class[base_cls + off] = pref

    c5 = ["".join(c)
          for c in itertools.combinations_with_replacement(UNIT_ORDER, 5)
          if class_allowed(c)]
    hi8 = 0x80
    jumped = False
    for pref in c5:
        if not jumped and pref[0] not in ("M", "A"):
            hi8 = 0xD0  # 8-slot alignment jump 0x640..0x678 -> 0x680
            jumped = True
        base_cls = hi8 << 3
        for extra_t in range(4):
            full = pref + "T" * extra_t
            cls = base_cls + 2 * extra_t
            by_class[cls] = full
            if full not in by_prefix:
                by_prefix[full] = cls
        hi8 += 1
    return by_prefix, by_class


_SYNTH_BY_PREFIX, _SYNTH_BY_CLASS = _build_rom_tables()


def canonical_units(units):
    """sort an iterable/string of unit letters into canonical M,A,B,C,T order"""
    return "".join(sorted((ch for ch in units if ch in _UNIT_RANK),
                          key=lambda ch: _UNIT_RANK[ch]))


def synthesize_class(units):
    """unit multiset (str or iterable of M/A/B/C/T) -> canonical class ID, or None"""
    return _SYNTH_BY_PREFIX.get(canonical_units(units))


def synthesize_layout(cls):
    """class ID -> hardware ROM unit prefix string (M/A/B/C/T), or None if unmapped.
    Masks bit 5 (cls & ~1) since hardware ignores header bit 5."""
    if not isinstance(cls, int) or cls < 0 or cls > 0x7FF:
        return None
    return _SYNTH_BY_CLASS.get(cls & ~1)


def synthesize_header(units, total_length):
    """(unit multiset, total instruction word length 1..31) -> 16-bit header word,
    or None if no hardware ROM class holds these units or length is out of range."""
    if not 1 <= total_length <= 31:
        return None
    cls = synthesize_class(units)
    if cls is None:
        return None
    return header_of(cls, total_length)


def synthesized_class_def(cls):
    """synthesize a measured ClassDef directly from the hardware ROM law for
    any valid class ID (including classes absent from isa.json), or None."""
    pref = synthesize_layout(cls)
    if pref is None:
        return None
    n_mac = pref.count("M")
    return ClassDef(cls, {
        "layout": pref + ("N" * n_mac),
        "status": "measured",
    })


class Variant:
    """one mnemonic of one instruction family"""

    def __init__(self, form, entry, index=0):
        self.form = form
        self.index = index
        self.mnemonic = entry["mnemonic"]
        self.status = entry.get("status", form.status)
        self.when = entry.get("when", {})
        self.fields = entry.get("fields", {})
        self.result = entry.get("result", "")
        self.uses_slot = entry.get("uses_slot", False)
        self.special_d = entry.get("special_d", False)
        self.hidden_reg = entry.get("hidden_reg")
        self.shows = entry.get("shows")
        # per-variant operand kinds, overriding the form's (a variant may take
        # an immediate where the form only documents a register, or the reverse)
        self.kinds = dict(entry.get("kinds", {}))
        # the immediate width this variant takes (spec 4.4); None = narrowest
        self.immediate_bits = entry.get("immediate_bits")
        # a MAC coefficient immediate (op2 mode 1/2/3 = imm16/24/32, spec 5.2):
        # the width is fixed by the variant, the coefficient is read after Y's
        # immediate (or at the byte its C field names, when Y is a register)
        self.coef_bits = entry.get("coef_bits")
        # True when bits 5-4 are a function selector here, not an operand mode
        self.mode_is_selector = entry.get("mode_is_selector", False)
        # a quarantined variant carries a claim under audit (added by a
        # campaign, evidence model-consistency only): it may transcribe
        # words, but NO ground-truth consumer (golden harness, kernel
        # pipeline) may decode with it — Table.load(quarantine="off")
        self.quarantined = entry.get("quarantine")
        # how the claim is known: kind, the tool that reproduces it, a note.
        # No document is named here: the table is the reference, the docs follow it
        self.evidence = entry.get("evidence", [])
        self.evidence_note = entry.get("evidence_note")

    @property
    def decodable(self):
        return self.status in DECODABLE

    def __repr__(self):
        return "Variant(%s.%s %s)" % (self.form.name, self.mnemonic, self.status)


class Form:
    """one entry of "instructions": the fields it uses, its operands, variants"""

    def __init__(self, table, entry):
        self.table = table
        self.entry = entry
        self.name = entry["name"]
        self.form = entry["form"]
        self.status = entry.get("status", "unknown")
        self.words = entry.get("words", 1)
        # the whole form reuses bits 5-4 as a selector (nibble-E/F families)
        self.mode_is_selector = entry.get("mode_is_selector", False)
        self.operands = entry.get("operands", [])
        self.operand_names = [o["name"] for o in self.operands]
        self.kinds = {o["name"]: o["kind"] for o in self.operands}
        self.immediate_operands = [o["name"] for o in self.operands if o.get("immediate")]
        self.layout_names = set(table.word.get(self.form, {}) or {})
        if self.form == "hidden_reg":
            # spec 9.0 names the pattern 40TY: bits 15-12 are fixed at 4
            table.word["hidden_reg"]["tag"] = {"msb": 15, "lsb": 12}
            self.layout_names.add("tag")
        self.local_fields = {k: v for k, v in entry.get("local_fields", {}).items()
                             if not k.startswith("$")}
        self.fields = table.field_map(self.form, [
            f for v in entry.get("variants", []) for f in v.get("fields", {})] +
            [f for v in entry.get("variants", []) for f in v.get("when", {})])
        self.fields.update(self.local_fields)
        self.variants = [Variant(self, v, i) for i, v in enumerate(entry.get("variants", []))]
        self.by_mnemonic = {}
        for v in self.variants:
            self.by_mnemonic.setdefault(v.mnemonic, []).append(v)
        self.mnemonics = [v.mnemonic for v in self.variants]

    # -- bit access --------------------------------------------------------
    def field_spec(self, name):
        if name in self.fields:
            return self.fields[name]
        raise TableError("%s: no field %r in layout %r"
                         % (self.name, name, self.entry.get("layout")))

    def get(self, word, name):
        """field value from one word (use codec._bits_of for a MAC pair)"""
        return get_bits(word, self.field_spec(name))

    def put(self, word, name, value):
        return put_bits(word, self.field_spec(name), value)

    def __repr__(self):
        return "Form(%s, %s)" % (self.name, self.form)


class Table:
    def __init__(self, data, path=None):
        self.data, self.path = data, path
        self.word = data["word"]
        self.immediate_rules = data["immediate"]
        self.number = data["number_format"]
        self.operand_kinds = data["operand_kinds"]
        self.classes = {int(k, 16): ClassDef(int(k, 16), v)
                        for k, v in data["classes"].items() if not k.startswith("$")}
        self.forms = [Form(self, e) for e in data["instructions"]]
        self.mnemonics = {}             # the first variant of each mnemonic
        self.variants_by_mnemonic = {}  # all of them, in table order
        self.forms_by_mnemonic = {}
        for f in self.forms:
            for v in f.variants:
                self.mnemonics.setdefault(v.mnemonic, v)
                self.variants_by_mnemonic.setdefault(v.mnemonic, []).append(v)
                self.forms_by_mnemonic.setdefault(v.mnemonic, f)
        self.units = {k: v for k, v in data.get("units", {}).items() if not k.startswith("$")}
        # the canonical order of positions (spec 4.2); kept apart from `units`
        self.unit_rank = data.get("units", {}).get("$rank",
                                                   {"A": 0, "B": 0, "M": 0, "C": 1, "T": 2})
        self.forms_by_name = {f.name: f for f in self.forms}
        self._validate()

    # -- loading -----------------------------------------------------------
    @classmethod
    def load(cls, path=None, quarantine="keep"):
        """quarantine="keep": the full table (transcription).
        quarantine="off": quarantined variants removed — the grammar as it
        stands on verified evidence. Ground-truth consumers (the golden
        harness, kernel generation) must load with quarantine="off" so a
        campaign claim can never feed the model runs the goldens record.
        """
        path = path or DEFAULT
        with open(path, "r", encoding="utf-8") as fh:
            try:
                data = json.load(fh)
            except ValueError as e:
                raise TableError("%s: not valid JSON: %s" % (path, e))
        if quarantine == "off":
            data["instructions"] = [
                dict(f, variants=[v for v in f.get("variants", [])
                                  if "quarantine" not in v])
                for f in data["instructions"]]
        return cls(data, path)

    # -- helpers -----------------------------------------------------------
    def field_map(self, form_name, used=()):
        """the fields a form's words have.

        The layout block of the family, restricted to the fields the form's
        variants actually name (a unit-A word has no nibble field, a unit-B
        word has no `op`), plus the per-entry local fields.
        """
        w = self.word
        if form_name == "alu":
            base = dict(w["alu"])
            synth = {k: v for k, v in w.get("synthetic", {}).items() if not k.startswith("$")}
            base.update(synth)
            keep = set(used)
            out = {}
            for k, v in base.items():
                if k in keep or k in ("D", "X", "mode", "Y"):
                    out[k] = v
            return out
        if form_name == "mac":
            return dict(w["mac"])
        return {k: v for k, v in w.get(form_name, {}).items() if not k.startswith("$")}

    def emittable(self, variant, allow_inferred=False):
        """may the assembler emit this variant? (confidence policy)"""
        if variant.status in EMIT_DEFAULT:
            return True
        if variant.status in EMIT_OPT_IN:
            return allow_inferred
        return False

    def variant_for(self, mnemonic):
        v = self.mnemonics.get(mnemonic)
        if v is None:
            raise KeyError("no mnemonic %r in the table" % mnemonic)
        return v

    def form_for(self, mnemonic):
        v = self.variant_for(mnemonic)
        return v.form

    # -- checks ------------------------------------------------------------
    def _validate(self):
        problems = []
        seen = {}
        for f in self.forms:
            for v in f.variants:
                if v.mnemonic in seen and seen[v.mnemonic].form is not f:
                    problems.append("mnemonic %r appears in two forms (%s, %s)"
                                    % (v.mnemonic, seen[v.mnemonic].form.name, f.name))
                seen.setdefault(v.mnemonic, v)
                if v.status not in STATUSES:
                    problems.append("%s.%s: unknown status %r" % (f.name, v.mnemonic, v.status))
                for field, src in v.fields.items():
                    if field not in f.fields:
                        problems.append("%s.%s: writes field %r that the layout has not"
                                        % (f.name, v.mnemonic, field))
                    if isinstance(src, str) and src not in f.operand_names:
                        problems.append("%s.%s: field %r takes %r, which is not an operand"
                                        % (f.name, v.mnemonic, field, src))
                for field in v.when:
                    if field not in f.fields:
                        problems.append("%s.%s: 'when' tests field %r that the layout has not"
                                        % (f.name, v.mnemonic, field))
        for cls, c in self.classes.items():
            bad = set(c.layout) - set("ABMNCTRI")
            if bad:
                problems.append("class %#05x: bad layout letters %s" % (cls, sorted(bad)))
            if c.status not in STATUSES:
                problems.append("class %#05x: unknown status %r" % (cls, c.status))
            if c.status_by_length is not None:
                for body_len, s in sorted(c.status_by_length.items()):
                    if not c.allows(body_len):
                        problems.append(
                            "class %#05x: status_by_length names length %d, a length "
                            "the class cannot hold (%s)"
                            % (cls, body_len,
                               "pattern pins %s" % sorted(c.pattern)
                               if c.pattern is not None
                               else "body_lengths %s" % c.body_lengths))
            if c.pattern is not None:
                import layout as _layout
                prefix = _layout.prefix_length(c.layout)
                for body_len, pairs in sorted(c.pattern.items()):
                    if body_len < prefix:
                        problems.append("class %#05x: pattern pins length %d, below "
                                        "its unit prefix %d" % (cls, body_len, prefix))
                    if len(pairs) != body_len:
                        problems.append("class %#05x: pattern[%d] has %d pairs, expected "
                                        "one per body word (%d)"
                                        % (cls, body_len, len(pairs), body_len))
        if problems:
            raise TableError("%s:\n  %s" % (self.path or "isa.json", "\n  ".join(problems)))

    # -- number format (spec 2) -------------------------------------------
    def raw_encode(self, value):
        n = self.number
        max_mag = n.get("max_magnitude", 512)
        if value != value:
            raise ValueError("NaN is not a RAW value")
        if abs(value) >= max_mag:
            raise ValueError("%r out of range (|v| must be < %g)" % (value, max_mag))
        if value == 0:
            return 0
        neg = value < 0
        m = abs(value)
        for s in n.get("exponents", [0, 1, 2, 3]):
            mant = int(round(m * 2 ** (32 - 4 * s)))
            if mant < 2 ** 29:
                return ((1 << n.get("sign_bit", 31)) if neg else 0) | (s << 29) | mant
        raise ValueError("%r out of range" % value)

    def raw_decode(self, w):
        s = (w >> 29) & 3
        v = (w & 0x1FFFFFFF) / 2.0 ** (32 - 4 * s)
        return -v if w >> 31 else v

    def immediate_width(self, mode):
        return self.immediate_rules["modes"].get(str(mode), 0)

