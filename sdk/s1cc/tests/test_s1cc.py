"""s1cc end to end (docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §13): every example is built (clang -> s1cc -> kernel) and run on the emulator
against its native reference.  python3 -m unittest discover -s sdk/s1cc/tests   (needs clang, LLVM 19, the eurorack
checkout for the Braids examples; about a minute)

The thresholds are the measured results of 2026-10-27 (docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §11) with a margin: SNR over the first 10 ms (sample by sample:
the port computes what the C computes) and band levels 200 Hz .. 12 kHz within 0.5 dB.
"""
import os
import re
import shutil
import subprocess
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
S1CC = os.path.dirname(HERE)
ROOT = os.path.abspath(os.path.join(S1CC, '..', '..'))
sys.path.insert(0, os.path.join(S1CC, 'tools'))
import numpy as np  # noqa: E402

import s1check  # noqa: E402

def device_safety_filtered(out):
    """make_s1cc.py's output without its device-safety notes ("never ran on the device": an address no build that
    ran on the device used yet, asm/proven_addresses.txt). They are about installing, not about what these emulator
    tests check; every other warning still fails the test"""
    return '\n'.join(ln for ln in out.splitlines() if 'never ran on the device' not in ln)


EURORACK = os.environ.get('EURORACK', os.path.expanduser('~/git/eurorack'))
BRAIDS = [os.path.join(EURORACK, 'braids', 'resources.cc'), '-I', os.path.join(ROOT, 'sdk', 'mport', 'ref'),
          '-I', EURORACK]
HAVE = shutil.which('clang') and os.path.exists('/usr/lib/llvm-19/bin/llvm-link')

