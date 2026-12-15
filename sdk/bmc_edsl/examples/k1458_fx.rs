// SEG_1458 — Largest 100%-certified audio DSP segment in the MC-101 firmware
// (chan 5 = DSP5; 1,316 halfwords / 148 VLIW instructions / 612 unit ops;
// 123 exact + 25 measured, 0 inferred, 0 raw; sig {delay: 86, param: 130}).
//
// Topology (faithful to `disasm.program(seg1458)`):
//   1. Stereo input gain (`[2008]/[2009] * [c2d2]`) + 2x2 poked cross-matrix
//   2. Dual-lane 3-section IIR pre-filter (`0352..035a`, `0360..0368`)
//   3. Stereo pre-delay (`4014..4019`) + 4-stage Schroeder allpass diffuser
//      (`401a..4029` -> `036e/036f`)
//   4. 6 parallel stereo reverb tank branches (`b in 0..6`):
//      feedback mix + dual-section damping filter (`0370..03ab`, `c277..c2ca`)
//      + allpass diffuser (`402a..4065`) -> branch taps `03ac..03b7`
//   5. 6-branch stereo sum + cross-coupled output stage (`4066..4069`,
//      `03b8..03bf`) + final output gain `[c2cd]` -> `[200a]/[200b]`.

use bmc_edsl::prelude::*;

