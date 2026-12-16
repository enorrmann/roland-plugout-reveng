use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use bmc_edsl::bridge::BridgeSpec;
use bmc_edsl::bridge_validate::{IsaDoc, ValidatedIsa, validate_bridge};
use bmc_edsl::prelude::*;
use bmc_edsl::sched_export::{
    ExportConfig, ExportError, SpillKind, export_kernel_bundle,
};
use bmc_edsl::system::{CoreId, DspSystem, IomdWindow};

#[allow(dead_code)]
mod k845_example {
    include!("../examples/k845_comp.rs");
}

#[allow(dead_code)]
mod chorus_example {
    use bmc_edsl::prelude::*;
    include!("../examples/stereo_chorus_ladder.rs");
}

#[allow(dead_code)]
mod k1458_example {
    include!("../examples/k1458_fx.rs");
}

fn load_isa_and_bridge() -> (PathBuf, IsaDoc, BridgeSpec, ValidatedIsa) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let isa_path = root.join("../../asm/isa.json");
    let bridge_path = root.join("isa_bridge.toml");
    let isa: IsaDoc =
        serde_json::from_str(&std::fs::read_to_string(&isa_path).unwrap()).unwrap();
    let bridge: BridgeSpec =
        toml::from_str(&std::fs::read_to_string(&bridge_path).unwrap()).unwrap();
    let validated = validate_bridge(&isa, &bridge).expect("bridge must validate");
    (isa_path, isa, bridge, validated)
}

fn run_py_pipeline(
    name: &str,
    exported: &bmc_edsl::sched_export::ExportedKernel,
    isa_path: &Path,
    sched_mode: &str,
) -> serde_json::Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out_dir = root.join("target/e2e");
    std::fs::create_dir_all(&out_dir).unwrap();

    let bundle_path = out_dir.join(format!("{name}.bundle.json"));
    let sched_path = out_dir.join(format!("{name}.sched.json"));
    let asm_path = out_dir.join(format!("{name}.asm.json"));

    std::fs::write(&bundle_path, serde_json::to_string_pretty(exported).unwrap()).unwrap();

    let venv_py = root.join(".venv/bin/python");
    let py = if let Ok(env_py) = std::env::var("BMC_EDSL_PYTHON") {
        PathBuf::from(env_py)
    } else if venv_py.exists() {
        venv_py
    } else {
        PathBuf::from("python3")
    };

    let sched_out = Command::new(&py)
        .arg(root.join("sched/cpsat_sched.py"))
        .arg("--isa")
        .arg(isa_path)
        .arg("--block")
        .arg(&bundle_path)
        .arg("--mode")
        .arg(sched_mode)
        .arg("--time-limit")
        .arg("15")
        .arg("--out")
        .arg(&sched_path)
        .output()
        .expect("run cpsat_sched.py");
    assert!(
        sched_out.status.success(),
        "cpsat_sched.py failed for {name}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&sched_out.stdout),
        String::from_utf8_lossy(&sched_out.stderr)
    );

    let emit_out = Command::new(&py)
        .arg(root.join("sched/emit_asm.py"))
        .arg("--schedule")
        .arg(&sched_path)
        .arg("--bundle")
        .arg(&bundle_path)
        .arg("--out")
        .arg(&asm_path)
        .output()
        .expect("run emit_asm.py");
    assert!(
        emit_out.status.success(),
        "emit_asm.py failed for {name}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&emit_out.stdout),
        String::from_utf8_lossy(&emit_out.stderr)
    );

    let emitted: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&asm_path).unwrap()).unwrap();
    let words = emitted["words"].as_array().expect("words array");
    assert!(!words.is_empty(), "{name}: emitted 0 words");

    // Round-trip disassemble via `asm/disasm.py` (quarantine="off") -> 0 raw lines!
    let disasm_check = Command::new(&py)
        .arg("-c")
        .arg(
            "import json, sys; sys.path.insert(0, sys.argv[1]); import isa, disasm; \
             d = json.load(open(sys.argv[2])); t = isa.Table.load(quarantine='off'); \
             txt, rep = disasm.program(d['words'], t, 'TEST'); \
             raw_n = rep.get('statuses', {}).get('raw', 0); \
             print(f'words={len(d[\"words\"])} raw_statuses={raw_n}'); \
             assert raw_n == 0, f'disasm produced {raw_n} raw instructions:\\n{txt}'"
        )
        .arg(root.join("../../asm"))
        .arg(&asm_path)
        .output()
        .expect("run disasm roundtrip check");
    assert!(
        disasm_check.status.success(),
        "disasm roundtrip failed for {name}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&disasm_check.stdout),
        String::from_utf8_lossy(&disasm_check.stderr)
    );
    emitted
}

