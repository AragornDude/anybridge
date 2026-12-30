#!/bin/sh
# Enable the user services for every user (they start at each user's next login).
systemctl --global enable anybridged.service anybridge-audio.service >/dev/null 2>&1 || true
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q /usr/share/applications || true
echo "anybridge: start it now with:  systemctl --user restart anybridged anybridge-audio"
echo "           (or log out and back in). Then open \"anybridge\" from your app launcher."
exit 0
