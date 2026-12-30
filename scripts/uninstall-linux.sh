#!/usr/bin/env bash
# Remove what install.sh installed. Keys, pairings and settings are kept unless you pass --purge.
set -euo pipefail
BIN="$HOME/.local/bin"
UNITS="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"

systemctl --user disable --now anybridged.service anybridge-audio.service 2>/dev/null || true
rm -f "$UNITS/anybridged.service" "$UNITS/anybridge-audio.service"
systemctl --user daemon-reload
rm -f "$BIN"/anybridged "$BIN"/anybridge "$BIN"/anybridge-audio "$BIN"/anybridge-gui
rm -f "$DATA/applications/dev.anybridge.Anybridge.desktop" \
      "$DATA/icons/hicolor/scalable/apps/dev.anybridge.Anybridge.svg" \
      "$DATA/bash-completion/completions/anybridge" \
      "$DATA/zsh/site-functions/_anybridge" \
      "${XDG_CONFIG_HOME:-$HOME/.config}/fish/completions/anybridge.fish"
update-desktop-database -q "$DATA/applications" 2>/dev/null || true

if [[ "${1:-}" == --purge ]]; then
  rm -rf "$DATA/anybridge" "${XDG_CONFIG_HOME:-$HOME/.config}/anybridge"
  echo "anybridge removed, including keys, pairings and settings."
else
  echo "anybridge removed. Keys, pairings and settings remain in $DATA/anybridge and"
  echo "${XDG_CONFIG_HOME:-$HOME/.config}/anybridge (run with --purge to delete them too)."
fi