# example, extra build args, [(note, knobs, min SNR A, min SNR B)], max instructions A / B
CASES = [
    ('braids_saw_swarm.cc', BRAIDS, [(57, {}, 50, 40), (45, {'ratio': 200, 'hp_offset': 85}, 50, 35),
                                     (81, {'ratio': 255, 'hp_offset': 100}, 50, 40)], (52, 52)),   # B: --tollog 0.0005
    ('braids_saw_swarm_s1.cc', BRAIDS, [(57, {}, 50, 40), (45, {'ratio': 200, 'hp_h': 85}, 50, 35),
                                        (81, {'ratio': 255, 'hp_h': 100}, 50, 40)], (52, 30)),
    ('va_saw_svf.c', [], [(45, {}, 60, 50), (69, {'cutoff': 200, 'damping': 200}, 60, 45),
                          # B 55: since float phases are held in [-1, 1) (one ph_wrap) they start at half a cycle; at
                          # this low cutoff the reference's output is 0.021 instead of 0.034 for the same error
                          (93, {'cutoff': 60, 'damping': 50}, 60, 54)], (100, 42)),
    # Plaits as it is, with the real stmlib (s1cc deps): skipped without lib/stmlib; W908 (a branch never profiled)
    ('plaits_variable_shape.cc', ['-I', EURORACK], [(45, {}, 60, None), (69, {'pw': 200, 'shape': 50}, 70, None),
                                                    (81, {'shape': 255}, 75, None)], (330, None)),
    # mutable_ported: C written for this DSP (s1_dt / s1_rdt, branch-free polyBLEP, the shared SVF + envelopes in B);
    # the instruction counts are what lets 8 voices fit (sdk/s1cc/examples/mutable_ported/README.md)
    ('mutable_ported/mp_saw.c', ['--regs', '0,1,2,3,4,5,6,7'], [(45, {}, 65, 50), (81, {'cutoff': 200}, 60, 50)], (27, 45)),
    ('mutable_ported/mp_csaw.c', ['--regs', '0,1,2,3,4,5,6,7'], [(57, {'color0': 40, 'color1': 200}, 65, 50)], (68, 45)),
    # cutoff open: with the filter at 128 the 1-4 kHz band of B is ~100 dB down, where only the filter's noise floor is
    ('mutable_ported/mp_harmonic.c', ['--regs', '0,1,2,3,4,5,6,7'], [(57, {'color0': 200, 'cutoff': 255}, 75, 50)], (92, 45)),
    ('mutable_ported/mp_filter_ladder.c', ['--regs', '0,1,2,3,4,5,6,7'], [(45, {'reso': 200}, 65, 60)], (27, 46)),
    # Casio CZ (sdk/s1cc/examples/casio_cz/README.md): line 1 alone (saw at full DCW, square, resonance), then line 2
    # alone (saw-pulse): line 2's step is dt x ratio, its phase drifts from the float reference as MP-CSAW2's does
    ('casio_cz/cz.c', [], [(45, {'level2': 0, 'cutoff': 255, 'color0': 255}, 75, 75),
                           (45, {'level2': 0, 'cutoff': 255, 'wave1': 1, 'color0': 200}, 75, 75),
                           (45, {'level2': 0, 'cutoff': 255, 'wave1': 5, 'color0': 200}, 65, 65),
                           (45, {'level1': 0, 'cutoff': 255, 'wave2': 4, 'color1': 255}, 40, 38)], (155, 40)),
    # s1_export / s1_import: DSP A's note frequency to DSP B's key-tracked low-pass
    ('simple_saw_wrapped/simple_saw_export.c', ['--regs', '0,1,2,3,4,5,6,7'],
     [(45, {'track': 100}, 90, 85), (69, {'track': 200}, 90, 85)], (31, 17)),
    # the native ops measured 2026-10-29: s1_mac2 with immediate coefficients, s1_sqrt / s1_rsqrt (sqrtsplit)
    ('native_ops/native_new.c', ['--regs', '0,1,2,3,4,5,6,7'], [(45, {'level': 255}, 85, None),
                                                                (93, {'level': 255}, 85, None)], (43, None)),
    # a plain C library, two instances per voice, and its wrapper; no S1_DSP_B (min SNR B / max instructions B: None)
    # saw.c comes in by itself (the source next to saw.h: s1cc build, automatic sources)
    ('simple_saw_wrapped/simple_saw_wrapped.c', [],
     [(33, {'level': 255, 'detune': 255}, 90, None), (57, {'detune': 0}, 90, None),
      (81, {'level': 255, 'detune': 255}, 90, None)], (33, None)),
]


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestExamples(unittest.TestCase):
    def build(self, src, extra):
        out = os.path.join(S1CC, 'build', 'test_' + os.path.splitext(os.path.basename(src))[0])
        # --no-fused: these cases check each DSP's program against the reference's A and B outputs
        cmd = [os.path.join(S1CC, 's1cc'), 'build', os.path.join(S1CC, 'examples', src)] + extra + ['-o', out, '--no-fused']
        r = subprocess.run(cmd, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr[-2000:])
        return out

    def test_examples(self):
        for src, extra, runs, (maxa, maxb) in CASES:
            if extra and not os.path.isdir(os.path.join(EURORACK, 'braids')):
                continue
            if src.startswith('plaits') and not os.path.isdir(os.path.join(S1CC, 'lib', 'stmlib', 'dsp')):
                continue
            with self.subTest(src=src):
                out = self.build(src, extra)
                for note, knobs, sa, sb in runs:
                    pa, pb, info = s1check.run_kernel(out, note, 4800, knobs)
                    ra, rb = s1check.run_ref(out, note, 4800, knobs)
                    self.assertGreater(s1check.snr(pa[:960], ra[:960]), sa, (src, note, knobs, 'A'))
                    if sb is not None:
                        self.assertGreater(s1check.snr(pb[:960], rb[:960]), sb, (src, note, knobs, 'B'))
                    for p, r in ((pa, ra), (pb, rb)) if sb is not None else ((pa, ra),):
                        # bands 1..3 that carry sound: within 60 dB of the loudest (an empty band shows only the
                        # DSP's numeric floor: the additive oscillator above its last harmonic)
                        bp, br = np.array(s1check.bands(p)), np.array(s1check.bands(r))
                        live = br[1:4] > br.max() - 60
                        d = (bp[1:4] - br[1:4])[live]
                        self.assertTrue(np.all(np.abs(d) < 0.5), (src, note, knobs, d))
                self.assertLessEqual(info['A'][1], maxa, src)
                if maxb is not None:
                    self.assertLessEqual(info['B'][1], maxb, src)


