// SEG_0845 — Faithful semantic Rust eDSL port of stock MC-101 DSP4 segment 845
// (chan 4 = DSP4; 288 stock halfwords / 80 insns; 61 exact + 19 measured, 0 raw).
//
// Signal flow (matching `disasm.program(seg845)` lines 6..54):
//   1. Stereo input pre-gain (`[2030]/[2031] * [c1f4]`) -> mono detector sum (`* 0.024969100952148438`)
//   2. DC-blocking HPF (`0080..0082`, `-0.9990234375 / 0.998046875 / 0.9990234375`) -> `|.|`
//      -> 1-pole LPF (`0083..0085`, `0.0009765625 / 0.998046875`)
//   3. Drive/threshold (`* (env_drive * 32) * env_scale + env_bias`, clamped `[0.00115966796875, 1.55865478515625]`)
//      -> degree-5 runtime-poked polynomial (`c0..c5`, stock defaults `c1 = 1.0`, others `0.0`)
//   4. 2-tap resonant/gain smoother (`0086..0088`):
//      `s0 = 0.5 + z1 * 2.9981136322021484e-5 - z2`
//      `s1 = clamp_unit(z1 + poly * s0)` -> `[0086]`
//      `s2 = clamp_unit(z2 + poly * s1)` -> `[0087]`
//      `mod_gain = s1 * 2.0`
//   5. Stereo modulated wet/dry mix: `mix = wet + x * mod_depth_b` (`wet = x * mod_gain * mod_depth_a`)
//   6. Stereo 2-stage poked biquad (`0089..008c` L, `008d..0090` R) -> `* [c1fa]` -> `[2032]/[2033]`.

use bmc_edsl::prelude::*;