#[test]
fn e2e_k845_comp_full_pipeline() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();
    let mut sys = DspSystem::new();
    sys.add_stock_segment(CoreId::Dsp4, k845_example::seg0845());
    let build = sys.link().expect("link k845");
    let linked = &build.cores[CoreId::Dsp4.index()].segments[0].kernel;

    let exported = export_kernel_bundle(
        linked,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("export k845");

    println!(
        "k845: {} insts, spill_reports={:?}",
        exported.blocks[0].insts.len(),
        exported.spill_reports
    );

    let emitted = run_py_pipeline("k845_comp", &exported, &isa_path, "auto");
    let relocs = emitted["poked_relocations"].as_array().unwrap();
    println!(
        "k845 emitted {} words, {} poked relocations",
        emitted["word_count"],
        relocs.len()
    );
    assert!(
        relocs.len() >= 9,
        "expected >= 9 poked relocations (poly_c + biquad), got {}",
        relocs.len()
    );
}

#[test]
fn e2e_stereo_chorus_ladder_full_pipeline() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();
    let mut sys = DspSystem::new();
    let in_l = sys.alloc_bus(IomdWindow::Iomd1, 1).unwrap();
    let in_r = sys.alloc_bus(IomdWindow::Iomd1, 1).unwrap();
    let out_l = sys.alloc_bus(IomdWindow::Iomd0, 1).unwrap();
    let out_r = sys.alloc_bus(IomdWindow::Iomd0, 1).unwrap();

    sys.add_instance(
        CoreId::Dsp5,
        "chorus0",
        chorus_example::stereo_chorus_ladder(),
        BTreeMap::from([
            ("in_l".into(), in_l),
            ("in_r".into(), in_r),
            ("out_l".into(), out_l),
            ("out_r".into(), out_r),
        ]),
    );
    let build = sys.link().expect("link chorus");
    let linked = &build.cores[CoreId::Dsp5.index()].segments[0].kernel;

    let exported = export_kernel_bundle(
        linked,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("export chorus");

    let emitted = run_py_pipeline("stereo_chorus_ladder", &exported, &isa_path, "auto");
    let asm_src = emitted["asm"].as_str().unwrap();
    let cmp_line = asm_src
        .lines()
        .find(|l| l.contains("cmp "))
        .expect("stereo_chorus_ladder must emit a cmp instruction");
    // `alu_b.cmp` computes flags of `rD + Y` (`X` is unused -> `r0`, never `cmp r0, rN, #...` with rN!=r0).
    let cmp_tok = cmp_line
        .split('|')
        .map(str::trim)
        .find(|u| u.starts_with("cmp "))
        .unwrap();
    let cmp_args: Vec<&str> = cmp_tok["cmp ".len()..].split(',').map(str::trim).collect();
    assert_eq!(cmp_args.len(), 3, "unexpected cmp format: {cmp_tok}");
    assert_eq!(cmp_args[1], "r0", "cmp unused X slot must be r0, got: {cmp_tok}");
    println!("stereo_chorus_ladder emitted {} words (cmp: {cmp_tok})", emitted["word_count"]);
}