class TestPanelMap(unittest.TestCase):
    """examples/system_s1cc panel map (README.md §1.7): NAME on|off -> SYNINFO S1_CTL_ON, unlisted off"""

    def test_parse_mask(self):
        sys.path.insert(0, os.path.join(ROOT, 'examples', 'system_s1cc'))
        import panel_map
        tmp = os.path.join(S1CC, 'build', 'test_panel.txt')
        os.makedirs(os.path.dirname(tmp), exist_ok=True)
        with open(tmp, 'w') as f:
            f.write('FILTER_CUTOFF on  # comment\nS1_LFO_SHAPE on\nHPF_CUTOFF on\nOSC1_WAVE off\nPORTAMENTO on\n')
        on = panel_map.parse(tmp)
        self.assertEqual(len(on), 39)       # ctl ids: LFO SHAPE 0xC0, LPF CUTOFF 0xD7, HPF 0xD8, PORTAMENTO 0xEC
        self.assertEqual(panel_map.mask(on), (1 << 0x17) | (1 << 0) | (1 << 0x18) | (1 << 0x2C))
        with open(tmp, 'w') as f:
            f.write('FILTER_CUTOF on\n')
        with self.assertRaises(SystemExit):
            panel_map.parse(tmp)


if __name__ == '__main__':
    unittest.main()