pub fn seg1458() -> Kernel {
    build_kernel("seg1458", |k| {
        let in_a = k.slot(0x2008);
        let in_b = k.slot(0x2009);
        let out_a = k.slot(0x200a);
        let out_b = k.slot(0x200b);

        let master_scale = k.slot(0xc2d2);
        let diff_gain = k.slot(0xc2cb);
        let tank_diff_gain = k.slot(0xc2cc);
        let out_gain = k.slot(0xc2cd);
        let rot_c = k.slot(0xc25e);

        // 1. Stereo input gain + 2x2 runtime-poked cross-matrix (lines 1..4)
        let g = master_scale.get();
        let xa = (in_a.get() * g).round();
        let xb = (in_b.get() * g).round();

        let m_aa = k.poked32("in_mat_aa", 1.0);
        let m_ab = k.poked32("in_mat_ab", 0.0);
        let m_bb = k.poked32("in_mat_bb", 1.0);
        let m_ba = k.poked32("in_mat_ba", 0.0);

        let mut ya = (xa * m_aa + xb * m_ab).round();
        let mut yb = (xb * m_bb + xa * m_ba).round();

        // 2. Dual-lane 3-section runtime-poked IIR pre-filter (lines 4..16)
        k.slot(0x0352).set(ya);
        k.slot(0x0360).set(yb);

        let s_a = [
            k.slot(0x0353), k.slot(0x0354), k.slot(0x0355), k.slot(0x0356),
            k.slot(0x0357), k.slot(0x0358), k.slot(0x0359), k.slot(0x035a),
        ];
        let s_b = [
            k.slot(0x0361), k.slot(0x0362), k.slot(0x0363), k.slot(0x0364),
            k.slot(0x0365), k.slot(0x0366), k.slot(0x0367), k.slot(0x0368),
        ];

        // Section 0 (0353/0355 -> 0354)
        let p0a = k.poked32("pre0_a0", 0.0);
        let p0b = k.poked32("pre0_b0", 0.0);
        let p0c = k.poked32("pre0_a1", 1.0);
        let p0d = k.poked32("pre0_b1", 1.0);
        let p0e = k.poked32("pre0_a2", 0.0);
        let p0f = k.poked32("pre0_b2", 0.0);
        let t1a = (s_a[0].get() * p0a).round();
        let t1b = (s_b[0].get() * p0b).round();
        ya = (ya * p0c + t1a + s_a[2].get() * p0e).round();
        yb = (yb * p0d + t1b + s_b[2].get() * p0f).round();
        s_a[1].set(ya);
        s_b[1].set(yb);

        // Section 1 (0355/0357 -> 0356)
        let p1a = k.poked32("pre1_a0", 0.0);
        let p1b = k.poked32("pre1_b0", 0.0);
        let p1c = k.poked32("pre1_a1", 1.0);
        let p1d = k.poked32("pre1_b1", 1.0);
        let p1e = k.poked32("pre1_a2", 0.0);
        let p1f = k.poked32("pre1_b2", 0.0);
        let u1a = (s_a[2].get() * p1a).round();
        let u1b = (s_b[2].get() * p1b).round();
        ya = (ya * p1c + u1a + s_a[4].get() * p1e).round();
        yb = (yb * p1d + u1b + s_b[4].get() * p1f).round();
        s_a[3].set(ya);
        s_b[3].set(yb);

        // Section 2 (0357/0358/0359/035a -> 0358)
        let p2a = k.poked32("pre2_a0", 0.0);
        let p2b = k.poked32("pre2_b0", 0.0);
        let p2c = k.poked32("pre2_a1", 0.0);
        let p2d = k.poked32("pre2_b1", 0.0);
        let p2e = k.poked32("pre2_a2", 1.0);
        let p2f = k.poked32("pre2_b2", 1.0);
        let p2g = k.poked32("pre2_a3", 0.0);
        let p2h = k.poked32("pre2_b3", 0.0);
        let p2i = k.poked32("pre2_a4", 0.0);
        let p2j = k.poked32("pre2_b4", 0.0);
        let v1a = (s_a[4].get() * p2a + s_a[5].get() * p2c).round();
        let v1b = (s_b[4].get() * p2b + s_b[5].get() * p2d).round();
        ya = (ya * p2e + v1a + s_a[6].get() * p2g + s_a[7].get() * p2i).round();
        yb = (yb * p2f + v1b + s_b[6].get() * p2h + s_b[7].get() * p2j).round();
        s_a[5].set(ya);
        s_b[5].set(yb);

        // 3. Pre-delay + cross-diffuser + 4-stage Schroeder allpass (lines 16..36)
        let g2 = master_scale.get();
        k.slot(0x4014).set((ya * g2).round());
        k.slot(0x4015).set((yb * g2).round());

        let rc = rot_c.get();
        let d0a = k.slot(0x4016).get();
        let d1a = k.slot(0x4017).get();
        let d0b = k.slot(0x4018).get();
        let d1b = k.slot(0x4019).get();
        let mut da = ((d0a * rc - d1a * rc + d1a) * g2).round();
        let mut db = ((d0b * rc - d1b * rc + d1b) * g2).round();

        let dg = diff_gain.get();
        for stage in 0u16..4 {
            let ka = (dg * k.poked32(&format!("ap{stage}_ka"), 0.5)).round();
            let kb = (dg * k.poked32(&format!("ap{stage}_kb"), 0.5)).round();
            let tap_a = k.slot(0x4022 + 2 * stage).get();
            let tap_b = k.slot(0x4023 + 2 * stage).get();
            let w_a = ((da + ka * tap_a) * g2).round();
            let w_b = ((db + kb * tap_b) * g2).round();
            k.slot(0x401a + 2 * stage).set(w_a);
            k.slot(0x401b + 2 * stage).set(w_b);
            da = (tap_a + ka * w_a).round();
            db = (tap_b + kb * w_b).round();
        }
        k.slot(0x036e).set(da);
        k.slot(0x036f).set(db);

        // 4. 6 parallel stereo reverb tank branches (lines 37..127)
        // Store each branch's tap to [03ac..03b7] and reload at step 5 (matching stock lines 128..133).
        for b in 0u16..6 {
            let st_a_base = 0x0370 + 0x0a * b;
            let st_b_base = st_a_base + 5;
            let mix_base = 0xc25f + 4 * b;
            let filt_base = 0xc277 + 0x0e * b;
            let dly_base = 0x402a + 0x0a * b;

            let fb_a = k.slot(dly_base + 6).get();
            let fb_b = k.slot(dly_base + 8).get();
            let mut ta = (fb_a * k.slot(mix_base + 2).get()
                + k.slot(0x036e).get() * k.slot(mix_base).get())
                .round();
            let mut tb = (fb_b * k.slot(mix_base + 3).get()
                + k.slot(0x036f).get() * k.slot(mix_base + 1).get())
                .round();

            // 2-section damping/tone filter per tank branch
            let z4a = k.slot(st_a_base + 4).get();
            let z4b = k.slot(st_b_base + 4).get();
            ta = (ta + z4a * k.slot(filt_base + 12).get()).round();
            tb = (tb + z4b * k.slot(filt_base + 13).get()).round();
            k.slot(st_a_base + 3).set(ta);
            k.slot(st_b_base + 3).set(tb);

            let f2a = (z4a * k.slot(filt_base + 10).get()).round();
            let f2b = (z4b * k.slot(filt_base + 11).get()).round();
            ta = (ta + f2a * k.slot(filt_base + 8).get()
                + k.slot(st_a_base + 2).get() * k.slot(filt_base + 6).get())
                .round();
            tb = (tb + f2b * k.slot(filt_base + 9).get()
                + k.slot(st_b_base + 2).get() * k.slot(filt_base + 7).get())
                .round();

            let z1a = k.slot(st_a_base + 1).get();
            let z1b = k.slot(st_b_base + 1).get();
            ta = ((ta + z1a * k.slot(filt_base + 4).get()) * k.slot(filt_base).get()).round();
            tb = ((tb + z1b * k.slot(filt_base + 5).get()) * k.slot(filt_base + 1).get()).round();
            k.slot(st_a_base).set(ta);
            k.slot(st_b_base).set(tb);

            ta = (ta + z1a * k.slot(filt_base + 2).get()).round();
            tb = (tb + z1b * k.slot(filt_base + 3).get()).round();

            // Tank allpass + delay line write
            let tg = tank_diff_gain.get();
            let tka = (tg * k.poked32(&format!("tank{b}_ka"), 0.5)).round();
            let tkb = (tg * k.poked32(&format!("tank{b}_kb"), 0.5)).round();
            let ap_in_a = k.slot(dly_base + 2).get();
            let ap_in_b = k.slot(dly_base + 3).get();
            let gs = master_scale.get();
            let ap_w_a = ((ta + tka * ap_in_a) * gs).round();
            let ap_w_b = ((tb + tkb * ap_in_b) * gs).round();
            k.slot(dly_base).set(ap_w_a);
            k.slot(dly_base + 1).set(ap_w_b);
            let ap_out_a = (ap_in_a + tka * ap_w_a).round();
            let ap_out_b = (ap_in_b + tkb * ap_w_b).round();
            k.slot(dly_base + 4).set(ap_out_a);
            k.slot(dly_base + 5).set(ap_out_b);

            let tap_out_a = (k.slot(dly_base + 7).get() * gs).round();
            let tap_out_b = (k.slot(dly_base + 9).get() * gs).round();
            k.slot(0x03ac + 2 * b).set(tap_out_a);
            k.slot(0x03ad + 2 * b).set(tap_out_b);
        }

        // 5. 6-branch stereo sum + cross-coupled output stage + post-EQ (lines 128..146)
        let s_a0 = (k.slot(0x03ac).get() + k.slot(0x03ae).get() + k.slot(0x03b0).get()).round();
        let s_a1 = (k.slot(0x03b2).get() + k.slot(0x03b4).get() + k.slot(0x03b6).get()).round();
        let sum_a = (s_a0 + s_a1).round();
        let s_b0 = (k.slot(0x03ad).get() + k.slot(0x03af).get() + k.slot(0x03b1).get()).round();
        let s_b1 = (k.slot(0x03b3).get() + k.slot(0x03b5).get() + k.slot(0x03b7).get()).round();
        let sum_b = (s_b0 + s_b1).round();

        let wet_scale = sum_a.bic(k.poked32("wet_bic_scale", 1.0));
        let mut wa = (sum_a * wet_scale).round();
        let mut wb = (sum_b * wet_scale).round();
        k.slot(0x4066).set(wa);
        k.slot(0x4067).set(wb);

        let fb_r = k.slot(0x4069).get();
        let fb_l = k.slot(0x4068).get();
        let c_neg = imm32(-0.096_496_581_8);
        let c_mid = fb_r.bic(imm32(-0.117_614_745_9));
        let c_hi = fb_r.bic(imm32(0.585_968_018));
        let c_poked = fb_r.bic(k.poked32("post_bic", 0.0));

        let ca = ((fb_r * c_neg + wb * c_mid + k.slot(0x03bb).get() * c_hi) * c_poked).round();
        let cb = ((fb_l * c_neg + wa * c_mid + k.slot(0x03b9).get() * c_hi) * c_poked).round();
        k.slot(0x03ba).set(ca);
        k.slot(0x03b8).set(cb);

        let post_mix = k.slot(0xc2ce).get();
        let p_a1 = k.slot(0xc2d1).get();
        let p_a2 = k.slot(0xc2d0).get();
        let p_b1 = k.slot(0xc2cf).get();
        let z_a = k.slot(0x03bd).get();
        let z_b = k.slot(0x03bf).get();
        wa = (wa + ca * post_mix + z_a * p_a1).round();
        wb = (wb + cb * post_mix + z_b * p_a1).round();
        k.slot(0x03bc).set(wa);
        k.slot(0x03be).set(wb);

        wa = (wa + (z_a * p_a2).round() * p_b1).round();
        wb = (wb + (z_b * p_a2).round() * p_b1).round();

        let og = out_gain.get();
        out_a.set(wa * og);
        out_b.set(wb * og);
    })
}
