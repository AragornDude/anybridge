#!/usr/bin/env bash
# Runs INSIDE the release container (scripts/package-linux.sh starts it). Builds the binaries
# once, then every Linux artifact into dist/:
#   anybridge-<v>-linux-x86_64.tar.gz          tarball + install.sh / uninstall.sh
#   anybridge-<v>-lite-x86_64.AppImage         uses the system's GTK 4 / libadwaita
#   anybridge-<v>-bundled-x86_64.AppImage      ships GTK 4 / libadwaita
#   anybridge_<v>_amd64.deb, anybridge-<v>-1.x86_64.rpm, anybridge-<v>-1-x86_64.pkg.tar.zst
set -euo pipefail
cd /src
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
REPO_OWNER=AragornDude
REPO_NAME=anybridge
ID=dev.anybridge.Anybridge

export CARGO_TARGET_DIR=/src/target/container
# No build-machine paths in the binaries.
export RUSTFLAGS="--remap-path-prefix=$CARGO_HOME=/cargo --remap-path-prefix=/src=/anybridge"
export CFLAGS="-ffile-prefix-map=$CARGO_HOME=/cargo" CXXFLAGS="-ffile-prefix-map=$CARGO_HOME=/cargo"
cargo build --release --locked -p anybridge-linux -p anybridge-gui
B=$CARGO_TARGET_DIR/release
PROGRAMS=(anybridged anybridge anybridge-audio anybridge-gui)

W=$CARGO_TARGET_DIR/pkg
rm -rf "$W" && mkdir -p "$W" dist
rm -f dist/anybridge-"$VERSION"-*linux* dist/anybridge-"$VERSION"-*.AppImage* dist/anybridge[-_]"$VERSION"*.{deb,rpm,pkg.tar.zst}

# Shell completions.
C=$W/completions
mkdir -p "$C"
"$B/anybridge" completions bash > "$C/anybridge"
"$B/anybridge" completions zsh > "$C/_anybridge"
"$B/anybridge" completions fish > "$C/anybridge.fish"

desktop_file() { # $1 = Exec value
    sed "s|^Exec=.*|Exec=$1|" packaging/desktop/$ID.desktop
}

# ---------------------------------------------------------------- 1. tarball
NAME=anybridge-$VERSION-linux-x86_64
T=$W/$NAME
mkdir -p "$T"/{bin,systemd,desktop,completions}
cp "${PROGRAMS[@]/#/$B/}" "$T/bin/"
cp packaging/systemd/*.service "$T/systemd/"
cp packaging/desktop/$ID.desktop packaging/icons/$ID.svg "$T/desktop/"
cp "$C"/* "$T/completions/"
cp scripts/install-linux.sh "$T/install.sh"
cp scripts/uninstall-linux.sh "$T/uninstall.sh"
cp README.md LICENSE-MIT LICENSE-APACHE "$T/"
tar czf "dist/$NAME.tar.gz" --owner=0 --group=0 --numeric-owner --sort=name -C "$W" "$NAME"

# ---------------------------------------------------------------- 2. native packages
R=$W/root/usr
install -Dm755 -t "$R/bin" "${PROGRAMS[@]/#/$B/}"
for u in packaging/systemd/*.service; do
    install -d "$R/lib/systemd/user"
    sed 's|^ExecStart=%h/.cargo/bin/|ExecStart=/usr/bin/|' "$u" > "$R/lib/systemd/user/$(basename "$u")"
done
install -d "$R/share/applications"
desktop_file /usr/bin/anybridge-gui > "$R/share/applications/$ID.desktop"
install -Dm644 packaging/icons/$ID.svg "$R/share/icons/hicolor/scalable/apps/$ID.svg"
install -Dm644 packaging/metainfo/$ID.metainfo.xml "$R/share/metainfo/$ID.metainfo.xml"
install -Dm644 "$C/anybridge" "$R/share/bash-completion/completions/anybridge"
install -Dm644 "$C/_anybridge" "$R/share/zsh/site-functions/_anybridge"
install -Dm644 "$C/anybridge.fish" "$R/share/fish/vendor_completions.d/anybridge.fish"
install -Dm644 -t "$R/share/licenses/anybridge" LICENSE-MIT LICENSE-APACHE
install -Dm644 README.md "$R/share/doc/anybridge/README.md"
for p in deb rpm archlinux; do
    VERSION=$VERSION nfpm package -f packaging/nfpm/nfpm.yaml -p "$p" -t dist/
done

# ---------------------------------------------------------------- 3 + 4. AppImages
# Common AppDir content: programs, units (templates for --install), desktop entry, icon, metainfo.
appdir_common() { # $1 = AppDir
    local A=$1
    install -Dm644 -t "$A/usr/share/anybridge/systemd" packaging/systemd/*.service
    install -Dm644 packaging/metainfo/$ID.metainfo.xml "$A/usr/share/metainfo/$ID.metainfo.xml"
    install -Dm644 packaging/icons/$ID.svg "$A/usr/share/icons/hicolor/scalable/apps/$ID.svg"
    install -d "$A/usr/share/applications"
    desktop_file anybridge-gui > "$A/usr/share/applications/$ID.desktop"
}

make_appimage() { # $1 = AppDir, $2 = variant
    local A=$1 out="anybridge-$VERSION-$2-x86_64.AppImage"
    install -m755 packaging/appimage/AppRun "$A/AppRun"
    cp "$A/usr/share/applications/$ID.desktop" "$A/$ID.desktop"
    cp packaging/icons/$ID.svg "$A/$ID.svg"
    ln -sf "$ID.svg" "$A/.DirIcon"
    # Update info lets AppImageUpdate / Gear Lever fetch only the changed blocks of new releases.
    (cd dist && ARCH=x86_64 appimagetool --no-appstream --runtime-file /opt/tools/runtime-x86_64 \
        -u "gh-releases-zsync|$REPO_OWNER|$REPO_NAME|latest|anybridge-*-$2-x86_64.AppImage.zsync" \
        "$A" "$out")
}

# Lite: our programs only; GTK 4 and libadwaita come from the system.
L=$W/lite.AppDir
appdir_common "$L"
install -Dm755 -t "$L/usr/bin" "${PROGRAMS[@]/#/$B/}"
make_appimage "$L" lite

# Bundled: linuxdeploy copies the desktop app's libraries (GTK 4, libadwaita and their
# dependencies, minus glibc and other base libraries) and the GTK plugin adds GTK's data.
# The daemon and audio helper keep using the system's libdbus / libsystemd / libpipewire:
# bundling libpipewire would break on distros that keep PipeWire's modules elsewhere.
F=$W/bundled.AppDir
appdir_common "$F"
DEPLOY_GTK_VERSION=4 linuxdeploy --appdir "$F" \
    --executable "$B/anybridge-gui" \
    --desktop-file "$F/usr/share/applications/$ID.desktop" \
    --icon-file packaging/icons/$ID.svg \
    --plugin gtk >/dev/null
# Added afterwards so linuxdeploy doesn't bundle their libraries.
install -m755 -t "$F/usr/bin" "$B/anybridged" "$B/anybridge" "$B/anybridge-audio"
# GTK needs Adwaita's symbolic icons; most distributions have them, minimal ones may not.
mkdir -p "$F/usr/share/icons"
cp -r /usr/share/icons/Adwaita "$F/usr/share/icons/"
rm -f "$F/AppRun" "$F"/*.desktop "$F"/*.svg "$F/.DirIcon"
make_appimage "$F" bundled

rm -rf "$W"
ls -l dist/
