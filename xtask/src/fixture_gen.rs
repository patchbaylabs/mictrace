//! `cargo xtask fixture-gen` (spec/08-fault-detection.md §8.5, §8.9).

pub fn run(_args: &[String]) -> anyhow::Result<()> {
    println!(
        "contract: cargo xtask fixture-gen\n\
         - synthesizes labeled fixtures at test time: impulse trains, gate-shaped dropouts,\n\
           one-pole HF-rolloff ramps, envelope-pumping modulation -- with exact ground truth\n\
         - nothing synthetic is written to the repo, and nothing synthetic counts toward the\n\
           acceptance gate; the gate and calibration always run against real recordings\n\
         - stub: not yet implemented"
    );
    Ok(())
}
