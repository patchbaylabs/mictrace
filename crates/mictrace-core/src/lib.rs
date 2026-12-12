//! Shared app logic: state model, alert engine, session, patch, groups,
//! snapshots, notebook (spec/04-data-model.md). No UI deps.

pub mod actor;
pub mod alerts;
pub mod diagnosis;
pub mod diagnostics;
pub mod groups;
pub mod machine_settings;
pub mod marked_events;
pub mod mic_check;
pub mod mic_inventory;
pub mod mtfixture;
pub mod notebook;
pub mod patch;
pub mod project;
pub mod telemetry_cfg;
pub mod wire;
mod zip_store;

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_its_own_name() {
        assert_eq!(crate_name(), "mictrace-core");
    }

    #[test]
    fn depends_on_engine_and_proto() {
        assert_eq!(mictrace_engine::crate_name(), "mictrace-engine");
        assert_eq!(mictrace_proto::crate_name(), "mictrace-proto");
    }
}
