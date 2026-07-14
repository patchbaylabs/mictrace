//! `cargo xtask calibrate` (spec/08-fault-detection.md §8.8).

pub fn run(_args: &[String]) -> anyhow::Result<()> {
    println!(
        "contract: cargo xtask calibrate\n\
         - sweeps the free constants (click_rate k, feature-fusion weights, score threshold,\n\
           attack/release hysteresis) over the synced fixture corpus\n\
         - computes per-fault-class ROC curves, selects operating points meeting the acceptance\n\
           gate (precision >= 0.9 / recall >= 0.8)\n\
         - writes crates/mictrace-engine/src/scp_defaults.rs as a generated artifact with a\n\
           provenance header (fixtures.lock content hash, date, chosen operating points)\n\
         - CI checks the generated file is reproducible (hash matches); hand-edits are rejected\n\
           in review -- if a constant must move, the corpus or the sweep justifies it\n\
         - stub: not yet implemented"
    );
    Ok(())
}
