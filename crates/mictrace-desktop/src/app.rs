use std::sync::{Arc, Mutex};
use std::time::Duration;

use mictrace_core::diagnostics::LogRing;
use mictrace_core::patch::Patch;
use mictrace_core::project::ChannelEntry;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_server::capture::{self, CaptureHost};
use mictrace_server::device::{self, DeviceInfo, DeviceKind};
use mictrace_server::engine_thread::{self, EngineThreadHandle, LatestMeters, SharedSelection};
use mictrace_server::latency::{self, LatencyResult};

use crate::keymap::{command_for_key, UiCommand};
use crate::patch_editor;
use crate::viewmodel::{apply_card_click, build_channel_cards, ChannelCardVm, ListenState};

/// M1 has no persisted project yet (M2+ wires load/save into the UI), so the
/// grid starts with a fixed default channel count and a 1:1 patch.
const DEFAULT_CHANNEL_COUNT: u16 = 16;
const TICK_BLOCK_MS: usize = 5;
const CARD_COLUMNS: usize = 4;

struct AudioSession {
    capture: CaptureHost,
    engine: EngineThreadHandle,
    meters: LatestMeters,
}

pub struct MictraceApp {
    devices: Vec<DeviceInfo>,
    log_ring: LogRing,
    show_diagnostics: bool,
    show_patch_editor: bool,

    channels: Vec<ChannelEntry>,
    patch: Arc<Mutex<Patch>>,
    selection: ListenSelection,
    shared_selection: SharedSelection,
    focused_index: usize,

    audio: Option<AudioSession>,
    audio_error: Option<String>,
    last_latency: Option<LatencyResult>,
    pending_command: Option<UiCommand>,
}

impl MictraceApp {
    pub fn new(devices: Vec<DeviceInfo>, log_ring: LogRing) -> Self {
        let channels: Vec<ChannelEntry> = (1..=DEFAULT_CHANNEL_COUNT)
            .map(|i| ChannelEntry {
                id: i,
                name: format!("Ch {i}"),
            })
            .collect();
        let mut patch = Patch::new();
        patch.map_one_to_one(DEFAULT_CHANNEL_COUNT);

        Self {
            devices,
            log_ring,
            show_diagnostics: false,
            show_patch_editor: false,
            channels,
            patch: Arc::new(Mutex::new(patch)),
            selection: ListenSelection::None,
            shared_selection: SharedSelection::default(),
            focused_index: 0,
            audio: None,
            audio_error: None,
            last_latency: None,
            pending_command: None,
        }
    }

    fn start_audio(&mut self) {
        self.audio_error = None;
        let Some(input) = device::default_input_device() else {
            self.audio_error = Some("No default input device".into());
            return;
        };
        let Some(output) = device::default_output_device() else {
            self.audio_error = Some("No default output device".into());
            return;
        };
        match capture::start(&input, &output) {
            Ok(host) => {
                let sample_rate = host.sample_rate();
                let block_len = (sample_rate as usize * TICK_BLOCK_MS / 1000).max(1);
                let (engine, meters) = engine_thread::spawn(
                    host.input_rings().to_vec(),
                    self.patch.clone(),
                    self.channels.len(),
                    host.output().clone(),
                    sample_rate,
                    block_len,
                    self.shared_selection.clone(),
                );
                self.audio = Some(AudioSession {
                    capture: host,
                    engine,
                    meters,
                });
            }
            Err(err) => self.audio_error = Some(err.to_string()),
        }
    }

    fn stop_audio(&mut self) {
        if let Some(session) = self.audio.take() {
            session.engine.stop();
            drop(session.capture);
            capture::stop_all_on_this_thread();
        }
        self.last_latency = None;
    }

    fn run_latency_test(&mut self) {
        if let Some(session) = &self.audio {
            self.last_latency = latency::run_loopback_test(&session.capture, 0);
            if self.last_latency.is_none() {
                self.audio_error = Some("Latency test: no loopback signal detected".to_string());
            }
        }
    }

    fn set_selection(&mut self, selection: ListenSelection) {
        self.selection = selection;
        self.shared_selection.set(self.selection.clone());
    }

    fn handle_command(&mut self, cmd: UiCommand) {
        if self.channels.is_empty() {
            return;
        }
        let count = self.channels.len();
        match cmd {
            UiCommand::FocusNext => self.focused_index = (self.focused_index + 1) % count,
            UiCommand::FocusPrev => self.focused_index = (self.focused_index + count - 1) % count,
            UiCommand::ToggleSoloFocused => {
                let channel = u32::from(self.channels[self.focused_index].id);
                let next = apply_card_click(&self.selection, channel, false);
                self.set_selection(next);
            }
            UiCommand::ToggleMultiFocused => {
                let channel = u32::from(self.channels[self.focused_index].id);
                let next = apply_card_click(&self.selection, channel, true);
                self.set_selection(next);
            }
            UiCommand::ClearSelection => self.set_selection(ListenSelection::None),
        }
    }

