# anybridge

An encrypted, transport-agnostic bridge between your own devices: an alternative to KDE Connect.
Linux (daemon, desktop app, CLI) and Android are supported today. Features: **file transfer**
(fast, resumable, verified), **audio** (the phone as a low-latency speaker for the desktop) and **ping**.
Devices connect over the local network, Tailscale or Bluetooth, and switch between them without dropping
the session.

> **Status: 0.1.0, first public release.** It works well day to day, but the protocol may still change
> in incompatible ways before 1.0. Keep all your devices on the same release.

```
crates/anybridge-core    identity, Noise handshakes, framing, sessions, discovery, plugin bus
crates/anybridge-files   core.files: resumable, verified file transfer (shared by Linux and Android)
crates/anybridge-linux   anybridged (systemd --user daemon), anybridge (CLI), anybridge-audio (PipeWire helper)
crates/anybridge-gui     anybridge-gui: GTK 4 / libadwaita desktop app (an IPC client of the daemon)
crates/anybridge-ffi     UniFFI bindings used by the Android app
android/                 Kotlin/Compose app: foreground service + UI
packaging/               systemd units, desktop entry, icon, AppStream metadata, nfpm/AppImage/Docker build files
scripts/                 build, release and install scripts
```

## Install

Everything is on the [Releases page](https://github.com/AragornDude/anybridge/releases). `SHA256SUMS` lists
the checksum of every file (`sha256sum -c SHA256SUMS --ignore-missing`). Install anybridge on each device
you want to connect, and keep them on the same release.

### Android (Android 10+ on arm64; Bluetooth needs Android 12+)

- **With automatic updates (recommended):** in [Obtainium](https://github.com/ImranR98/Obtainium), tap
  **Add app** and enter `https://github.com/AragornDude/anybridge`. Obtainium installs the APK from each new
  release and keeps it up to date.
- **Manually:** download `anybridge-<version>-android-arm64.apk` from the release and open it (allow
  installing from your browser or file manager when asked).

Releases are signed with the anybridge release key. Its SHA-256 certificate fingerprint is
`01:CE:CA:2B:E9:8F:3D:CB:A7:6A:4D:46:C7:5A:9F:9C:79:58:47:2C:02:E8:95:CA:DB:09:69:8D:AB:8C:7C:E6`
(Obtainium and AppVerifier can check it).

Open the app and allow notifications, **local network access** and **Nearby devices** (Bluetooth). Android 17
silently blocks LAN traffic without the local network permission.

### Linux (x86_64)

All Linux downloads contain the same four programs: the background daemon `anybridged`, the audio helper
`anybridge-audio`, the `anybridge` command and the desktop app. They need glibc 2.39+, systemd, D-Bus and
PipeWire, which covers Ubuntu 24.04+, Debian 13+, Fedora 40+, openSUSE Tumbleweed, Arch and their
derivatives. Bluetooth is optional and needs BlueZ. Pick one format:

| Format | Best for | Updates |
|---|---|---|
| `.deb` / `.rpm` / `.pkg.tar.zst` | Installing with your distribution's package manager | Download the new package |
| AppImage, `bundled` | Any distribution, one file, nothing else to install | Automatic with [Gear Lever](https://flathub.org/apps/it.mijorus.gearlever) or AppImageUpdate |
| AppImage, `lite` | The same, but smaller, when GTK 4 and libadwaita are already installed | Same as above |
| `.tar.gz` + `install.sh` | A per-user install in `~/.local`, no root needed | Run the new `install.sh` |

**Packages.** For example `sudo apt install ./anybridge_<version>-1_amd64.deb`,
`sudo dnf install ./anybridge-<version>-1.x86_64.rpm` or `sudo pacman -U anybridge-<version>-1-x86_64.pkg.tar.zst`.
The package pulls in its libraries and enables the background services for every user. Start them right away
with `systemctl --user restart anybridged anybridge-audio` (or log out and back in), then open **anybridge**
from your app launcher.

**AppImages.** Make the file executable and open it (or let Gear Lever manage it). The first time it
opens, it sets up the background services and the `anybridge` command; it keeps them up to date after
updates. To also add an app-launcher entry without Gear Lever:

```sh
chmod +x anybridge-<version>-bundled-x86_64.AppImage
./anybridge-<version>-bundled-x86_64.AppImage --install     # --uninstall removes it all again
```

The background programs are copied to `~/.local/lib/anybridge`, so moving or renaming the AppImage
doesn't affect them. Both AppImages include their FUSE runtime, so `libfuse2` isn't needed.

*Bundled or lite?* The desktop app is built with GTK 4 and libadwaita. The **bundled** AppImage (about
40 MB) carries its own copies, so it runs even where they aren't installed (e.g. a KDE-only system). The
**lite** AppImage (about 7 MB) uses the system's copies, so it needs GTK 4.14+ and libadwaita 1.5+
installed (`gtk4` and `libadwaita` on Arch and Fedora, `libgtk-4-1` and `libadwaita-1-0` on Debian and
Ubuntu). It then follows your system's theme and gets their security updates. The background daemon,
the audio helper and the `anybridge` command are identical in both.

**Tarball.**

```sh
tar xf anybridge-<version>-linux-x86_64.tar.gz
cd anybridge-<version>-linux-x86_64
./install.sh       # ./uninstall.sh removes it (add --purge to also delete keys and pairings)
```

The installer puts the programs in `~/.local/bin`, plus shell completions, two systemd user services and an
app-launcher entry. The desktop app needs GTK 4.14+ and libadwaita 1.5+ installed (see above). Without
them, the daemon and the command still work.

## Using it

Pair a phone and a computer: open **Pair new device** in the desktop app (or run `anybridge pair`) to show a
QR code, and scan it with **Pair new device → Scan QR code** in the phone app. Other options:

- **Show QR code** on the phone: another phone scans it, or copy the link for `anybridge join '<link>'`.
- **Nearby device**: both devices open their pairing menu (`anybridge pair --nearby` on a computer), pick
  the other device, and confirm that both screens show the same 6-digit code.

Both apps show whether **Wi-Fi and Bluetooth** are on. If a device won't connect because one of them is off,
tap/click its indicator to switch it on. (The apps can switch radios on, never off, so you can't cut a
connection by accident. On Android, Wi-Fi opens the system Wi-Fi panel, because apps aren't allowed to
switch it directly.)

### Command line

```sh
anybridge pair            # shows a QR code for 120 s (recommended)
anybridge pair --nearby   # or: find devices on this network and compare a 6-digit code
anybridge status          # this device, Wi-Fi/Bluetooth state, paired devices
anybridge enable bluetooth            # switch Wi-Fi or Bluetooth on
anybridge ping phone "hello"          # name, unique name prefix, or id prefix
anybridge watch           # live event stream (JSON)
anybridge feature phone             # list per-device features
anybridge feature phone audio off   # switch one off for that device
anybridge send phone photo.jpg notes.pdf   # send files (shows progress; Ctrl-C leaves them running)
anybridge transfers       # active and recent transfers;  anybridge cancel <id>
anybridge config download-dir ~/Phone      # where received files go (default: your Downloads folder)
```

**Desktop app.** `anybridge-gui` (in the app launcher as *anybridge*) shows the same things as the phone app:
this device and its Wi-Fi/Bluetooth state, pairing (QR code, nearby with code comparison, or pasting a code), paired devices with Ping, **Send
files** (or drop files onto a device) and Settings (feature switches, Unpair), plus live transfers and a
Preferences dialog for the download folder. It needs `gtk4` and `libadwaita`; it only talks to the daemon, so
closing it changes nothing.

Optional `~/.config/anybridge/config.toml`:

```toml
device_name = "Workstation"
listen_port = 41717      # TCP, sessions and pairing
beacon_port = 41716      # UDP, LAN presence beacons
lan_beacon  = true
download_dir = "/home/me/Downloads"   # received files (also settable from the app / CLI)
```

If a firewall is enabled, allow TCP 41717, UDP 41717 (audio) and UDP 41716 (discovery) on trusted interfaces.

Bluetooth starts automatically when `bluetoothd` is running and the adapter is powered on. It recovers when
either comes back, and you can turn it off with `--no-bluetooth` or `bluetooth = false`. Recommended: set
`Privacy = device` in `/etc/bluetooth/main.conf` (then restart `bluetooth`), so the desktop advertises from
rotating addresses rather than its fixed MAC.


## Audio: phone as a speaker for the desktop

`anybridge-audio` (a separate user service) shows each paired device that has audio enabled as a PipeWire
output named after the device, e.g. **"anybridge: Phone"**. Audio is **off by default for each computer**. Turn it on in the phone app
under the device's **Settings → Play audio from this device**. Turning it off removes that computer's output
within a second, and stops playback immediately if it was playing. Pick it in your sound settings, or move an app's stream to it. The phone plays
whatever you send there, with no app open and without pausing or being paused by other apps (anybridge never
requests audio focus). It mutes during calls.

The release installer sets up `anybridge-audio` for you. For diagnostics, `anybridge-audio --test-sink`
creates a local "anybridge: test" output that only encodes.

Latency budget (Wi-Fi), which the design aims to keep under 150 ms:

| Stage | Typical |
|---|---|
| PipeWire capture (256-frame quantum) + 10 ms frame assembly | ~10 ms |
| Opus restricted-low-delay encode | ~2.5 ms |
| Network: encrypted UDP, low-latency Wi-Fi lock on the phone | 3–15 ms |
| Jitter buffer (adaptive; floor 30 ms, or 1.5 × the device's burst + 15 ms) | 30–60 ms |
| Android output (AAudio low-latency; 40 ms when routed to Bluetooth headphones) | 10–40 ms |

**Bluetooth headphones on the phone add their own delay (often 100–250 ms) on top**, and Android disables
its low-latency path for them. For the lowest latency, use the phone speaker or wired/USB headphones. When
the phone↔desktop link itself is on Bluetooth, quality drops to 64 kbps and the buffer grows as needed.

How it works: 10 ms Opus frames at 160 kbps (64 kbps on Bluetooth) go out as encrypted datagrams over UDP.
Over a Bluetooth link they ride the session stream instead, and are dropped rather than queued. The phone runs
an adaptive jitter buffer with loss concealment and catch-up, and steers its playback speed by up to ±0.4% so
clock drift between the devices never accumulates delay.

## File transfer

Send from the desktop app (**Send files** or drag and drop), the CLI (`anybridge send`), the phone app (**Send**
on a device) or Android's share sheet (**Send with anybridge**). On the phone, received files go to **Downloads**
by default. You can choose any folder under **Received files → Change folder**.

- **Fast.** File data travels on its own ordered stream inside the encrypted session, in 64 KiB records. The
  session always sends control messages and audio first, so a big transfer never stalls audio or pings.
  Measured: ~440 MB/s over loopback (the crypto and disk path); over Wi-Fi it runs at link speed (≈26 MB/s on a
  link where raw TCP managed 27 MB/s).
- **Flow-controlled.** The sender keeps at most 16 MiB un-acknowledged, and the receiver acknowledges only what
  it has written to disk. Memory stays bounded on both ends however large the file is.
- **Resumable.** The receiver writes to a hidden partial file (`.anybridge-*.part`; on Android, a pending
  MediaStore entry). After a dropped connection, a switch to Bluetooth, or even a restart of the *receiving*
  app or daemon, the sender re-offers and continues from what the receiver already has. Partial files nobody
  resumes are deleted after 7 days. (Outgoing transfers survive reconnects, but not a restart of the *sending*
  side.)
- **Verified.** The sender streams a SHA-256 of the whole file, and the receiver makes the file visible only if
  its own hash matches. A file that changes while it is being sent is rejected.
- **Safe with untrusted input.** Incoming names are reduced to one plain file name: no paths, `..`, control
  characters, bidi overrides, or leading dots, and the length is capped. Existing files are never overwritten
  (`name (1).ext`). Partial files are created with `O_EXCL`, and the finished file is moved into place with a
  non-replacing link. Offers larger than the free space (minus 64 MiB) are refused. A peer that ignores flow
  control is cut off, and only 4 incoming transfers per device run at once.
- **Per device.** File transfer is a normal feature switch (on by default). Turn it off in the device's
  Settings and that device can no longer send to or receive from you.

## Security model

| Concern | Design |
|---|---|
| Identity | One X25519 static key per device. `DeviceId = SHA-256(public key)`. IPs, hostnames and MACs are never identity. |
| Sessions | `Noise_IK_25519_ChaChaPoly_BLAKE2s` over TCP. The responder reads the initiator's static key from message 1 and drops the connection **before replying** unless that key is paired. To an unknown prober the device reveals nothing. |
| Pairing (QR) | The QR code carries the displaying device's full static key and a 32-byte single-use token. Pairing runs `Noise_IKpsk2` with the token as PSK, so the scanner authenticates the displayer by key, and the displayer only accepts a peer that proves it saw the QR code. There's no SAS to mis-compare and nothing to brute-force. Offers expire after 120 s, are consumed on success, and only one attempt runs at a time. |
| Pairing (nearby) | Both devices must have the pairing menu open; each broadcasts its name for 120 s. Picking a device runs `Noise_XX`, then commit/reveal: the initiator commits to `H(h‖nonce_i)` before seeing `nonce_r`, and the code is `H(h‖nonce_i‖nonce_r)`. A man-in-the-middle therefore gets one blind guess (10⁻⁶) instead of grinding for a collision. No pairing record (name, beacon key, addresses) is exchanged until **both** users confirm. One attempt at a time, rate limited, and the window closes after 3 failures. This is weaker than QR in practice only because it relies on people actually comparing the codes. |
| Bluetooth | BLE adverts carry only `HMAC(beacon_key, "anybridge-ble" ‖ 5-min bucket)[..6]` and the L2CAP PSM: no name, no ID. The device name appears only in pairing adverts while the pairing menu is open. Android restarts its advert on every rotation so it gets a fresh random address, which stops the hint and the MAC being linked. Connections are *insecure* L2CAP CoC (no OS-level Bluetooth pairing), carrying the same Noise IK session as TCP. |
| Downgrade | Protocol name, version and connection mode are bound into the Noise prologue. |
| Transport | Records are capped at 64 KiB, with an in-band REKEY every 65,536 records or 1 h. Pre-auth limits: 10 s handshake timeout, 16 concurrent handshakes. |
| Discovery | LAN beacons carry `HMAC(beacon_key, 5-min bucket)[..8]`. The beacon key is a per-device secret given only to paired peers, so to anyone else beacons are unlinkable random values. Beacons only trigger an authenticated dial; they never confer trust. |
| Storage | Linux: 0700 directory, 0600 files, permissions verified on load, atomic writes. Android: secrets encrypted with a non-exportable Android Keystore AES-GCM key, in `noBackupFilesDir`, with backups disabled. |
| Local IPC | Unix socket in `$XDG_RUNTIME_DIR` (0600), client UID checked with `SO_PEERCRED`, 64 KiB request cap. |
| Feature switches | Per-device switches (app: device **Settings**; CLI: `anybridge feature`) are stored in the trust store. A switched-off feature is not offered to that device at all: it disappears from the other side's negotiated features, and traffic for it is dropped at the router. |
| Plugins | Per-peer ACLs are checked before routing. A plugin that panics is disabled and removed from the advertised manifest without affecting the connection. The `core.` namespace is reserved. |
| Real-time datagrams | Each IP session gets fresh random datagram keys, sent only inside the Noise session. Packets use ChaCha20-Poly1305 with the counter as nonce and the connection ID + counter as AAD, plus a 128-packet replay window that only advances after authentication. Packets with an unknown connection ID are dropped before any crypto runs. |
| File transfer | Only paired devices with the feature on; names sanitized, no overwrites, free-space and flow-control limits, end-to-end SHA-256 before a file becomes visible (see *File transfer*). |
| Untrusted text | Peer names and ping messages are stripped of control characters and length-capped. Linux notification bodies are markup-escaped. |

Not protected: a compromised or rooted device, or code running as your user / the app (it can use the keys).
Android key wrapping protects against file extraction, not a live root attacker.

## Connection management

- Exactly one session per peer. Plugins see no disconnect when the transport changes.
- Priority: LAN (100) > Tailscale (80) > Bluetooth (50). A better path is promoted with no visible disconnect.
  When a device's addresses change (e.g. it joins Wi-Fi while connected over Bluetooth), it pushes an
  `endpoints_update` over the live session, so the switch happens within seconds.
- When the network a TCP session runs over disappears (e.g. Wi-Fi drops), that session is closed straight
  away rather than waiting for the 50 s idle timeout. The fallback (Tailscale or Bluetooth) is dialed
  immediately, and the other side accepts it even though its own view of the old session hasn't timed out yet.
- In range: hearing a paired device's BLE presence advert makes us dial it straight away, Wi-Fi first and
  then Bluetooth (at most once every 30 s while it stays unreachable).
- Simultaneous dials resolve deterministically: two sessions opened by different sides within 10 s keep the one dialed by the higher DeviceId. Otherwise the newer session wins.
- Heartbeat every 15 s, dead after 50 s of silence. Redials use exponential backoff from 1 s to 60 s, reset on network change, on a beacon, or on resume from suspend.
- Tailscale works by direct unicast to the peer's 100.x / fd7a: address learned at pairing and refreshed on every connection.

## Wire protocol (v1)

```
preamble   "ABR1" || mode(1)                 mode 1 = session (IK), 2 = QR pairing (IKpsk2), 3 = nearby pairing (XX)
frames     u16 BE length || Noise message
transports TCP (LAN / Tailscale) or LE L2CAP CoC (Bluetooth); identical byte stream on both
records    kind(1) || body                   0x01 control (CBOR), 0x02 rekey, 0x03 datagram, 0x10 plugin stream (channel || payload)
files      on stream channel 1: offer{id,size,name} accept{id,offset} reject data{id,offset,bytes} ack{id,offset}
           done{id,sha256} complete failed cancel   (ids chosen by the sender; offsets make every step resumable)
control    hello{protocol,name,manifest,endpoints} | heartbeat | heartbeat_ack | envelope{plugin,version,msg_type,seq,payload}
           manifest_update | unpair | bye | pair_info | pair_ack | sas_commit | sas_nonce | sas_reveal | sas_confirm
beacon     "ABB1" || 0x01 || hint(8) || port(u16)                       presence, UDP broadcast every 5 s
pair beacon "ABP1" || 0x01 || port(u16) || offer_id(8) || len || name  nearby pairing, every 1 s while the menu is open
BLE adv    service data under 56f5c3e1-1e91-4ad7-aa2e-b5091626a598 (9 bytes):
           0x11 || hint(6) || psm(u16)   presence      0x12 || offer(6) || psm(u16)   pairing (+ name in scan response)
```

Capability negotiation picks the highest common version for each plugin, in the usable directions. Unknown fields
are ignored and unknown message types are tolerated, so mismatched minor versions keep working.

## Roadmap

1. Sending folders; resuming outgoing transfers after the *sender* restarts.
2. Control-message replay buffer so in-flight messages survive transport promotion.
3. Per-network exposure policy (beacon/listen on/off per Wi-Fi), and Tier-2 external plugins over the IPC socket.
4. Cross-version CI that runs release N-1 against N.

## Building from source

Linux needs a Rust toolchain (stable, edition 2024) and the development files for PipeWire, D-Bus, GTK 4 and
libadwaita (plus `clang` and `cmake` for the bundled audio codec).

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release -p anybridge-linux -p anybridge-gui    # target/release/anybridge{d,,-audio,-gui}
```

Android additionally needs `rustup target add aarch64-linux-android`, `cargo install cargo-ndk`, the Android
SDK and NDK (`ANDROID_HOME`), and JDK 17+:

```sh
cd android
./gradlew installDebug          # builds the Rust core, generates bindings, installs over USB
```

### Making a release

```sh
scripts/set-version.sh 0.2.0    # Cargo, Android versionName/versionCode, AppStream metadata
# add a "## 0.2.0" section to CHANGELOG.md (it becomes the release notes), commit, then:
git tag -a v0.2.0 -m "anybridge 0.2.0" && git push origin main v0.2.0
scripts/release.sh --publish    # test, build everything, upload the GitHub release
```

`scripts/release.sh` without `--publish` only builds: every file lands in `dist/` with `SHA256SUMS`. The
Linux files are built inside an Ubuntu 24.04 container (Docker, see `packaging/docker/`), so the glibc,
GTK and libadwaita versions they need never creep up. `scripts/package-linux.sh` builds just those.
Publishing uses the GitHub CLI (`gh auth login`).

The APK is signed with `android/keystore.properties` (git-ignored):

```properties
storeFile=/path/to/release.jks
storePassword=…
keyAlias=…
keyPassword=…
```

Without it, release APKs are signed with your local debug key, which is fine for your own devices but
can't update an installed official release.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
Contributions are accepted under the same terms.
