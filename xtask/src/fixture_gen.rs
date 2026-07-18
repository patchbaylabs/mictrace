//! `cargo xtask fixture-gen` (spec/08-fault-detection.md §8.5, §8.9).
//!
//! Runs the four synthetic generators in [`mictrace_engine::fixture_gen`] --
//! impulse trains, gate-shaped dropouts, HF-rolloff ramps, envelope pumping --
//! entirely in memory, and prints their exact ground truth. Per spec: "nothing
//! synthetic is written to the repo, and nothing synthetic counts toward the
//! acceptance gate; the gate and calibration always run against real
//! recordings" (§8.9) -- so by default this command touches no files at all.
//! The intended long-term consumer is unit tests (M3.5's detector tests import
//! `mictrace_engine::fixture_gen` directly and feed the output straight into
//! `fixture_gate::stream_events`/`score_events`, no disk round-trip needed);
//! this CLI exists so a human can sanity-check what the generators produce.
//!
//! `--preview <dir>` is the one opt-in exception: it materializes each
//! fixture as a real `audio.wav` + `fixture.json` under `<dir>` (reusing
//! `mictrace-engine`'s own replay-ring WAV writer, not a duplicate one) so a
//! human can actually listen to a synthetic click train or dropout. `<dir>`
//! is never the repo or the fixture corpus cache -- the caller picks it, and
//! nothing here defaults into either.

use mictrace_engine::fixture_gen::{
    envelope_pumping, gated_dropout, hf_rolloff_ramp, impulse_train, EnvelopePumpingConfig,
    GatedDropoutConfig, GeneratedFixture, HfRolloffRampConfig, ImpulseTrainConfig,
};
use mictrace_engine::replay::{ReplayReader, ReplayWriter};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: cargo xtask fixture-gen [--preview <dir>]";

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let preview_dir = parse_args(args)?;

    let generated: Vec<GeneratedFixture> = vec![
        impulse_train(ImpulseTrainConfig::default()),
        gated_dropout(GatedDropoutConfig::default()),
        hf_rolloff_ramp(HfRolloffRampConfig::default()),
        envelope_pumping(EnvelopePumpingConfig::default()),
    ];

    println!(
        "cargo xtask fixture-gen -- synthesized {} labeled fixture(s) in memory \
         (spec/08-fault-detection.md §8.9)",
        generated.len()
    );
    println!(
        "nothing synthetic is written to the repo or the mictrace-fixtures corpus by \
         default, and nothing synthetic counts toward the §8.8 acceptance gate\n"
    );

    for gen in &generated {
        let duration_s = gen.samples.len() as f64 / f64::from(gen.fixture.rate);
        println!(
            "  {:<24} {:>7} samples @ {:>6} Hz ({:>6.2}s), {} labeled region(s)",
            gen.fixture.class,
            gen.samples.len(),
            gen.fixture.rate,
            duration_s,
            gen.fixture.regions.len(),
        );
        for region in &gen.fixture.regions {
            println!("      [{:>7.3}s, {:>7.3}s)", region.start_s, region.end_s);
        }
    }

    if let Some(dir) = preview_dir {
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow::anyhow!("creating {}: {e}", dir.display()))?;
        println!(
            "\nwriting preview WAVs + fixture.json under {}",
            dir.display()
        );
        for gen in &generated {
            let class_dir = write_preview(&dir, gen)?;
            println!("  wrote {}", class_dir.display());
        }
    }

    Ok(())
}

fn parse_args(args: &[String]) -> anyhow::Result<Option<PathBuf>> {
    let mut preview_dir = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--preview" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--preview needs a directory\n{USAGE}"))?;
                preview_dir = Some(PathBuf::from(value));
                i += 2;
            }
            other => anyhow::bail!("unknown flag {other}\n{USAGE}"),
        }
    }
    Ok(preview_dir)
}

/// Writes `gen` under `<root>/<class>/{audio.wav,fixture.json}`, reusing
/// `mictrace-engine`'s replay-ring WAV export (`replay.rs`) rather than a
/// second hand-rolled writer. Returns the class directory written to.
fn write_preview(root: &Path, gen: &GeneratedFixture) -> anyhow::Result<PathBuf> {
    let class_dir = root.join(&gen.fixture.class);
    std::fs::create_dir_all(&class_dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", class_dir.display()))?;

    let capacity = gen.samples.len() as u64;
    let (mut writer, handle) = ReplayWriter::create_with_capacity(gen.fixture.rate, capacity)
        .map_err(|e| anyhow::anyhow!("sizing a preview ring for {}: {e}", gen.fixture.class))?;
    writer.append(&gen.samples);

    let reader = ReplayReader::open(&handle);
    let wav_path = class_dir.join("audio.wav");
    reader
        .export_wav(reader.valid_range(), &wav_path)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", wav_path.display()))?;

    let json_path = class_dir.join("fixture.json");
    gen.fixture
        .save(&json_path)
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", json_path.display()))?;

    Ok(class_dir)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mictrace_engine::fixture::Fixture;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-xtask-fixture-gen-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn parse_args_accepts_no_flags() {
        assert_eq!(parse_args(&[]).unwrap(), None);
    }

    #[test]
    fn parse_args_reads_preview_dir() {
        let args: Vec<String> = ["--preview", "/tmp/wherever"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            parse_args(&args).unwrap(),
            Some(PathBuf::from("/tmp/wherever"))
        );
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        let args: Vec<String> = vec!["--bogus".to_string()];
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn parse_args_rejects_a_dangling_preview_flag() {
        let args: Vec<String> = vec!["--preview".to_string()];
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn write_preview_round_trips_audio_and_ground_truth() {
        let root = temp_dir("round-trip");
        let gen = impulse_train(ImpulseTrainConfig {
            sample_rate: 48_000,
            duration_s: 1.0,
            impulse_rate_hz: 2.0,
            impulse_amplitude: 0.9,
            baseline_amplitude: 0.05,
            seed: 9,
        });

        let class_dir = write_preview(&root, &gen).unwrap();
        assert!(class_dir.join("audio.wav").exists());
        let loaded = Fixture::load(&class_dir.join("fixture.json")).unwrap();
        assert_eq!(loaded, gen.fixture);

        let _ = std::fs::remove_dir_all(&root);
    }
}
