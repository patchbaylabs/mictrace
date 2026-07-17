mod app;
mod cli;
mod keymap;
mod patch_editor;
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
            .with_inner_size([640.0, 480.0]),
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
