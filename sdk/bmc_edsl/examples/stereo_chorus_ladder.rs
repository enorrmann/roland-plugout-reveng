pub fn stereo_chorus_ladder() -> Kernel {
    build_kernel("stereo_chorus_ladder", |k| {
        let in_l = k.io_in("in_l");
        let in_r = k.io_in("in_r");
        let cutoff = k.param("cutoff");
        let res = k.param("resonance");
        let lfo_inc = k.param("lfo_inc");
        let delay_depth = k.param("delay_depth");

        // Auto-allocated persistent state
        let lfo_phase = k.state("lfo_phase");
        let stages = [k.state("s0"), k.state("s1"), k.state("s2"), k.state("s3")];

        // Hardware phase-shaping LFO (lowers to ph_wrap + ph_tri)
        let phase = (lfo_phase.get() + lfo_inc.get()).wrap();
        lfo_phase.set(phase);
        let tri = phase.tri();

        // 4-pole ladder unrolled at Rust host runtime into flat SSA
        let mut x = (in_l.get() - stages[3].get() * res.get()).clamp_unit();
        for s in &stages {
            let y = s.get() + cutoff.get() * (x - s.get());
            s.set(y);
            x = y;
        }

        // Hardware interpolated delay tap (lowers to hset + tapreq_h5 + Bank-2 loads)
        let tap_addr = (tri * delay_depth.get() + 0.25).clamp(0.0, 1.0);
        let (s0, s1, frac) = k.delay_tap3(HReg::H5, tap_addr);
        let wet = s0 + frac * (s1 - s0);

        // Branchless hardware predication (lowers to cmp + setflags + Op::Select)
        let gated = select(wet.abs().gt(0.000_1), wet, Sig::ZERO);

        k.io_out("out_l", x + gated * 0.5);
        k.io_out("out_r", in_r.get() + gated * 0.5);
    })
}