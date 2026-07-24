mod calibrate;
mod fixture;
mod fixture_gen;
mod fixtures_lock;
mod label_track;
mod mine;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let result = match args.first().map(String::as_str) {
        Some("fixture") => fixture::run(&args[1..]),
        Some("calibrate") => calibrate::run(&args[1..]),
        Some("fixture-gen") => fixture_gen::run(&args[1..]),
        Some("mine") => mine::run(&args[1..]),
        _ => {
            print_usage();
            Ok(())
        }
    };

    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn print_usage() {
    println!(
        "usage: cargo xtask <command>\n\
         \n\
         commands:\n\
         \x20 fixture sync                 fetch fixtures.lock's pinned revision into .fixtures/\n\
         \x20 fixture new <class> <slug> [--labels <path>] [--wav <path>] [--mic <str>]\n\
         \x20                            [--method <str>] [--chain <str>] [--rate <hz>]\n\
         \x20                            [--source bench|contributed] [--license <str>]\n\
         \x20                            scaffold a new fixture, converting an external\n\
         \x20                            label-track export into fixture.json regions\n\
         \x20 fixture import <file>        import a *.mtfixture bundle (spec/08 §8.6, §8.9):\n\
         \x20                            validates it, then places a Stream A (full-audio)\n\
         \x20                            bundle under faults/<class>/NNN-slug/; a Stream B\n\
         \x20                            (feature-only) bundle has no home in that WAV-based\n\
         \x20                            layout, so this prints maintainer-PR guidance instead\n\
         \x20 fixture-gen [--preview <dir>]\n\
         \x20                            synthesize labeled fixtures in memory (impulse\n\
         \x20                            trains, gated dropouts, HF-rolloff ramps, envelope\n\
         \x20                            pumping); --preview writes audio.wav + fixture.json\n\
         \x20                            per class under <dir> for manual listening\n\
         \x20 calibrate [--check]         sweep the synced corpus, per-class ROC, write\n\
         \x20                            crates/mictrace-engine/src/fd_defaults.rs with\n\
         \x20                            corpus-hash provenance; --check verifies it's\n\
         \x20                            reproducible (CI mode) without writing; skips\n\
         \x20                            with a warning if the corpus isn't synced\n\
         \x20 mine <dir> [--threshold <score>] [--min-duration <s>]\n\
         \x20                            sweep per-track mono WAVs under <dir> through the\n\
         \x20                            real FD detector, writing an Audacity label-track\n\
         \x20                            sidecar per track (review aid; the show is never\n\
         \x20                            written anywhere) -- spec/08-fault-detection.md\n\
         \x20                            §8.9's mining bootstrap path. --threshold overrides\n\
         \x20                            the mining-tuned default alert score (well below\n\
         \x20                            FdConfig::default()'s production placeholder of 60,\n\
         \x20                            which no single isolated fault can cross pre-M3.7\n\
         \x20                            calibration) -- lower it further, or raise it on a\n\
         \x20                            noisy show that over-fires. --min-duration (default\n\
         \x20                            0.3s) drops candidates shorter than that -- at a\n\
         \x20                            near-noise-floor threshold, real recordings produce\n\
         \x20                            many sub-100ms runs that are threshold dithering on\n\
         \x20                            ambient noise, not real detections; 0 disables it\n\
         \x20 mine extract <track.wav> <start_s> <end_s> <class> <slug>\n\
         \x20                            [--labels <path>] [--lead-in <s>] [--lead-out <s>]\n\
         \x20                            [--out <dir>] [--mic <str>] [--method <str>]\n\
         \x20                            [--chain <str>] [--source bench|contributed]\n\
         \x20                            [--license <str>]\n\
         \x20                            slice a rights-cleared excerpt into a ready\n\
         \x20                            faults/<class>/NNN-slug/ fixture, region rebased\n\
         \x20                            to the clip's own timebase"
    );
}