class TestErrorCodes(unittest.TestCase):
    """Every error / warning code of the compiler and the driver has its row in docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §9.2, and back."""

    def test_codes_documented(self):
        src = ''
        for d in (os.path.join(S1CC, 'src'),):
            for f in sorted(os.listdir(d)):
                src += open(os.path.join(d, f)).read()
        src += open(os.path.join(S1CC, 's1cc')).read()
        used = set(re.findall(r'"([EW]\d{3})"', src)) | set(re.findall(r'\bfail ([EW]\d{3})\b', src))
        with open(os.path.join(ROOT, 'docs', 'vol5_toolchain_compiler_sdk', 's1cc_compiler_internals.md')) as f:
            doc = f.read()
        documented = set(re.findall(r'^\| `([EW]\d{3})`', doc, re.M)) | set(re.findall(r'^\| `[EW]\d{3}`, `([EW]\d{3})`', doc, re.M))
        self.assertEqual(used - documented, set(), 'codes without a row in docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §9.2')
        self.assertEqual(documented - used, set(), 'documented codes the compiler never emits')


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestSystemS1cc(unittest.TestCase):
    """examples/system_s1cc (SYSTEM-S1CC): the PLUG-OUT that is only the kernel. The whole chain on the emulator
    (slave A, slave B, master) against the kernel's native reference, and the instruction budget guard."""

    def setUp(self):
        import tempfile
        self.out = tempfile.mkdtemp()
        kernel = os.path.join(S1CC, 'build', 'test_simple_saw_env')
        r = subprocess.run([os.path.join(S1CC, 's1cc'), 'build',
                            os.path.join(S1CC, 'examples', 'simple_saw_wrapped', 'simple_saw_env.c'), '-o', kernel,
                            '--regs', '0,1,2,3,4,5,6,7'],
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr[-2000:])
        self.env = dict(os.environ, KERNEL=kernel, OUTDIR=self.out)
        self.gen = os.path.join(ROOT, 'examples', 'system_s1cc', 'make_s1cc.py')

    def tearDown(self):
        shutil.rmtree(self.out, ignore_errors=True)

    def test_chain(self):
        for voices in ('8', '2'):                      # simple_saw_env: saws on DSP A (29), the ADSR on DSP B (46)
            r = subprocess.run([sys.executable, self.gen, '--sim'], env=dict(self.env, VOICES=voices),
                               capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            snrs = [float(x) for x in re.findall(r'SNR against the native reference ([-0-9.]+) dB \(10 ms\)', r.stdout)]
            self.assertEqual(len(snrs), 2, r.stdout)
            # 88: the saw's phase starts at half a cycle since float phases are held in [-1, 1) (10 ms 89.7 dB
            # instead of 91.8, and over the whole run 72 dB instead of 24)
            self.assertTrue(all(x > 88 for x in snrs), (voices, r.stdout))
            self.assertIn('no notes: peak 0.000000', r.stdout)
            self.assertNotIn('warning', device_safety_filtered(r.stdout))

    def test_header_layout(self):
        # the OS loader reads 32-bit words with the first halfword in the high half; a uint16_t array would reach the
        # DSP with every pair swapped (the first SYSTEM-S1CC builds: the device hung when the PLUG-OUT was selected)
        r = subprocess.run([sys.executable, self.gen], env=self.env, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        h = open(os.path.join(self.out, 's1_programs.h')).read()
        for name in ('S1M0', 'S1M1', 'S1MM1'):
            m = re.search(r'static const uint32_t mc_%s\[\d+\] = \{\s*(0x[0-9a-f]{8})' % name, h)
            self.assertIsNotNone(m, name)
            self.assertEqual(m.group(1), '0x0a02ff71', name)        # the section start marker 0a02 ff71

    def test_budget_guard(self):
        # VOICES fixed: with VOICES=auto the generator picks as many voices as fit (one fits in 100)
        r = subprocess.run([sys.executable, self.gen], env=dict(self.env, BUDGET='100', VOICES='8'),
                           capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn('voices do not fit', r.stdout + r.stderr)
        self.assertIn('budget 100', r.stdout + r.stderr)


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestSystemS1ccHostEnvelopes(unittest.TestCase):
    """SYSTEM-S1CC with the host's envelopes (s1_env): the assembly ADSRs on DSP B, by shape (the native reference
    has the gate for s1_env), and a gate that comes after the trigger"""

    def test_host_envelopes(self):
        import tempfile
        out = tempfile.mkdtemp()
        try:
            kernel = os.path.join(S1CC, 'build', 'test_simple_saw_hostenv')
            r = subprocess.run([os.path.join(S1CC, 's1cc'), 'build',
                                os.path.join(S1CC, 'examples', 'simple_saw_wrapped', 'simple_saw_hostenv.c'),
                                '-o', kernel, '--regs', '0,1,2,3,4,5,6,7'], capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr[-2000:])
            r = subprocess.run([sys.executable, os.path.join(ROOT, 'examples', 'system_s1cc', 'make_s1cc.py'), '--sim'],
                               env=dict(os.environ, KERNEL=kernel, OUTDIR=out, VOICES='6'), capture_output=True,
                               text=True)          # 6: with the host LFO on DSP B, 8 voices pass its budget (715)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertNotIn('warning', device_safety_filtered(r.stdout))
            self.assertIn('no notes: peak 0.000000', r.stdout)
            seg = [float(x) for x in re.search(r'peak per 5 ms: ([0-9. ]+)', r.stdout).group(1).split()]
            top = max(seg)
            self.assertGreater(top, 0.03)                       # it attacks
            self.assertLess(seg[9], 0.6 * top)                  # decays towards the sustain (S 128) while held
            self.assertLess(seg[-1], 0.01 * top)                # and releases after the gate (at 50 ms)
        finally:
            shutil.rmtree(out, ignore_errors=True)


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestBuildOptions(unittest.TestCase):
    """S1_BUILD / S1_COMPILE in the C source (docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §3.3): .option / .compile lines in voice.s1k, the source's
    compiler options under the command line's, E012 / E013, and SYSTEM-S1CC taking them under the environment"""

    def setUp(self):
        import tempfile
        self.tmp = tempfile.mkdtemp()
        shutil.copytree(os.path.join(S1CC, 'examples', 'simple_saw_wrapped'), os.path.join(self.tmp, 'src'))
        self.src = os.path.join(self.tmp, 'src', 'simple_saw_hostenv.c')
        self.base = open(self.src).read()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def build(self, tail, *extra):
        with open(self.src, 'w') as f:
            f.write(self.base + '\n' + tail + '\n')
        out = os.path.join(self.tmp, 'k')
        return subprocess.run([os.path.join(S1CC, 's1cc'), 'build', self.src, '-o', out] + list(extra),
                              capture_output=True, text=True), out

    def test_options(self):
        r, out = self.build('S1_BUILD("NAME=\\"MY SYNTH\\" ENV_TMAX=5.0 MOD_DSP=A");\nS1_COMPILE("--regs 0,1,2,3");')
        self.assertEqual(r.returncode, 0, r.stderr[-2000:])
        import s1kernel
        k = s1kernel.Kernel.read(os.path.join(out, 'voice.s1k'))
        self.assertEqual(k.options, {'NAME': 'MY SYNTH', 'ENV_TMAX': '5.0', 'MOD_DSP': 'A'})
        self.assertEqual(k.compile, ['--regs', '0,1,2,3'])
        code = [x for d in k.dsps.values() for x in d['lines']]
        self.assertFalse(any(re.search(r'\br[4-7]\b', x) for x in code))            # S1_COMPILE's --regs
        gen = os.path.join(ROOT, 'examples', 'system_s1cc', 'make_s1cc.py')
        env = dict(os.environ, KERNEL=out, OUTDIR=self.tmp, VOICES='4')
        r = subprocess.run([sys.executable, gen], env=env, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn('kernel options (S1_BUILD): NAME=MY SYNTH ENV_TMAX=5.0 MOD_DSP=A\n', r.stdout)
        r = subprocess.run([sys.executable, gen], env=dict(env, MOD_DSP='B'), capture_output=True, text=True)
        self.assertIn('MOD_DSP=A (environment: B)', r.stdout)
        # the command line after the source: all eight registers
        r, out = self.build('S1_COMPILE("--regs 0,1,2,3");', '--regs', '0,1,2,3,4,5,6,7')
        self.assertEqual(r.returncode, 0, r.stderr[-2000:])
        self.assertIn('\n.compile --regs 0,1,2,3\n', open(os.path.join(out, 'voice.s1k')).read())

    def test_errors(self):
        for tail, code in (('S1_BUILD("arm_env=1");', 'E012'), ('S1_BUILD("A=1 A=2");', 'E012'),
                           ('S1_COMPILE("-o x");', 'E013'), ('S1_COMPILE("--bogus");', 'E013')):
            with self.subTest(tail=tail):
                r, _ = self.build(tail)
                self.assertNotEqual(r.returncode, 0)
                self.assertIn('error ' + code, r.stderr)


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestFused(unittest.TestCase):
    """s1cc --fused (docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §3.4): S1_DSP_B(S1_DSP_A()) as one function against the reference's B output, and
    SYSTEM-S1CC running the whole voice on DSP A (SPLIT=n: all voices), on DSP B (SPLIT=0) and split (auto)"""

    def test_fused(self):
        import tempfile
        out = tempfile.mkdtemp()
        try:
            kernel = os.path.join(out, 'k')
            r = subprocess.run([os.path.join(S1CC, 's1cc'), 'build',
                                os.path.join(S1CC, 'examples', 'simple_saw_wrapped', 'simple_saw_hostenv.c'),
                                '-o', kernel, '--regs', '0,1,2,3,4,5,6,7', '--fused'], capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr[-2000:])
            import s1kernel
            k = s1kernel.Kernel.read(os.path.join(kernel, 'voice.s1k'))
            self.assertTrue(k.fused)
            self.assertEqual(list(k.dsps), ['A'])
            pa, _, _ = s1check.run_kernel(kernel, 57, 4800, {})
            _, rb = s1check.run_ref(kernel, 57, 4800, {})
            self.assertGreater(s1check.snr(pa[:960], rb[:960]), 90)
            gen = os.path.join(ROOT, 'examples', 'system_s1cc', 'make_s1cc.py')
            for split in ('4', '0', 'auto'):
                with self.subTest(split=split):
                    r = subprocess.run([sys.executable, gen, '--sim'], capture_output=True, text=True,
                                       env=dict(os.environ, KERNEL=kernel, OUTDIR=os.path.join(out, 'p'), VOICES='4',
                                                SPLIT=split))
                    self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
                    self.assertIn('fused kernel:', r.stdout)
                    self.assertNotIn('warning', device_safety_filtered(r.stdout))
                    self.assertIn('no notes: peak 0.000000', r.stdout)
                    seg = [float(x) for x in re.search(r'peak per 5 ms: ([0-9. ]+)', r.stdout).group(1).split()]
                    self.assertGreater(max(seg), 0.03)                  # attacks
                    self.assertLess(seg[-1], 0.01 * max(seg))           # releases after the gate
        finally:
            shutil.rmtree(out, ignore_errors=True)


RAW_WIN_SRC = r'''/* win_cells.c: the cells of a window, kept RAW (--raw-state W): a vendor program's window
 * is an array of RAW grid words the program only moves. The four parameter maxima are the
 * words of MC-101 segment 1054's state window (mc-1r1 task_G9_3 wall 1); S512 / S64 / S4
 * keep the scale law of §7.1 as the control. */
#include "s1dsp.h"

static float W0 = 0.0f, W1 = 0.0f, W2 = 0.0f, W3 = 0.0f;    /* the window cells: kept raw */
static float S512 = 0.0f, S64 = 0.0f, S4 = 0.0f;           /* ordinary cells: the scale law, §7.1 */

S1_PARAM(w666, 0, 1) { out[0] = 666.5062411112533f * knob / 255.0f; }
S1_PARAM(w319, 0, 1) { out[0] = 319.6940641403198f * knob / 255.0f; }
S1_PARAM(w46, 0, 1)  { out[0] = 46.334595680236816f * knob / 255.0f; }
S1_PARAM(w25, 0, 1)  { out[0] = -2.5f * knob / 255.0f; }

S1_DSP_A {
    float a = s1_param(w666, 0), b = s1_param(w319, 0), c = s1_param(w46, 0), d = s1_param(w25, 0);
    float w1 = W1, w2 = W2, w3 = W3;      /* read before written: the window's words, as they stand */
    W3 = W2;
    W2 = W1;
    W1 = W0;
    W0 = a;                               /* the new word of the window enters */
    float s512 = S512, s64 = S64, s4 = S4;
    S512 = b;
    S64 = c;
    S4 = d;
    return w1 * 0.0015f + w2 * 0.0017f + w3 * 0.0019f + s512 * 0.0031f + s64 * 0.021f + s4 * 1.1f;
}
'''

RAW_INIT_SRC = r'''/* init.c: the raw-cell init law (§7.1): Wa starts inside +-512 (first-sample correction,
 * W907 without --exact-init); Wb starts beyond it (W910: no immediate carries it);
 * Wi is an integer (E129 when named by --raw-state). */
#include "s1dsp.h"
static float Wa = 3.0f;
static float Wb = 600.0f;
static int Wi = 1;
S1_PARAM(p, 0, 1) { out[0] = 3.0f * knob / 255.0f; }
S1_DSP_A {
    float a = s1_param(p, 0);
    float x = Wa + Wb + (float)Wi;
    Wa = a; Wb = a * 0.5f; Wi = (int)a;
    return x * 0.01f;
}
'''


@unittest.skipUnless(HAVE, 'needs clang and LLVM 19')
class TestRawStateCells(unittest.TestCase):
    """--raw-state: the cells of a window are RAW grid words the kernel only moves (§7.1, mc-1r1
    task_G9_3 wall 1): scale 1 offset 0, bare bit-exact ld/st transfers, the p2ceil law kept for
    the other cells, and the init law of the cells (W910 / W907 / E129)."""

    def setUp(self):
        import tempfile
        self.tmp = tempfile.mkdtemp()
        self.win = os.path.join(self.tmp, 'win_cells.c')
        self.init = os.path.join(self.tmp, 'init.c')
        with open(self.win, 'w') as f:
            f.write(RAW_WIN_SRC)
        with open(self.init, 'w') as f:
            f.write(RAW_INIT_SRC)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def build(self, src, name, extra):
        out = os.path.join(self.tmp, name)
        r = subprocess.run([os.path.join(S1CC, 's1cc'), 'build', src, '-o', out,
                            '--regs', '0,1,2,3,4,5,6,7', '--no-fused'] + extra,
                           capture_output=True, text=True)
        return r, out

    def test_raw_cells_scale_one_bare_transfers(self):
        r, out = self.build(self.win, 'raw', ['--raw-state', 'W'])
        self.assertEqual(r.returncode, 0, device_safety_filtered(r.stderr)[-2000:])
        k = s1check.Kernel.read(os.path.join(out, 'voice.s1k'))
        reps = {s['name']: (s['s'], s['o']) for s in k.states}
        for w in ('W0', 'W1', 'W2', 'W3'):
            self.assertEqual(reps[w], (1.0, 0.0), f'{w}: --raw-state keeps the cell RAW (§7.1)')
        # the control: the p2ceil law of §7.1, untouched by the flag
        self.assertEqual(reps['S512'], (512.0, 0.0))
        self.assertEqual(reps['S64'], (64.0, 0.0))
        self.assertEqual(reps['S4'], (4.0, 0.0))
        # every store into a raw cell is a bare transfer: its register traces back to a load
        # (through copies and free shifts only): the cell's word is the window's word, no multiply
        prog = open(os.path.join(out, 'voice.s1k')).read().split('.dsp A', 1)[1]
        lines = [ln for ln in prog.split('\n') if ln and not ln.startswith('.')]
        prod = {}                                   # register -> (origin, line): in program order
        widx = {str(s['index']) for s in k.states if s['name'].startswith('W')}
        seen = 0
        for ln in lines:
            t = ln.replace(',', ' ').split()
            if not t:
                continue
            if t[0] == 'ld' and len(t) > 2:
                prod[t[1]] = ('ld', t[2])
            elif t[0] == 'mov' and len(t) > 2 and t[1] != t[2]:
                prod[t[1]] = prod.get(t[2], ('mov', t[2]))
            elif t[0] in ('shl', 'shr', 'shrn') and len(t) > 2 and t[1] != t[2]:
                prev = prod.get(t[2], (t[0], ln))   # a free power-of-two shift of a cell read is exact
                prod[t[1]] = (prev[0] if prev[0] == 'ld' else t[0], ln)
            elif t[0] == 'st' and len(t) > 2:
                m = re.match(r'\[\{S(\d+)\}\]$', t[2])
                if m and m.group(1) in widx:
                    self.assertEqual(prod[t[1]][0], 'ld',
                                     f'the store {ln}: a raw cell takes the window\'s word bare, not {prod[t[1]][1]}')
                    seen += 1
            elif t[0] not in ('hset', 'ldb5') and len(t) > 1:
                prod[t[1]] = (t[0], ln)             # real arithmetic: writes the destination
        self.assertEqual(seen, 4, 'all four window cells are stored')

    def test_raw_window_words_after_assembling(self):
        """the kernel assembles (asm/dspsched + asm/asm) and every machine word decodes with
        asm/disasm.py: the window copies add no multiply unit (the decoded program has exactly the
        muls of the one-unit listing: the loads of the cells move bare)"""
        import isa
        import disasm
        r, out = self.build(self.win, 'raw', ['--raw-state', 'W'])
        self.assertEqual(r.returncode, 0, device_safety_filtered(r.stderr)[-2000:])
        k = s1check.Kernel.read(os.path.join(out, 'voice.s1k'))
        base = s1check.layout(k)
        addr = dict(base, OUT=s1check.A_OUT)
        for j in range(k.dsps['A']['scratch']):
            addr[f'T{j}'] = s1check.SCRATCH0 + 2 * j
        addr['I'] = s1check.SCRATCH0 - 2
        words, code = s1check.program(k.place('A', addr), proven=True)
        text, report = disasm.program(words, isa.Table.load())
        self.assertEqual(report.get('raw', 0), 0, 'every word decodes (no verbatim raw lines)')
        units = '\n'.join(k.place('A', addr))
        self.assertEqual(text.count('mul'), units.count('mul'),
                         'no machine multiply appears beyond the listing\'s (the cell words move bare)')

    def test_raw_kernel_matches_the_reference(self):
        r, out = self.build(self.win, 'raw', ['--raw-state', 'W'])
        self.assertEqual(r.returncode, 0, device_safety_filtered(r.stderr)[-2000:])
        pa, _, _ = s1check.run_kernel(out, 57, 9600, {})
        ra, _ = s1check.run_ref(out, 57, 9600, {})
        self.assertGreater(s1check.snr(pa, ra), 100)        # measured 127 dB: the raw band round-trips

    def test_scaled_control_keeps_the_p2ceil_law(self):
        r, out = self.build(self.win, 'scaled', [])
        self.assertEqual(r.returncode, 0, device_safety_filtered(r.stderr)[-2000:])
        k = s1check.Kernel.read(os.path.join(out, 'voice.s1k'))
        reps = {s['name']: (s['s'], s['o']) for s in k.states}
        self.assertEqual(reps['W0'], (1024.0, 0.0))         # p2ceil(666.51) = 1024, as §7.1 says
        self.assertEqual(reps['W1'], (1024.0, 0.0))

    def test_raw_init_law(self):
        r, out = self.build(self.init, 'init', ['--raw-state', 'Wa,Wb'])
        self.assertEqual(r.returncode, 0, device_safety_filtered(r.stderr)[-2000:])
        self.assertIn('W910', r.stderr)                     # Wb: 600 >= 512, no first-sample mad
        r2, _ = self.build(self.init, 'init2', ['--raw-state', 'Wa,Wb', '--no-exact-init'])
        self.assertEqual(r2.returncode, 0, device_safety_filtered(r2.stderr)[-2000:])
        self.assertIn('W907', r2.stderr)                    # Wa: 3.0, the ring starts at 0
        r3, _ = self.build(self.init, 'init3', ['--raw-state', 'Wi'])
        self.assertNotEqual(r3.returncode, 0)
        self.assertIn('E129', r3.stderr)                    # an integer is not a window cell
