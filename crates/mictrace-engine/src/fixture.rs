//! `fixture.json` schema + loader for the `mictrace-fixtures` corpus
//! (spec/08-fault-detection.md §8.9).
//!
//! Consumed by three tools, per the spec's "programmatic consumption"
//! section: the fixture gate harness (M3.2, in this crate's `tests/`), the
//! calibration tool (`cargo xtask calibrate`, M3.7), and the fixture
//! scaffolding/import tooling (`cargo xtask fixture new`/`import`).
//!
//! This module does small, one-shot file I/O (a handful of KB-sized JSON
//! files, at test-collection or tool-startup time) -- not the real-time
//! audio path, so ordinary `std::fs`/`serde_json` calls are fine here, the
//! same way `replay.rs`'s WAV export already does off-tick file I/O.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The only `schema_ver` this loader accepts. Bump alongside a breaking
/// `fixture.json` shape change, migrating existing corpus files in the same
/// PR (spec/08-fault-detection.md §8.9).
///
/// **v2** widened [`TelemetrySample`] from the single scripted
/// `rf_a_dbm`/`carrier` pair to the full "RF A/B, quality, battery,
/// carrier" set spec/08 §8.6 already names for a `*.mtfixture` bundle's
/// `telemetry.json`, and made `rf_a_dbm` optional — a receiver that reports
/// quality but no RF reading (or a `carrier: false` dropout with nothing to
/// report at all) is a real sample, not one to discard. Breaking in the
/// read-old-loader/new-file direction, hence the bump rather than a purely
/// additive change; the corpus held zero `fixture.json` files at the time,
/// so there was nothing to migrate.
pub const SCHEMA_VER: u32 = 2;

/// One `fixture.json`: the ground-truth annotation for a corpus WAV.
///
/// Field-for-field match of the schema in spec/08-fault-detection.md §8.9.
/// Unknown JSON fields are ignored rather than rejected (serde's default),
/// so the corpus can grow optional metadata without a loader/schema lockstep
/// bump every time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fixture {
    pub schema_ver: u32,
    /// Taxonomy slug (spec/08-fault-detection.md §8.1), e.g.
    /// `"solder-intermittent"`. Not validated against the taxonomy table
    /// here -- the table is free-text-documented prose, not a generated
    /// enum, and the loader shouldn't need a release to accept a new class.
    pub class: String,
    /// Where the fault actually manifests, in seconds from the start of the
    /// sibling `audio.wav`. Empty for `clean/` false-positive-gauntlet
    /// recordings, which have no fault to bound.
    #[serde(default)]
    pub regions: Vec<Region>,
    /// Scripted or real RF/telemetry context over the same window --
    /// wireless-artifact classes only (§8.3 fusion tests need both signals).
    #[serde(default)]
    pub telemetry: Vec<TelemetrySample>,
    /// Free-text mic model, e.g. `"DPA 4061"`.
    pub mic: String,
    /// How the fault was manufactured on the bench, e.g. "flexed known-broken
    /// TA4F at strain relief".
    pub method: String,
    /// Signal chain, e.g. "MOTU 8M ch 3, no processing".
    pub chain: String,
    /// Sample rate of `audio.wav`, Hz.
    pub rate: u32,
    pub source: Source,
    /// License grant for this fixture's audio, e.g. `"CC0"` or
    /// `"CC-BY-4.0"` (spec/08-fault-detection.md §8.6).
    pub license: String,
}

/// A labeled time span, in seconds from the start of `audio.wav`, where a
/// fault actually manifests.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub start_s: f64,
    pub end_s: f64,
}

impl Region {
    /// Whether `t_s` (seconds from the start of the recording) falls inside
    /// this region.
    pub fn contains(&self, t_s: f64) -> bool {
        t_s >= self.start_s && t_s < self.end_s
    }
}

