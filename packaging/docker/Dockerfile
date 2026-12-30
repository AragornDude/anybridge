# Build environment for every Linux release artifact (scripts/package-linux.sh runs it).
# Ubuntu 24.04 sets the floor: binaries need glibc >= 2.39, the desktop app GTK >= 4.14 and
# libadwaita >= 1.5, and the bundled AppImage ships exactly these libraries.
FROM ubuntu:24.04

ARG NFPM_VERSION=2.49.2
ARG APPIMAGETOOL_VERSION=1.9.1
ARG APPIMAGE_RUNTIME_VERSION=20251108
ARG LINUXDEPLOY_VERSION=1-alpha-20251107-1
ARG LINUXDEPLOY_GTK_COMMIT=87d45fbe85bfcb31d885c4c66baba34b26443997

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential clang cmake pkg-config curl ca-certificates file git zsync \
        libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libsystemd-dev \
        libgtk-4-dev libadwaita-1-dev librsvg2-common adwaita-icon-theme desktop-file-utils \
    && rm -rf /var/lib/apt/lists/*

# Rust, usable by whatever uid the container runs as.
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/opt/tools:$PATH
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
    && chmod -R a+rwX /opt/rustup /opt/cargo

# Packaging tools, pinned. AppImage tools run extracted (no FUSE inside containers).
ENV APPIMAGE_EXTRACT_AND_RUN=1
RUN mkdir -p /opt/tools && cd /opt/tools \
    && curl -fsSL "https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz" | tar xz nfpm \
    && curl -fsSLo appimagetool "https://github.com/AppImage/appimagetool/releases/download/${APPIMAGETOOL_VERSION}/appimagetool-x86_64.AppImage" \
    && curl -fsSLo runtime-x86_64 "https://github.com/AppImage/type2-runtime/releases/download/${APPIMAGE_RUNTIME_VERSION}/runtime-x86_64" \
    && curl -fsSLo linuxdeploy "https://github.com/linuxdeploy/linuxdeploy/releases/download/${LINUXDEPLOY_VERSION}/linuxdeploy-x86_64.AppImage" \
    && curl -fsSLo linuxdeploy-plugin-gtk.sh "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/${LINUXDEPLOY_GTK_COMMIT}/linuxdeploy-plugin-gtk.sh" \
    && chmod +x nfpm appimagetool linuxdeploy linuxdeploy-plugin-gtk.sh
