use std::path::Path;

use bmc_edsl::bridge::BridgeSpec;
use bmc_edsl::bridge_validate::{IsaDoc, validate_bridge};

#[allow(dead_code)]
mod k845_example {
    include!("../examples/k845_comp.rs");
}

#[allow(dead_code)]
mod chorus_example {
    use bmc_edsl::prelude::*;
    include!("../examples/stereo_chorus_ladder.rs");
}

#[test]
fn validate_isa_bridge_against_live_isa_json() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let isa_path = manifest_dir.join("../../asm/isa.json");
    let bridge_path = manifest_dir.join("isa_bridge.toml");

    let isa_text = std::fs::read_to_string(&isa_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", isa_path.display()));
    let bridge_text = std::fs::read_to_string(&bridge_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", bridge_path.display()));

    let isa: IsaDoc = serde_json::from_str(&isa_text).expect("parse isa.json");
    let bridge: BridgeSpec = toml::from_str(&bridge_text).expect("parse isa_bridge.toml");

    match validate_bridge(&isa, &bridge) {
        Ok(validated) => {
            assert!(
                validated.variant_to_rule.len() >= 170,
                "expected >= 170 certified variants, got {}",
                validated.variant_to_rule.len()
            );
            assert!(
                !validated.certified_classes.is_empty(),
                "expected certified VLIW classes"
            );
        }
        Err(errs) => {
            panic!(
                "validate_bridge failed with {} errors:\n{:#?}",
                errs.len(),
                &errs[..errs.len().min(20)]
            );
        }
    }
}

#[test]
fn examples_build_and_validate() {
    let k845 = k845_example::seg0845();
    k845.validate().expect("k845_comp kernel validate");
    assert!(!k845.blocks[0].insts.is_empty());

    let chorus = chorus_example::stereo_chorus_ladder();
    chorus.validate().expect("stereo_chorus_ladder kernel validate");
    assert!(!chorus.blocks[0].insts.is_empty());
}