/// One scripted or logged RF/telemetry sample, time-aligned to `audio.wav`.
///
/// Every reading but `carrier` is optional: receiver families differ in what
/// they report (spec/03 §3.6's normalization notes), and a bench-scripted
/// fixture only fills in the axes its fusion test actually exercises.
/// `None` means "not reported", never "zero" — a fusion rule must not read
/// an absent RF value as a full-scale dropout.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySample {
    /// Seconds from the start of the sibling `audio.wav`.
    pub t_s: f64,
    /// RF antenna A signal strength, dBm.
    #[serde(default)]
    pub rf_a_dbm: Option<f64>,
    /// RF antenna B signal strength, dBm.
    #[serde(default)]
    pub rf_b_dbm: Option<f64>,
    /// Audio/RF quality, normalized 0-5 across protocols (matches
    /// `mictrace_proto::TelemetryUpdate::quality`).
    #[serde(default)]
    pub quality: Option<u8>,
    /// Transmitter battery level, percent (0-100), normalized across
    /// protocols.
    #[serde(default)]
    pub battery: Option<u8>,
    pub carrier: bool,
}

/// Where a fixture's audio came from (spec/08-fault-detection.md §8.9's
/// `"source"` field: `"bench" | "contributed"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Manufactured on a bench per the §8.8 reproduction table.
    Bench,
    /// Arrived as a `*.mtfixture` import (`cargo xtask fixture import`,
    /// §8.6).
    Contributed,
}

/// Everything that can go wrong loading or saving a `fixture.json`.
#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error("reading {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("parsing {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path}: unsupported schema_ver {found} (this loader supports {SCHEMA_VER})")]
    UnsupportedSchemaVer { path: PathBuf, found: u32 },
    #[error("{path}: regions[{index}] end_s ({end_s}) must be greater than start_s ({start_s})")]
    InvalidRegion {
        path: PathBuf,
        index: usize,
        start_s: f64,
        end_s: f64,
    },
}