pub fn seg0845() -> Kernel {
    build_kernel("seg0845", |k| {
        // External I/O & host parameters (Bank 1 & Bank 6)
        let in_l = k.slot(0x2030);
        let in_r = k.slot(0x2031);
        let out_l = k.slot(0x2032);
        let out_r = k.slot(0x2033);

        let pre_gain = k.slot(0xc1f4);
        let env_bias = k.slot(0xc1f5);
        let env_drive = k.slot(0xc1f6);
        let env_scale = k.slot(0xc1f7);
        let mod_depth_a = k.slot(0xc1f8);
        let mod_depth_b = k.slot(0xc1f9);
        let out_gain = k.slot(0xc1fa);

        // Persistent Bank-0 state cells (exact stock addresses)
        let s0080 = k.slot(0x0080);
        let s0081 = k.slot(0x0081);
        let s0082 = k.slot(0x0082);
        let s0083 = k.slot(0x0083);
        let s0084 = k.slot(0x0084);
        let s0085 = k.slot(0x0085);
        let s0086 = k.slot(0x0086);
        let s0087 = k.slot(0x0087);
        let s0088 = k.slot(0x0088);

        let bq_l0 = k.slot(0x0089);
        let bq_l1 = k.slot(0x008a);
        let bq_l2 = k.slot(0x008b);
        let bq_l3 = k.slot(0x008c);
        let bq_r0 = k.slot(0x008d);
        let bq_r1 = k.slot(0x008e);
        let bq_r2 = k.slot(0x008f);
        let bq_r3 = k.slot(0x0090);

        // Runtime-poked immediates (stock template defaults: poly_c1 = 1.0, b0 = a0 = 1.0, rest 0.0)
        let poly_c0 = k.poked32("poly_c0", 0.0);
        let poly_c1 = k.poked32("poly_c1", 1.0);
        let poly_c2 = k.poked32("poly_c2", 0.0);
        let poly_c3 = k.poked32("poly_c3", 0.0);
        let poly_c4 = k.poked32("poly_c4", 0.0);
        let poly_c5 = k.poked32("poly_c5", 0.0);

        let bq_b0 = k.poked32("bq_b0", 1.0);
        let bq_b1 = k.poked32("bq_b1", 0.0);
        let bq_b2 = k.poked32("bq_b2", 0.0);
        let bq_a0 = k.poked32("bq_a0", 1.0);
        let bq_a1 = k.poked32("bq_a1", 0.0);
        let bq_a2 = k.poked32("bq_a2", 0.0);

        // 1. Stereo pre-gain + detector mono mix (lines 6..11)
        let g = pre_gain.get();
        let xl = (in_l.get() * g).round();
        let xr = (in_r.get() * g).round();

        let det_k = 0.024_969_100_952_148_438;
        let det_in = (xl * det_k + xr * det_k).round();
        let det_clamped = det_in.clamp_unit();

        // 2. DC-blocking HPF -> |.| -> 1-pole LPF (lines 10..15)
        let hpf_prev = (s0081.get() * -0.999_023_437_5 + s0082.get() * 0.998_046_875).round();
        let hpf = (det_clamped * 0.999_023_437_5 + hpf_prev).round();
        s0080.set(det_clamped);
        s0081.set(hpf);

        let hpf_abs = hpf.abs();
        let lpf_prev = (s0084.get() * 0.000_976_562_5 + s0085.get() * 0.998_046_875).round();
        let lpf = (hpf_abs * 0.000_976_562_5 + lpf_prev).round();
        s0083.set(hpf_abs);
        s0084.set(lpf);

        // 3. Drive/threshold & degree-5 polynomial (lines 14..25)
        let drive = (env_drive.get() * 32.0).round();
        let env_scaled = (lpf * drive).round();
        let x = (env_scaled * env_scale.get() + env_bias.get())
            .round()
            .clamp(0.001_159_667_968_75, 1.558_654_785_156_25);

        let x2 = (x * x).round();
        let x3 = (x2 * x).round();
        let p01 = (x * poly_c1 + poly_c0).round();
        let p03 = (x2 * poly_c2 + x3 * poly_c3 + p01).round();
        let x4 = (x3 * x).round();
        let x5 = (x2 * x3).round();
        let poly = (x4 * poly_c4 + x5 * poly_c5 + p03).round();

        // 4. 2-tap smoother (lines 26..32):
        //    `pow2 r0, 0` = 0.5, `mac_p1p2c0y` computes `s0 = 0.5 + z1 * 2.9981136322021484e-5 - z2`
        let z1 = s0087.get();
        let z2 = s0088.get();
        let s0 = (z1 * 2.998_113_632_202_148_4e-5 - z2 + 0.5).round();
        let s1 = (z1 + poly * s0).round().clamp_unit();
        s0086.set(s1);
        let s2 = (z2 + poly * s1).round().clamp_unit();
        s0087.set(s2);
        let mod_gain = (s1 * 2.0).round();

        // 5. Stereo modulated mix (lines 33..37)
        let ma = mod_depth_a.get();
        let mb = mod_depth_b.get();
        let wet_l = ((xl * mod_gain).round() * ma).round();
        let wet_r = ((xr * mod_gain).round() * ma).round();
        let mix_l = (wet_l + xl * mb).round();
        let mix_r = (wet_r + xr * mb).round();

        // 6. Stereo 2-stage poked biquad -> output gain (lines 38..54)
        let l_z1 = bq_l1.get();
        let l_z2 = bq_l2.get();
        let l_z3 = bq_l3.get();
        let r_z1 = bq_r1.get();
        let r_z2 = bq_r2.get();
        let r_z3 = bq_r3.get();

        bq_l0.set(mix_l);
        bq_r0.set(mix_r);

        let l_s1 = (((mix_l * bq_b0).round() + l_z1 * bq_b1).round() + l_z2 * bq_b2).round();
        let r_s1 = (((mix_r * bq_b0).round() + r_z1 * bq_b1).round() + r_z2 * bq_b2).round();
        bq_l1.set(l_s1);
        bq_r1.set(r_s1);

        let l_s2 = (((l_s1 * bq_a0).round() + l_z2 * bq_a1).round() + l_z3 * bq_a2).round();
        let r_s2 = (((r_s1 * bq_a0).round() + r_z2 * bq_a1).round() + r_z3 * bq_a2).round();
        bq_l2.set(l_s2);
        bq_r2.set(r_s2);

        let og = out_gain.get();
        out_l.set((l_s2 * og).round());
        out_r.set((r_s2 * og).round());
    })
}
