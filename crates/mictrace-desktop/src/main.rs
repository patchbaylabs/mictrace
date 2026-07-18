mod app;
mod cli;
mod keymap;
mod patch_editor;
mod settings;
mod viewmodel;

use app::MictraceApp;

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
        "mictrace starting"
    );

    let devices = mictrace_server::device::enumerate_devices();
    tracing::info!("enumerated {} audio device(s)", devices.len());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mictrace")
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
