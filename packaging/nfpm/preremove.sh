#!/bin/sh
# Called with "upgrade" (deb) or a count >= 1 (rpm) during upgrades: keep the services then.
# Arch calls this only on removal.
case "${1:-}" in
    upgrade|1|2) exit 0 ;;
esac
systemctl --global disable anybridged.service anybridge-audio.service >/dev/null 2>&1 || true
echo "anybridge: running copies stop at logout (or: systemctl --user stop anybridged anybridge-audio)."
exit 0
