#!/usr/bin/env bash
# Set the release version everywhere it lives: scripts/set-version.sh 0.2.0
# (Cargo workspace, Cargo.lock, Android versionName/versionCode). Then add a CHANGELOG entry,
# commit, tag v<version> and run scripts/release.sh.
set -euo pipefail
NEW=${1:?usage: set-version.sh X.Y.Z}
[[ "$NEW" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "version must look like 1.2.3" >&2; exit 1; }
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
sed -i "0,/^version = \".*\"/s//version = \"$NEW\"/" Cargo.toml
sed -i "s/^\(\s*versionName = \)\".*\"/\1\"$NEW\"/" android/app/build.gradle.kts
# Internal path dependencies carry the version too.
sed -i -E "s/(anybridge-[a-z]+ = \{ version = )\"[0-9.]+\"/\1\"$NEW\"/" crates/*/Cargo.toml
cargo update -q --workspace
# AppStream release history (software centers show it).
META=packaging/metainfo/dev.anybridge.Anybridge.metainfo.xml
grep -q "release version=\"$NEW\"" "$META" || \
    sed -i "s|<releases>|<releases>\n    <release version=\"$NEW\" date=\"$(date +%F)\"/>|" "$META"
grep -q "^## $NEW" CHANGELOG.md || echo "Reminder: add a '## $NEW' section to CHANGELOG.md (it becomes the release notes)."
echo "Version set to $NEW."
