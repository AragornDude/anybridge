#!/usr/bin/env bash
# Build all release artifacts into dist/ and, with --publish, upload them as a GitHub release.
#
#   scripts/release.sh             test + build everything, write dist/SHA256SUMS
#   scripts/release.sh --publish   the same, then create (or refresh) GitHub release v<version>
#
# Release flow: scripts/set-version.sh X.Y.Z -> CHANGELOG entry -> commit -> git tag vX.Y.Z ->
# git push origin main vX.Y.Z -> scripts/release.sh --publish
#
# Needs: Rust, Docker (Linux builds run in an Ubuntu 24.04 container), the Android SDK/NDK and
# cargo-ndk, and for --publish the GitHub CLI (`gh auth login`).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
REPO=AragornDude/anybridge
PUBLISH=0
[[ "${1:-}" == --publish ]] && PUBLISH=1

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP_VERSION=$(sed -n 's/.*versionName = "\(.*\)"/\1/p' android/app/build.gradle.kts)
TAG=v$VERSION
fail() { echo "error: $*" >&2; exit 1; }
[[ "$VERSION" == "$APP_VERSION" ]] || fail "Cargo.toml says $VERSION but Android versionName is $APP_VERSION (use scripts/set-version.sh)"
grep -q "^## $VERSION" CHANGELOG.md || fail "CHANGELOG.md has no '## $VERSION' section"
grep -q "release version=\"$VERSION\"" packaging/metainfo/dev.anybridge.Anybridge.metainfo.xml \
    || fail "metainfo has no <release version=\"$VERSION\"> entry (use scripts/set-version.sh)"
[[ -f android/keystore.properties ]] || echo "warning: android/keystore.properties missing; the APK will be signed with the debug key" >&2

if ((PUBLISH)); then
    command -v gh >/dev/null || fail "the GitHub CLI (gh) is needed for --publish"
    [[ -z "$(git status --porcelain)" ]] || fail "commit your changes first (the release must match a tag)"
    [[ "$(git rev-parse -q --verify "refs/tags/$TAG^{commit}" || true)" == "$(git rev-parse HEAD)" ]] \
        || fail "tag $TAG must exist and point at HEAD: git tag -a $TAG -m 'anybridge $VERSION'"
    git ls-remote --exit-code --tags origin "refs/tags/$TAG" >/dev/null \
        || fail "push the tag first: git push origin main $TAG"
fi

echo "==> tests"
cargo test --workspace --locked -q

scripts/package-linux.sh

echo "==> Android APK"
(cd android && ./gradlew -q assembleRelease)
cp android/app/build/outputs/apk/release/app-release.apk "dist/anybridge-$VERSION-android-arm64.apk"

echo "==> checksums"
(cd dist && rm -f SHA256SUMS && sha256sum anybridge[-_]"$VERSION"* > SHA256SUMS && cat SHA256SUMS)
mapfile -t FILES < <(cd dist && ls anybridge[-_]"$VERSION"* SHA256SUMS)

if ((PUBLISH)); then
    echo "==> GitHub release $TAG"
    NOTES=$(mktemp)
    awk -v v="## $VERSION" 'index($0, v) == 1 {on=1; next} /^## / {on=0} on' CHANGELOG.md > "$NOTES"
    cat >> "$NOTES" <<NOTES

---
**Which file?** Android: the \`.apk\` (or add this repository to [Obtainium](https://github.com/ImranR98/Obtainium) for automatic updates).
Linux: a package for your distribution (\`.deb\`, \`.rpm\`, \`.pkg.tar.zst\`), an AppImage (\`bundled\` works without GTK installed; \`lite\` is smaller and uses your system's GTK), or the \`.tar.gz\` with \`install.sh\`. See the README for details.
NOTES
    if gh release view "$TAG" -R "$REPO" >/dev/null 2>&1; then
        gh release upload "$TAG" -R "$REPO" --clobber "${FILES[@]/#/dist/}"
        gh release edit "$TAG" -R "$REPO" --notes-file "$NOTES"
    else
        gh release create "$TAG" -R "$REPO" --verify-tag --title "anybridge $VERSION" --notes-file "$NOTES" "${FILES[@]/#/dist/}"
    fi
    rm -f "$NOTES"
    echo "Published: https://github.com/$REPO/releases/tag/$TAG"
fi
