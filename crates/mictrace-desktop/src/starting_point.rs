//! This machine's new-show starting point (spec/01 §Configuration &
//! persistence, spec/05 §5.1): a template of the parts of a show that are a
//! property of the *rig* rather than of one production -- card count, input
//! and output patch, LTC designation, telemetry sources and receiver
//! bindings. File→"Save as starting point" captures it from the live show;
//! every brand-new show (File→New, a launch with nothing to reopen) then
//! starts from a **copy**. Copy, never link: the template is plain data,
//! each show owns its own copy, so editing one never changes another or the
//! template.
//!
//! Stored in `settings.db` under the `"desktop"` owner (migration v2) as a
//! single `id = 0` row holding a versioned JSON blob. A template is read and
//! written whole and never queried by column, and its nested types
//! (`Patch`, `TelemetrySourceKind`, ...) already derive serde, so a blob
//! avoids mirroring them as tables that would each need their own
//! migrations. "No row" means no starting point (the stock default); an
//! unreadable or newer-than-known row is logged and treated the same way.

use mictrace_core::machine_settings::MachineSettings;
use mictrace_core::patch::{OutputPatch, Patch};
use mictrace_core::project::LtcConfig;
use mictrace_core::telemetry_cfg::{BindingTable, TelemetrySourceConfig};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::app::MAX_CHANNEL_COUNT;

/// Version of the JSON blob's shape (not the table schema). Bump only for a
/// change an older reader can't tolerate; additive fields use
/// `#[serde(default)]`.
const BLOB_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartingPoint {
    /// Number of channel cards, always within `1..=MAX_CHANNEL_COUNT`.
    pub card_count: u16,
    pub patch: Patch,
    pub output_patch: OutputPatch,
    #[serde(default)]
    pub ltc: LtcConfig,
    #[serde(default)]
    pub telemetry_sources: Vec<TelemetrySourceConfig>,
    #[serde(default)]
    pub bindings: BindingTable,
}

impl StartingPoint {
    /// Captures the rig-level parts of a live show. Nothing else is taken:
    /// no names, actors, groups, thresholds, notebook or device names.
    pub fn capture(
        card_count: usize,
        patch: &Patch,
        output_patch: &OutputPatch,
        ltc: LtcConfig,
        telemetry_sources: &[TelemetrySourceConfig],
        bindings: &BindingTable,
    ) -> Self {
        Self {
            card_count: card_count.clamp(1, usize::from(MAX_CHANNEL_COUNT)) as u16,
            patch: patch.clone(),
            output_patch: output_patch.clone(),
            ltc,
            telemetry_sources: telemetry_sources.to_vec(),
            bindings: bindings.clone(),
        }
    }

    /// Clamps a count read from storage into the legal range.
    fn normalized(mut self) -> Self {
        self.card_count = self.card_count.clamp(1, MAX_CHANNEL_COUNT);
        self
    }
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u32,
    starting_point: StartingPoint,
}

/// Appended to `machine_tables::MIGRATIONS` as v2.
pub const MIGRATION: &str = "CREATE TABLE new_show_template (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         body TEXT NOT NULL
     );";

/// This machine's starting point, if it has a usable one. Any failure
/// (missing table, corrupt JSON, a blob from a newer build) is a warning
/// and `None`, never an error: the app falls back to the stock default.
pub fn load(store: &MachineSettings) -> Option<StartingPoint> {
    let body = match store.with_conn(|conn| {
        conn.query_row("SELECT body FROM new_show_template WHERE id = 0", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()
    }) {
        Ok(body) => body?,
        Err(err) => {
            tracing::warn!(error = %err, "could not read the new-show starting point; ignoring it");
            return None;
        }
    };
    match serde_json::from_str::<Envelope>(&body) {
        Ok(env) if env.version <= BLOB_VERSION => Some(env.starting_point.normalized()),
        Ok(env) => {
            tracing::warn!(
                version = env.version,
                "new-show starting point was saved by a newer mictrace; ignoring it"
            );
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, "new-show starting point is unreadable; ignoring it");
            None
        }
    }
}

/// Replaces any previous starting point. Returns whether it was saved.
pub fn save(store: &MachineSettings, sp: &StartingPoint) -> bool {
    let body = match serde_json::to_string(&Envelope {
        version: BLOB_VERSION,
        starting_point: sp.clone(),
    }) {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(error = %err, "could not encode the new-show starting point");
            return false;
        }
    };
    let result = store.with_conn(|conn| {
        conn.execute(
            "INSERT INTO new_show_template (id, body) VALUES (0, ?1)
             ON CONFLICT(id) DO UPDATE SET body = excluded.body",
            [&body],
        )
    });
    match result {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(error = %err, "could not save the new-show starting point");
            false
        }
    }
}

/// Removes the starting point. Returns whether the store accepted it.
pub fn clear(store: &MachineSettings) -> bool {
    match store.with_conn(|conn| conn.execute("DELETE FROM new_show_template", [])) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(error = %err, "could not clear the new-show starting point");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_tables;
    use mictrace_core::telemetry_cfg::TelemetrySourceKind;

    fn store() -> MachineSettings {
        let store = MachineSettings::in_memory();
        machine_tables::ensure_schema(&store);
        store
    }

    pub(crate) fn rig() -> StartingPoint {
        let mut patch = Patch::new();
        for i in 0..20u16 {
            patch.set(80 + i, i);
        }
        let mut bindings = BindingTable::new();
        bindings.set(0, "shure:rack", 0);
        bindings.set(1, "shure:rack", 1);
        StartingPoint::capture(
            20,
            &patch,
            &OutputPatch::stereo_front(),
            LtcConfig {
                source_input: Some(127),
                fps_override: None,
            },
            &[TelemetrySourceConfig {
                source_id: "shure:rack".into(),
                label: "Rack".into(),
                kind: TelemetrySourceKind::MockDemo { channels: 20 },
            }],
            &bindings,
        )
    }

    #[test]
    fn nothing_saved_loads_as_none() {
        assert_eq!(load(&store()), None);
    }

    #[test]
    fn round_trips_and_overwrites() {
        let store = store();
        let sp = rig();
        assert!(save(&store, &sp));
        assert_eq!(load(&store), Some(sp.clone()));

        let mut second = sp;
        second.card_count = 8;
        assert!(save(&store, &second));
        assert_eq!(load(&store), Some(second));
    }

    #[test]
    fn clear_removes_it() {
        let store = store();
        assert!(save(&store, &rig()));
        assert!(clear(&store));
        assert_eq!(load(&store), None);
    }

    #[test]
    fn corrupt_row_loads_as_none() {
        let store = store();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO new_show_template (id, body) VALUES (0, 'not json {')",
                    [],
                )
            })
            .unwrap();
        assert_eq!(load(&store), None);
    }

    #[test]
    fn newer_blob_version_loads_as_none() {
        let store = store();
        let body = serde_json::json!({
            "version": BLOB_VERSION + 1,
            "starting_point": rig(),
        })
        .to_string();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO new_show_template (id, body) VALUES (0, ?1)",
                    [&body],
                )
            })
            .unwrap();
        assert_eq!(load(&store), None);
    }

    #[test]
    fn stored_card_count_is_clamped() {
        let store = store();
        let mut sp = rig();
        sp.card_count = 4000;
        assert!(save(&store, &sp));
        assert_eq!(load(&store).unwrap().card_count, MAX_CHANNEL_COUNT);
    }
}
