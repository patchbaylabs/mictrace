mod alerts_panel;
mod app;
mod cli;
mod connect_window;
mod deny_toast;
mod fd_capture_store;
mod keymap;
mod ltc_window;
#[cfg(target_os = "macos")]
mod native_menu;
mod network_settings;
mod patch_editor;
mod settings;
mod show_file;
mod timeline_window;
mod viewmodel;

use app::MictraceApp;

/// `debug_assertions` is on for `cargo run`/`make dev` (no optimizations —
/// among other things, this is why starting a large-channel-count session
/// takes visibly longer: `mictrace_engine::replay`'s per-channel ring
/// zero-init only collapses to a fast lazy-zeroed allocation when LLVM's
/// optimizer actually runs) and off for `cargo run --release`/`make prod`.
/// Surfaced in both the startup log and the window title so it's obvious
/// after launch which one is running, not just from the command used to
/// start it.
const BUILD_KIND: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};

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
    let cli_options = match cli::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let log_ring = mictrace_core::diagnostics::init_tracing();
    tracing::info!(
        replay_window_secs = cli_options.replay_window_secs,
        build = BUILD_KIND,
        "mictrace starting"
    );

    let devices = mictrace_server::device::enumerate_devices();
    tracing::info!("enumerated {} audio device(s)", devices.len());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(window_title())
            .with_inner_size([640.0, 480.0])
            .with_icon(load_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "mictrace",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(MictraceApp::new(devices, log_ring, cli_options)))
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
