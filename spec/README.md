# mictrace — Specification Index

**mictrace** is an open-source, multiplatform wireless-microphone monitoring tool for
live production. It lets an A2/RF tech monitor up to 128 channels of audio, catch
failing mics and cables before the audience hears them, and share that monitoring
across a server and up to four remote clients (desktop or iOS) over the local network.

This directory is the complete design specification. Read in order for a full picture,
or jump to the document you need:

| Doc                                              | Contents                                                                                                     |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------ |
| [00-overview.md](00-overview.md)                 | Vision, feature list, goals/non-goals, glossary                                                              |
| [01-architecture.md](01-architecture.md)         | Tech stack, workspace layout, threading model, latency budget                                                |
| [02-audio-engine.md](02-audio-engine.md)         | Capture, ring buffers, instant replay, meters, SCP detector, LTC decode                                      |
| [03-network-protocol.md](03-network-protocol.md) | Server/client model, discovery, control protocol, audio streaming                                            |
| [04-data-model.md](04-data-model.md)             | Channels, groups, snapshots, actor profiles, notebook, alerts, persistence                                   |
| [05-desktop-ui.md](05-desktop-ui.md)             | Windows and views: channel grid, timeline, LTC window, mic check, notebook                                   |
| [06-ios-remote.md](06-ios-remote.md)             | iOS remote app: SwiftUI shell, shared Rust core, audio playback                                              |
| [07-roadmap.md](07-roadmap.md)                   | Milestones M0–M6 with acceptance criteria                                                                    |
| [08-fault-detection.md](08-fault-detection.md)   | Failure taxonomy, RF fusion, mic health fingerprints, learned classifier plan, fixture contribution pipeline |

## Feature checklist

- [ ] Low software latency monitoring (input → local headphones < 10 ms added)
- [ ] 128 channels from any sound source (CoreAudio/WASAPI/ALSA device, incl. Dante VSC)
- [ ] Server + up to 4 clients, each listening independently
- [ ] Free macOS and iOS remote apps
- [ ] Audio streaming over WiFi to iOS
- [ ] Instant Replay: 5 minutes of audio per channel, always recording
- [ ] Mic Check mode (mark channels checked / unchecked)
- [ ] Notebook mode (notes per mic / actor / performer)
- [ ] LTC display on a channel + dedicated big LTC window
- [ ] SCP fault detector for broken mics and cables (clicks, dropouts, microphonics, moisture)
- [ ] RF-aware fault classification (RF-link vs. hardware cause on SCP alerts)
- [ ] Mic inventory with per-asset health trends (capsule aging, drift → maintenance advisories)
- [x] Freely configurable channel I/O and input patch
- [ ] Timeline window: 5-minute history of level, quality, both RF antennas; actor profile with photo and notes
- [ ] Alerts: peak, SCP, silence, receiver battery, low RF — adjustable thresholds
- [ ] Snapshots for channel-group members
- [ ] Channel groups with adjustable colors

## License

**GPL-3.0-or-later** for the applications (`mictrace-core`, `-server`, `-telemetry`,
`-desktop`, `-ffi`, `xtask`, and the iOS app once it lands). **MIT OR Apache-2.0** dual
license for the reusable core crates (`mictrace-engine`, `mictrace-proto`) so other
audio projects can adopt them with no copyleft strings attached. See `LICENSE`,
`LICENSE-APACHE`, and `LICENSE-MIT` at the repo root; each crate's `Cargo.toml`
`license` field states which applies.