impl Fixture {
    /// Loads and validates a `fixture.json` file.
    pub fn load(path: &Path) -> Result<Self, FixtureError> {
        let text = fs::read_to_string(path).map_err(|source| FixtureError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let fixture: Fixture =
            serde_json::from_str(&text).map_err(|source| FixtureError::Json {
                path: path.to_path_buf(),
                source,
            })?;
        fixture.validate(path)?;
        Ok(fixture)
    }

    /// Validates, then serializes to pretty-printed JSON and writes to
    /// `path`, creating parent directories as needed. Used by
    /// `cargo xtask fixture new` scaffolding.
    pub fn save(&self, path: &Path) -> Result<(), FixtureError> {
        self.validate(path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| FixtureError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|source| FixtureError::Json {
            path: path.to_path_buf(),
            source,
        })?;
        fs::write(path, text).map_err(|source| FixtureError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    fn validate(&self, path: &Path) -> Result<(), FixtureError> {
        if self.schema_ver != SCHEMA_VER {
            return Err(FixtureError::UnsupportedSchemaVer {
                path: path.to_path_buf(),
                found: self.schema_ver,
            });
        }
        for (index, region) in self.regions.iter().enumerate() {
            if region.end_s <= region.start_s {
                return Err(FixtureError::InvalidRegion {
                    path: path.to_path_buf(),
                    index,
                    start_s: region.start_s,
                    end_s: region.end_s,
                });
            }
        }
        Ok(())
    }

    /// The sibling `audio.wav` beside a given `fixture.json` path, per the
    /// corpus layout (spec/08-fault-detection.md §8.9:
    /// `<class>/NNN-slug/{audio.wav,fixture.json}`).
    pub fn audio_path(fixture_json_path: &Path) -> PathBuf {
        match fixture_json_path.parent() {
            Some(dir) => dir.join("audio.wav"),
            None => PathBuf::from("audio.wav"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Self-cleaning temp file path, unique per test + process so parallel
    /// `cargo test` runners never collide (mirrors replay.rs's `TempPath`).
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mictrace-fixture-{}-{name}.json",
                std::process::id()
            ));
            let _ = fs::remove_file(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    const SPEC_EXAMPLE: &str = r#"
    {
      "schema_ver": 2,
      "class": "solder-intermittent",
      "regions": [
        { "start_s": 4.2, "end_s": 4.95 },
        { "start_s": 12.1, "end_s": 13.4 }
      ],
      "telemetry": [
        { "t_s": 12.0, "rf_a_dbm": -95, "rf_b_dbm": -92, "quality": 3, "battery": 68, "carrier": true }
      ],
      "mic": "DPA 4061",
      "method": "flexed known-broken TA4F at strain relief",
      "chain": "MOTU 8M ch 3, no processing",
      "rate": 48000,
      "source": "bench",
      "license": "CC0"
    }
    "#;

    #[test]
    fn parses_the_spec_example_fixture() {
        let tmp = TempPath::new("spec-example");
        fs::write(tmp.path(), SPEC_EXAMPLE).unwrap();

        let fixture = Fixture::load(tmp.path()).unwrap();

        assert_eq!(fixture.schema_ver, SCHEMA_VER);
        assert_eq!(fixture.class, "solder-intermittent");
        assert_eq!(
            fixture.regions,
            vec![
                Region {
                    start_s: 4.2,
                    end_s: 4.95
                },
                Region {
                    start_s: 12.1,
                    end_s: 13.4
                },
            ]
        );
        assert_eq!(
            fixture.telemetry,
            vec![TelemetrySample {
                t_s: 12.0,
                rf_a_dbm: Some(-95.0),
                rf_b_dbm: Some(-92.0),
                quality: Some(3),
                battery: Some(68),
                carrier: true,
            }]
        );
        assert_eq!(fixture.mic, "DPA 4061");
        assert_eq!(fixture.rate, 48_000);
        assert_eq!(fixture.source, Source::Bench);
        assert_eq!(fixture.license, "CC0");
    }

    #[test]
    fn regions_and_telemetry_default_to_empty_when_omitted() {
        let tmp = TempPath::new("clean-gauntlet");
        fs::write(
            tmp.path(),
            r#"{
                "schema_ver": 2,
                "class": "applause",
                "mic": "DPA 4061",
                "method": "n/a -- clean gauntlet recording",
                "chain": "MOTU 8M ch 3, no processing",
                "rate": 48000,
                "source": "bench",
                "license": "CC0"
            }"#,
        )
        .unwrap();

        let fixture = Fixture::load(tmp.path()).unwrap();

        assert!(fixture.regions.is_empty());
        assert!(fixture.telemetry.is_empty());
    }

    /// Schema v2's whole point: a reading that carries quality/battery but
    /// no RF figure survives instead of being dropped, and `None` stays
    /// distinguishable from a real zero (a fusion rule must not read an
    /// absent RF value as a full-scale dropout).
    #[test]
    fn telemetry_readings_omit_individual_axes_without_dropping_the_sample() {
        let tmp = TempPath::new("partial-telemetry");
        fs::write(
            tmp.path(),
            r#"{
                "schema_ver": 2,
                "class": "squelch-mute",
                "telemetry": [
                    { "t_s": 3.0, "quality": 0, "carrier": false },
                    { "t_s": 4.0, "rf_a_dbm": 0, "carrier": true }
                ],
                "mic": "DPA 4061",
                "method": "x",
                "chain": "x",
                "rate": 48000,
                "source": "bench",
                "license": "CC0"
            }"#,
        )
        .unwrap();

        let fixture = Fixture::load(tmp.path()).unwrap();

        assert_eq!(
            fixture.telemetry,
            vec![
                TelemetrySample {
                    t_s: 3.0,
                    rf_a_dbm: None,
                    rf_b_dbm: None,
                    quality: Some(0),
                    battery: None,
                    carrier: false,
                },
                TelemetrySample {
                    t_s: 4.0,
                    rf_a_dbm: Some(0.0),
                    rf_b_dbm: None,
                    quality: None,
                    battery: None,
                    carrier: true,
                },
            ]
        );
    }

    #[test]
    fn rejects_unsupported_schema_ver() {
        let tmp = TempPath::new("bad-schema-ver");
        fs::write(
            tmp.path(),
            r#"{
                "schema_ver": 99,
                "class": "solder-intermittent",
                "mic": "DPA 4061",
                "method": "x",
                "chain": "x",
                "rate": 48000,
                "source": "bench",
                "license": "CC0"
            }"#,
        )
        .unwrap();

        let err = Fixture::load(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            FixtureError::UnsupportedSchemaVer { found: 99, .. }
        ));
    }

    #[test]
    fn rejects_region_with_end_before_or_equal_start() {
        let tmp = TempPath::new("bad-region");
        fs::write(
            tmp.path(),
            r#"{
                "schema_ver": 2,
                "class": "solder-intermittent",
                "regions": [{ "start_s": 5.0, "end_s": 5.0 }],
                "mic": "DPA 4061",
                "method": "x",
                "chain": "x",
                "rate": 48000,
                "source": "bench",
                "license": "CC0"
            }"#,
        )
        .unwrap();

        let err = Fixture::load(tmp.path()).unwrap_err();
        assert!(matches!(err, FixtureError::InvalidRegion { index: 0, .. }));
    }