#[test]
fn register_pressure_remat_and_belady_spill_and_strict_mode() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();

    // Build a kernel with >8 simultaneously live values even after `sink_readonly_loads`:
    // 9 Bank-6 params + 9 computed temps all kept live until the final sum.
    let k = build_kernel("high_pressure", |k| {
        let in0 = k.slot(0x2030);
        let out0 = k.slot(0x2032);
        let p: Vec<Slot> = (0..9).map(|i| k.slot(0xC1F4 + i)).collect();
        let x = in0.get();

        let pv: Vec<Sig> = p.iter().map(|s| s.get()).collect();
        let t: Vec<Sig> = (0..9).map(|i| (x * pv[i] + 0.125 * (i as f64 + 1.0)).round()).collect();

        // Force all 9 computed temps + all 9 param loads to be live across a barrier chain.
        let mut acc = t[0];
        for i in 1..9 {
            acc = (acc + t[i]).round();
        }
        for i in 0..9 {
            acc = (acc + pv[i]).round();
        }
        out0.set(acc);
    });

    // 1. `--no-spill` strict mode must reject with `RegisterPressureExceeded`.
    let strict_cfg = ExportConfig { allow_spill: false, ..ExportConfig::default() };
    let err = export_kernel_bundle(&k, &isa, &bridge, &validated, &strict_cfg, &BTreeMap::new())
        .expect_err("strict --no-spill must reject >8 live values");
    match err {
        ExportError::RegisterPressureExceeded { peak_live, .. } => {
            assert!(peak_live > 8, "expected peak_live > 8, got {peak_live}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // 2. Default spill-enabled mode must reduce peak_live <= 8 using Stage A + Stage B and assemble!
    let exported = export_kernel_bundle(
        &k,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("spilling pass must succeed");
    let rep = &exported.spill_reports[0];
    assert!(rep.initial_peak_live > 8);
    assert!(rep.final_peak_live <= 8, "final_peak_live={}", rep.final_peak_live);
    assert!(
        rep.events.iter().any(|e| matches!(e.kind, SpillKind::Rematerialized)),
        "expected at least one Stage A rematerialization event: {:?}",
        rep.events
    );
    let emitted = run_py_pipeline("high_pressure", &exported, &isa_path, "auto");
    println!(
        "high_pressure: peak {} -> {} ({} events), emitted {} words",
        rep.initial_peak_live,
        rep.final_peak_live,
        rep.events.len(),
        emitted["word_count"]
    );
}

#[test]
fn rolling_window_cpsat_scales_beyond_120_ops() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();

    // Build a 140-op straight-line cascaded filter chain (> 100 ops -> triggers Tier 3 rolling window).
    let k = build_kernel("large_chain", |k| {
        let in0 = k.slot(0x2030);
        let out0 = k.slot(0x2032);
        let gain = k.slot(0xC1F4).get();
        let mut x = in0.get();
        for i in 0..35 {
            let st = k.slot(0x0080 + i);
            let y = (x * 0.5 + st.get() * 0.5).round();
            st.set(y);
            x = (y * gain).round();
        }
        out0.set(x);
    });

    let exported = export_kernel_bundle(
        &k,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("export large_chain");
    assert!(
        exported.blocks[0].insts.len() > 100,
        "expected >100 ops to trigger Tier 3 rolling window, got {}",
        exported.blocks[0].insts.len()
    );

    let emitted = run_py_pipeline("large_chain", &exported, &isa_path, "auto");
    println!(
        "large_chain ({} ops): rolling-window CP-SAT emitted {} words",
        exported.blocks[0].insts.len(),
        emitted["word_count"]
    );
}

#[test]
fn e2e_k1458_fx_largest_certified_audio_segment() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();
    let mut sys = DspSystem::new();
    sys.add_stock_segment(CoreId::Dsp5, k1458_example::seg1458());
    let build = sys.link().expect("link k1458_fx");
    let linked = &build.cores[CoreId::Dsp5.index()].segments[0].kernel;

    let exported = export_kernel_bundle(
        linked,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("export k1458_fx");
    let rep = &exported.spill_reports[0];
    let n_ops = exported.blocks[0].insts.len();
    assert!(n_ops > 400, "expected >400 ops for seg1458, got {n_ops}");

    let emitted = run_py_pipeline("k1458_fx", &exported, &isa_path, "auto");
    let relocs = emitted["poked_relocations"].as_array().unwrap();
    println!(
        "k1458_fx ({} ops, peak {} -> {}, {} spill events): emitted {} halfwords (stock 1316), {} poked relocs",
        n_ops,
        rep.initial_peak_live,
        rep.final_peak_live,
        rep.events.len(),
        emitted["word_count"],
        relocs.len()
    );
    assert!(
        relocs.len() >= 40,
        "expected >= 40 poked relocations for seg1458, got {}",
        relocs.len()
    );
}

#[test]
fn e2e_dpc_ldb5d_table_load_roundtrip() {
    let (isa_path, isa, bridge, validated) = load_isa_and_bridge();
    let k = build_kernel("dpc_ldb5d", |k| {
        let p0 = k.slot(0xa000);
        let p1 = k.slot(0xa025);
        let out = k.slot(0x2032);
        out.set((p0.get() + p1.get()).round());
    });
    let mut sys = DspSystem::new();
    sys.add_stock_segment(CoreId::Dsp4, k);
    let build = sys.link().expect("link dpc_ldb5d");
    let linked = &build.cores[CoreId::Dsp4.index()].segments[0].kernel;
    let exported = export_kernel_bundle(
        linked,
        &isa,
        &bridge,
        &validated,
        &ExportConfig::default(),
        &BTreeMap::new(),
    )
    .expect("export dpc_ldb5d");
    let emitted = run_py_pipeline("dpc_ldb5d", &exported, &isa_path, "auto");
    let asm_text = emitted["asm"].as_str().unwrap();
    assert!(
        asm_text.contains("ldb5d "),
        "expected compact 1-word ldb5d for 0xa000..0xa0ff, got:\n{asm_text}"
    );
}
