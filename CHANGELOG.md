# Changelog

## 0.1.1

- **AppImage:** opening the app now sets up and starts the background services by itself, so
  `--install` is optional (it only adds a launcher entry). This works when the AppImage is
  launched from Gear Lever, a file manager or the terminal, and again after an update.
- **AppImage:** the services run a copy of the daemon in `~/.local/lib/anybridge` instead of
  running through the AppImage's FUSE mount. Before, stopping them (logout, update) crashed the
  daemon and left stale mounts, and they had to run without their usual security hardening.
- The **Start** button in the desktop app now works for AppImages and shows an error if it can't
  start the daemon, instead of silently doing nothing.

## 0.1.0 — first public release

Linux (daemon, CLI, GTK desktop app) and Android.

- **Secure pairing and sessions.** Each device is identified by its own X25519 key. Pairing is by QR code
  (Noise IKpsk2 with a one-time token) or nearby code comparison (Noise XX with commit/reveal). Sessions use
  Noise IK, and unknown devices get no reply at all.
- **Connections over LAN, Tailscale and Bluetooth LE.** The best path is chosen automatically, and a session
  moves between paths without disconnecting.
- **File transfer** between any paired devices: flow-controlled, resumable after disconnects or a
  receiver restart, and SHA-256 verified end to end. Each device has a configurable folder for received files.
  Sending works from the desktop app (including drag and drop), the CLI, the phone app and Android's share sheet.
- **Audio:** the phone as a low-latency PipeWire speaker for a computer (Opus, adaptive jitter buffer, never
  takes audio focus), with a mute button that keeps the stream connected.
- **Ping** with an optional message, shown as a notification on the other device.
- **Wi-Fi and Bluetooth indicators** in both apps. When a radio is off, its indicator switches it on; the
  apps never switch radios off.
- Per-device feature switches, desktop notifications and shell completions.
- **Downloads:** a signed Android APK (Obtainium-compatible), and for Linux `.deb`, `.rpm` and Arch
  packages, self-updating AppImages (bundled and lite) and a tarball with a per-user installer.