    #[test]
    fn rejects_malformed_json() {
        let tmp = TempPath::new("malformed");
        fs::write(tmp.path(), "{ not json").unwrap();

        let err = Fixture::load(tmp.path()).unwrap_err();
        assert!(matches!(err, FixtureError::Json { .. }));
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let path = std::env::temp_dir().join(format!(
            "mictrace-fixture-{}-does-not-exist.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);

        let err = Fixture::load(&path).unwrap_err();
        assert!(matches!(err, FixtureError::Io { .. }));
    }

    #[test]
    fn save_then_load_round_trips() {
        let tmp = TempPath::new("round-trip");
        let fixture = Fixture {
            schema_ver: SCHEMA_VER,
            class: "rattle".to_string(),
            regions: vec![Region {
                start_s: 1.0,
                end_s: 2.5,
            }],
            telemetry: vec![],
            mic: "Sennheiser MKE 2".to_string(),
            method: "loosened capsule housing, driven with loud program".to_string(),
            chain: "UMC404HD ch 1, no processing".to_string(),
            rate: 48_000,
            source: Source::Bench,
            license: "CC0".to_string(),
        };

        fixture.save(tmp.path()).unwrap();
        let loaded = Fixture::load(tmp.path()).unwrap();

        assert_eq!(loaded, fixture);
    }

    #[test]
    fn save_rejects_invalid_fixture_before_writing_anything() {
        let tmp = TempPath::new("save-invalid");
        let fixture = Fixture {
            schema_ver: SCHEMA_VER,
            class: "rattle".to_string(),
            regions: vec![Region {
                start_s: 3.0,
                end_s: 1.0,
            }],
            telemetry: vec![],
            mic: "x".to_string(),
            method: "x".to_string(),
            chain: "x".to_string(),
            rate: 48_000,
            source: Source::Bench,
            license: "CC0".to_string(),
        };

        let err = fixture.save(tmp.path()).unwrap_err();
        assert!(matches!(err, FixtureError::InvalidRegion { .. }));
        assert!(!tmp.path().exists());
    }

    #[test]
    fn audio_path_is_the_sibling_wav() {
        let json_path = Path::new("/corpus/faults/loose-housing/001-loose-housing/fixture.json");
        assert_eq!(
            Fixture::audio_path(json_path),
            Path::new("/corpus/faults/loose-housing/001-loose-housing/audio.wav")
        );
    }

    #[test]
    fn region_contains_is_half_open() {
        let region = Region {
            start_s: 4.2,
            end_s: 4.95,
        };
        assert!(!region.contains(4.1));
        assert!(region.contains(4.2));
        assert!(region.contains(4.9));
        assert!(!region.contains(4.95));
    }
}