    fn show_card(&mut self, ui: &mut egui::Ui, card: &ChannelCardVm, index: usize) {
        let focused = index == self.focused_index;
        egui::Frame::group(ui.style())
            .stroke(if focused {
                egui::Stroke::new(2.0_f32, egui::Color32::YELLOW)
            } else {
                ui.style().visuals.window_stroke
            })
            .show(ui, |ui| {
                ui.set_min_width(150.0);
                ui.label(format!("{} — {}", card.channel, card.name));

                let level = ((card.rms_db + 60.0) / 60.0).clamp(0.0, 1.0);
                let (rect, _resp) =
                    ui.allocate_exact_size(egui::vec2(130.0, 12.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 2.0, egui::Color32::DARK_GRAY);
                let mut filled = rect;
                filled.set_width(rect.width() * level);
                ui.painter().rect_filled(filled, 2.0, egui::Color32::GREEN);

                ui.label(format!("{:.1} dB  ▲ {:.1}", card.rms_db, card.peak_db));
                if card.clip {
                    ui.colored_label(egui::Color32::RED, "CLIP");
                }

                let listening = card.listen != ListenState::None;
                let label = if listening { "🎧●" } else { "🎧" };
                if ui.button(label).clicked() {
                    let multi = ui.input(|i| i.modifiers.command);
                    let next = apply_card_click(&self.selection, card.channel, multi);
                    self.set_selection(next);
                }
            });
    }
}

impl eframe::App for MictraceApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.input(|i| {
            for event in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                {
                    if let Some(cmd) = command_for_key(*key, *modifiers) {
                        // Deferred: mutating self inside `ctx.input` would double-borrow.
                        self.pending_command = Some(cmd);
                    }
                }
            }
        });
        if let Some(cmd) = self.pending_command.take() {
            self.handle_command(cmd);
        }

        let meters = self
            .audio
            .as_ref()
            .map(|a| a.meters.snapshot())
            .unwrap_or_default();
        let cards = build_channel_cards(&self.channels, &meters, &self.selection);

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("mictrace");
            ui.horizontal(|ui| {
                if self.audio.is_some() {
                    if ui.button("Stop audio").clicked() {
                        self.stop_audio();
                    }
                    if ui.button("Latency test").clicked() {
                        self.run_latency_test();
                    }
                } else if ui.button("Start audio").clicked() {
                    self.start_audio();
                }
                if ui.button("Patch editor").clicked() {
                    self.show_patch_editor = !self.show_patch_editor;
                }
                ui.checkbox(&mut self.show_diagnostics, "Diagnostics");
            });
            if let Some(result) = &self.last_latency {
                ui.label(format!(
                    "Measured added latency: {:.1} ms ({} samples)",
                    result.ms, result.samples
                ));
            }
            if let Some(err) = &self.audio_error {
                ui.colored_label(egui::Color32::RED, err);
            }
            ui.separator();

            ui.label("Audio devices");
            egui::ScrollArea::vertical()
                .id_salt("device-list")
                .max_height(80.0)
                .show(ui, |ui| {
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

            ui.label("Channel grid");
            egui::ScrollArea::vertical()
                .id_salt("channel-grid")
                .show(ui, |ui| {
                    egui::Grid::new("channel-grid-cells")
                        .num_columns(CARD_COLUMNS)
                        .show(ui, |ui| {
                            for (i, card) in cards.iter().enumerate() {
                                self.show_card(ui, card, i);
                                if (i + 1) % CARD_COLUMNS == 0 {
                                    ui.end_row();
                                }
                            }
                        });
                });
        });

        if self.show_patch_editor {
            let patch = self.patch.clone();
            let channels = self.channels.clone();
            let device_input_count = self
                .audio
                .as_ref()
                .map(|a| a.capture.input_rings().len() as u16)
                .unwrap_or(DEFAULT_CHANNEL_COUNT);
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("patch-editor"),
                egui::ViewportBuilder::default()
                    .with_title("Patch Editor")
                    .with_inner_size([420.0, 480.0]),
                move |ctx, _class| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut guard = patch.lock().unwrap_or_else(|p| p.into_inner());
                        patch_editor::show(ui, &mut guard, &channels, device_input_count);
                    });
                },
            );
        }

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

        // 30 Hz repaint while audio is running (05 §5.10); fully event-driven
        // (no repaint request) once stopped.
        if self.audio.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}
