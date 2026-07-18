# 06 — iOS Remote (`apps/ios` + `mictrace-ffi`)

A free SwiftUI app for iPhone/iPad: discover a server, pair, watch meters and alerts,
listen to any channel over WiFi, run mic check, and take notes. It is a _remote_: no
capture, no engine, no project editing beyond `mark` permissions.

## 06.1 Architecture

```
SwiftUI views
   │  (ObservableObject view models, @MainActor)
   ▼
mictrace-ffi (UniFFI-generated Swift bindings, XCFramework)
   │  RemoteSession: connect/pair/commands/state-callbacks
   │  Reuses mictrace-core (state model) + mictrace-proto + quinn client
   ▼
Rust: QUIC client, state replica, jitter buffer, Opus decode → PCM callback
   ▼
Swift: AVAudioEngine sourceNode pulls PCM  →  AVAudioSession (playback)
```

- **Rust owns**: networking, protocol, state replication, jitter buffer, Opus
  decoding, reconnect logic — identical code to the desktop client.
- **Swift owns**: UI, AVAudioSession lifecycle (interruptions, route changes,
  background audio entitlement so listening survives screen lock), local
  notifications for alerts, photo display.
- FFI surface (UniFFI):

```
interface RemoteSession {
  discover() -> [ServerInfo]                     // mDNS via NWBrowser on Swift side is
  connect(host, port, pairing_code?)             // also acceptable; pick one, not both
  set_listen(selection: ListenSelection)
  mic_check(channel: u32, state: CheckState)
  add_note(target: NoteTarget, text: string)
  ack_alert(id: u64)
  request_replay(channel: u32, seconds_back: u32)
  callback interface SessionDelegate {
    on_state(delta)      on_meters(batch)
    on_alert(event)      on_ltc(frame)
    on_audio_pcm(...)    on_connection(state)
  }
}
```

## 06.2 Screens

1. **Connect** — discovered servers list, pairing-code entry, connection status.
2. **Channels** (home) — scrollable grid of compact strips: name, RMS/peak bar, RF/
   battery badges, alert tint. Tap = toggle solo, drawn with the same accent
   **highlight ring** as desktop cards (05 §5.2) so the listen set reads
   identically on both platforms; long-press = channel sheet (the touch analog of
   desktop's double-click-for-Timeline). There is deliberately no armed/disarmed
   solo mode on iOS — long-press already covers "inspect", so tap can always mean
   "listen".
3. **Channel sheet** — big meter, actor photo/notes, SCP sparkline, RF history
   (compact 5-min timeline), mic-check buttons, [Replay last 30 s].
4. **Mic Check** — full-screen tap-to-check list with progress; optimized for walking
   the stage one-handed.
5. **Alerts** — synced alert list, ack, jump-to-channel; local notifications when the
   app is backgrounded (`listen` continues via background audio).
6. **Notebook** — read + compose (voice dictation friendly).
7. **LTC** — full-screen timecode display (a cheap iPad becomes a booth clock).

## 06.3 Audio path

- `AVAudioSession` category `.playback`, mode `.default`; background-audio
  entitlement; handle interruption + route-change notifications (server keeps the
  stream alive; Rust jitter buffer absorbs the gap).
- `AVAudioSourceNode` pulls from the Rust ring (48 kHz float); sample-rate conversion
  left to AVAudioEngine's output node.
- Target end-to-end (stage → iPhone headphones): **< 150 ms** on decent WiFi; show
  measured latency (from Ping/Pong clock) in the connection status view.
- Bandwidth budget ≤ 128 kbps audio + ~30 kbps datagrams — fine on 5 GHz show WiFi.

## 06.4 Build & distribution

- `mictrace-ffi` builds `aarch64-apple-ios` + `aarch64-apple-ios-sim` static libs →
  assembled into an **XCFramework** by `apps/ios/build-rust.sh`; Xcode run-script phase
  invokes it so `⌘R` just works.
- CI: GitHub Actions macOS runner builds the XCFramework and the app (no signing) per
  PR; TestFlight lane via fastlane once the project stabilizes.
- App Store: free, no accounts, no tracking — should sail through review; the
  background-audio entitlement is justified by the listening feature.

## 06.5 iPad specifics

- Channels grid goes multi-column; Timeline gets a real side-by-side layout
  (list + lanes) — same SwiftUI code, size-class driven.
- Keyboard shortcuts (⌘K mic check, space solo) for magic-keyboard users.
