#!/usr/bin/env bash
# Install anybridge for the current user from an extracted release bundle:
# binaries into ~/.local/bin, systemd user units, then start them.
set -euo pipefail
cd "$(dirname "$0")"
BIN="$HOME/.local/bin"
UNITS="$HOME/.config/systemd/user"

# Read the linker cache once: piping it straight into `grep -q` makes ldconfig die of
# SIGPIPE when grep exits early, which `pipefail` would report as "missing".
libcache=$(ldconfig -p 2>/dev/null || true)
missing=()
for lib in libpipewire-0.3.so.0 libdbus-1.so.3 libsystemd.so.0; do
  if ! grep -qF "$lib" <<<"$libcache" && [[ ! -e "/usr/lib/$lib" ]]; then
    missing+=("$lib")
  fi
done
if ((${#missing[@]})); then
  echo "Missing libraries: ${missing[*]} (install pipewire / dbus / systemd-libs)" >&2
  exit 1
fi

install -Dm755 bin/anybridged bin/anybridge bin/anybridge-audio -t "$BIN"

# The desktop app (optional): needs GTK 4 and libadwaita.
gui_missing=()
for lib in libgtk-4.so.1 libadwaita-1.so.0; do
  if ! grep -qF "$lib" <<<"$libcache" && [[ ! -e "/usr/lib/$lib" ]]; then
    gui_missing+=("$lib")
  fi
done
if [[ -f bin/anybridge-gui ]]; then
  install -Dm755 bin/anybridge-gui -t "$BIN"
  mkdir -p "$HOME/.local/share/applications"
  sed "s|@BIN@|$BIN|" desktop/dev.anybridge.Anybridge.desktop > "$HOME/.local/share/applications/dev.anybridge.Anybridge.desktop"
  install -Dm644 desktop/dev.anybridge.Anybridge.svg "$HOME/.local/share/icons/hicolor/scalable/apps/dev.anybridge.Anybridge.svg"
  update-desktop-database -q "$HOME/.local/share/applications" 2>/dev/null || true
  if ((${#gui_missing[@]})); then
    echo "The desktop app needs: ${gui_missing[*]} (install gtk4 and libadwaita). The daemon and CLI work without it."
  fi
fi
# Shell completions for the `anybridge` command.
if [[ -d completions ]]; then
  install -Dm644 completions/anybridge "$HOME/.local/share/bash-completion/completions/anybridge"
  install -Dm644 completions/_anybridge "$HOME/.local/share/zsh/site-functions/_anybridge"
  install -Dm644 completions/anybridge.fish "${XDG_CONFIG_HOME:-$HOME/.config}/fish/completions/anybridge.fish"
fi
mkdir -p "$UNITS"
for u in systemd/*.service; do
  sed "s|%h/.cargo/bin|%h/.local/bin|" "$u" > "$UNITS/$(basename "$u")"
done
systemctl --user daemon-reload
systemctl --user enable anybridged.service anybridge-audio.service
# restart (not just start): an upgrade must replace already-running old binaries.
systemctl --user restart anybridged.service anybridge-audio.service

case ":$PATH:" in *":$BIN:"*) ;; *) echo "Note: add $BIN to your PATH to use the 'anybridge' command." ;; esac

if systemctl is-active -q firewalld 2>/dev/null || systemctl is-active -q ufw 2>/dev/null; then
  echo "A firewall is active. Allow on your home/trusted zone: TCP 41717, UDP 41717 (audio), UDP 41716 (discovery)."
fi
if ! systemctl is-active -q bluetooth 2>/dev/null; then
  echo "Bluetooth is not running (optional): sudo systemctl enable --now bluetooth"
fi

sleep 1
"$BIN/anybridge" status || true
echo
echo "To remove anybridge later, run ./uninstall.sh from this folder."
echo "Next: open \"anybridge\" from your app launcher (or run 'anybridge pair') and scan the QR code with the phone app."
