// Release builds run as a normal windowed app on Windows, no console
// popping up behind it; debug builds keep the console subsystem so
// `tracing` output and panics are still visible when running from a
// terminal (`make dev`). No-op on non-Windows targets.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about_window;
mod actor_library_view;
mod actor_photo;
mod alert_host;
mod alerts_panel;
mod app;
mod app_menu;
mod card_photo;
mod channel_card;
mod cli;
mod connect_window;
mod contribute_dialog;
mod cue_readout;
mod deny_toast;
mod fd_capture_store;
mod groups_panel;
mod keymap;
mod ltc_window;
mod machine_store;
mod machine_tables;
mod mic_asset_view;
mod mic_check_view;
mod network_settings;
mod notebook_panel;
mod patch_editor;
mod settings;
mod setup_wizard;
mod show_file;
mod starting_point;
mod telemetry_history;
mod telemetry_scan;
mod telemetry_settings;
mod theme;
mod timeline_window;
mod version;
mod viewmodel;
mod wire_photos;

use app::MictraceApp;

/// Only the debug build's title gets the suffix — release stays the plain
/// "mictrace" a show-facing window should have.
fn window_title() -> String {
    if cfg!(debug_assertions) {
        "mictrace (debug build)".to_string()
    } else {
        "mictrace".to_string()
    }
}

fn main() -> eframe::Result<()> {
    let cli_action = match cli::parse(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let cli_options = match cli_action {
        cli::Action::PrintVersion => {
            println!(
                "mictrace {} ({} build)",
                version::VERSION,
                version::BUILD_KIND
            );
            return Ok(());
        }
        cli::Action::Run(options) => options,
    };

    let log_ring = mictrace_core::diagnostics::init_tracing();
    tracing::info!(
        replay_window_secs = cli_options.replay_window_secs,
        version = version::VERSION,
        build = version::BUILD_KIND,
        "mictrace starting"
    );

    let devices = mictrace_server::device::enumerate_devices();
    tracing::info!("enumerated {} audio device(s)", devices.len());

    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(window_title())
            // Sized so both launch views open usable without a manual
            // resize: the first-run setup wizard (spec/05 §5.13) needs
            // `setup_wizard::MIN_INNER_SIZE` to show its embedded Settings
            // panels un-clipped, and the channel grid fits a realistic
            // first row count at this size too. The wizard also *enforces*
            // its minimum while it's open (`render_setup_wizard`), but the
            // enforced floor is released when it closes — this is just the
            // starting size.
            .with_inner_size([1100.0, 760.0])
            .with_icon(load_app_icon()),
        ..Default::default()
    };
    // Wires `TranslateAcceleratorW` into the Win32 message loop so the app
    // menu's `muda` accelerators fire on Windows — a no-op on every other
    // platform, so this needs no `cfg`. See `egui_appmenu`'s crate docs.
    egui_appmenu::install_event_loop_hook(&mut options);

    eframe::run_native(
        "mictrace",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx, theme::Options::default());
            let mut app = MictraceApp::new(cc, devices, log_ring, cli_options);
            // First-run setup wizard (spec/05 §5.13, TODO X.48): deliberately
            // NOT part of `MictraceApp::new` itself — every existing unit
            // test constructs an app via `MictraceApp::new` directly and
            // must keep rendering with the wizard inactive regardless of
            // what `show_file::last_show_path()` returns on the machine
            // running the test (see that method's own doc comment on why a
            // naive check inside `new()` would have put every `render_root`
            // test into the wizard). Calling this only from `main.rs` keeps
            // that guarantee without the test suite having to know the
            // wizard exists.
            app.activate_first_run_wizard_if_needed();
            // The QUIC server runs from launch, not from Start audio
            // (spec/03 §3.1 "Server lifetime"). Deliberately NOT part of
            // `MictraceApp::new` for the same reason as the wizard above:
            // every unit test builds an app through `new()` and must not
            // bind a real port. Deferred while the first-run wizard is up.
            app.start_at_launch();
            app.start_audio_if_configured_on_launch();
            Ok(Box::new(app))
        }),
    )
}

/// Decodes the repo-root `app-icon.png`, embedded at compile time, into the
/// raw RGBA `egui`/`eframe` wants for a window/taskbar icon.
fn load_app_icon() -> egui::IconData {
    let bytes = include_bytes!("../../../app-icon.png");
    let image = image::load_from_memory(bytes)
        .expect("bundled app-icon.png must decode")
        .into_rgba8();
    let (width, height) = image.dimensions();
    egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    }
}
