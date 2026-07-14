use mictrace_core::diagnostics::LogRing;
use mictrace_server::device::{DeviceInfo, DeviceKind};

pub struct MictraceApp {
    devices: Vec<DeviceInfo>,
    log_ring: LogRing,
    show_diagnostics: bool,
}

impl MictraceApp {
    pub fn new(devices: Vec<DeviceInfo>, log_ring: LogRing) -> Self {
        Self {
            devices,
            log_ring,
            show_diagnostics: false,
        }
    }
}

impl eframe::App for MictraceApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("mictrace");
            ui.separator();
            ui.label("Audio devices");
            egui::ScrollArea::vertical().show(ui, |ui| {
                if self.devices.is_empty() {
                    ui.label("No audio devices found.");
                }
                for device in &self.devices {
                    let kind = match device.kind {
                        DeviceKind::Input => "in",
                        DeviceKind::Output => "out",
                    };
                    let default_marker = if device.is_default { " (default)" } else { "" };
                    ui.label(format!(
                        "[{kind}] {}{default_marker} — {} ch @ {} Hz",
                        device.name, device.channels, device.sample_rate
                    ));
                }
            });
            ui.separator();
            ui.checkbox(&mut self.show_diagnostics, "Diagnostics window");
        });

        // Second deferred viewport with animated content: the multi-window bet
        // validation (05 §5.10, 07 §M0). Always shown so it's exercised on every
        // launch, on all three desktop OSes.
        ctx.show_viewport_deferred(
            egui::ViewportId::from_hash_of("second-viewport"),
            egui::ViewportBuilder::default()
                .with_title("mictrace — second viewport")
                .with_inner_size([320.0, 220.0]),
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.label("Multi-window bet validation (07 §M0): this viewport animates independently of the main window.");
                    let time = ui.input(|i| i.time);
                    let (rect, _response) =
                        ui.allocate_exact_size(egui::vec2(200.0, 100.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    let radius = 30.0 + 15.0 * (time as f32).sin();
                    painter.circle_filled(rect.center(), radius, egui::Color32::from_rgb(80, 160, 255));
                });
                ctx.request_repaint();
            },
        );

        if self.show_diagnostics {
            let log_ring = self.log_ring.clone();
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("diagnostics"),
                egui::ViewportBuilder::default()
                    .with_title("Diagnostics")
                    .with_inner_size([520.0, 360.0]),
                move |ctx, _class| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.heading("Diagnostics");
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in log_ring.recent() {
                                    ui.monospace(line);
                                }
                            });
                    });
                },
            );
        }
    }
}
