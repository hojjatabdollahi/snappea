set dotenv-load := true

name := 'snappea'
trim := 'snappea-edit'
export APPID := 'io.github.hojjatabdollahi.snappea'

rootdir := ''
prefix := '/usr'

base-dir := absolute_path(clean(rootdir / prefix))

export INSTALL_DIR := base-dir / 'share'

cargo-target-dir := env('CARGO_TARGET_DIR', 'target')

bin-src := cargo-target-dir / 'release' / name
bin-dst := base-dir / 'bin' / name

trim-bin-src := cargo-target-dir / 'release' / trim
trim-bin-dst := base-dir / 'bin' / trim

desktop-src := name / 'data' / 'io.github.hojjatabdollahi.snappea.desktop'
desktop-dst := base-dir / 'share' / 'applications' / 'io.github.hojjatabdollahi.snappea.desktop'

trim-desktop-src := trim / 'res' / 'io.github.hojjatabdollahi.snappea.edit.desktop'
trim-desktop-dst := base-dir / 'share' / 'applications' / 'io.github.hojjatabdollahi.snappea.edit.desktop'

metainfo-src := name / 'data' / 'io.github.hojjatabdollahi.snappea.metainfo.xml'
metainfo-dst := base-dir / 'share' / 'metainfo' / 'io.github.hojjatabdollahi.snappea.metainfo.xml'

appicon-src := name / 'data' / 'logo.svg'
appicon-dst := base-dir / 'share' / 'icons' / 'hicolor' / 'scalable' / 'apps' / 'io.github.hojjatabdollahi.snappea.svg'

icons-src := name / 'data' / 'icons' / 'scalable' / 'actions'
icons-dst := base-dir / 'share' / 'icons' / 'hicolor' / 'scalable' / 'actions'

portal-src := name / 'data' / 'snappea.portal'
portal-dst := base-dir / 'share' / 'xdg-desktop-portal' / 'portals' / 'snappea.portal'

service-src := name / 'data' / 'io.github.hojjatabdollahi.snappea.service'
service-dst := base-dir / 'share' / 'dbus-1' / 'services' / 'io.github.hojjatabdollahi.snappea.service'

default: build-release

# Compiles the whole workspace in debug mode
build-debug *args:
    cargo build {{args}}

# Compiles the whole workspace in release mode
build-release *args:
    cargo build --release {{args}}

# Check with cargo
check *args:
    cargo clippy --workspace --all-targets {{args}}

test:
    cargo test --workspace

# Cleans build artifacts
clean:
    cargo clean

# Removes vendored dependencies
clean-vendor:
    rm -rf .cargo vendor vendor.tar

# Compiles release profile with vendored dependencies
build-vendored *args: vendor-extract (build-release '--frozen --offline' args)

# Vendor dependencies locally
vendor:
    #!/usr/bin/env bash
    mkdir -p .cargo
    cargo vendor --sync Cargo.toml | head -n -1 > .cargo/config.toml
    echo 'directory = "vendor"' >> .cargo/config.toml
    tar pcf vendor.tar .cargo vendor
    rm -rf .cargo vendor

# Extracts vendored dependencies
vendor-extract:
    rm -rf vendor
    tar pxf vendor.tar

# Runs the capture app
run *args:
    cargo run -p {{name}} -- {{args}}

# Runs the trimmer on a clip
run-trim *args:
    cargo run -p {{trim}} -- {{args}}

# Build a .deb package (works correctly in git worktrees)
deb *args:
    cargo build --release --locked {{args}}
    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) cargo deb -p {{name}} --no-build

# `install` runs as root; building there would leave target/ root-owned.
_built:
    @for bin in {{bin-src}} {{trim-bin-src}}; do \
        if [ ! -f "$bin" ]; then \
            echo "error: $bin not found — run 'just' first, as your own user." >&2; \
            echo "       (with CARGO_TARGET_DIR set, use 'sudo -E just install')" >&2; \
            exit 1; \
        fi; \
    done

# Install files
install: _built
    install -Dm0755 {{bin-src}} {{bin-dst}}
    install -Dm0755 {{trim-bin-src}} {{trim-bin-dst}}
    install -Dm0644 {{desktop-src}} {{desktop-dst}}
    install -Dm0644 {{trim-desktop-src}} {{trim-desktop-dst}}
    install -Dm0644 {{metainfo-src}} {{metainfo-dst}}
    install -Dm0644 {{appicon-src}} {{appicon-dst}}
    install -Dm0644 -t {{icons-dst}} {{icons-src}}/*.svg
    install -Dm0644 {{portal-src}} {{portal-dst}}
    install -Dm0644 {{service-src}} {{service-dst}}
    @just rootdir={{rootdir}} prefix={{prefix}} _refresh-caches
    @echo ""
    @echo "Installed snappea and snappea-edit to {{base-dir}}/bin."
    @echo "Run 'just install-portal' (as your user, not root) to make SnapPea"
    @echo "the default screenshot tool."

# Skipped under a rootdir, where the package manager owns the caches.
_refresh-caches:
    @if [ -z "{{rootdir}}" ]; then \
        if command -v update-desktop-database >/dev/null 2>&1; then \
            update-desktop-database -q "{{base-dir}}/share/applications" || true; \
        fi; \
        if command -v gtk-update-icon-cache >/dev/null 2>&1; then \
            gtk-update-icon-cache -qtf "{{base-dir}}/share/icons/hicolor" || true; \
        fi; \
    fi

# Report which optional runtime tools are present
doctor:
    @for tool in ffmpeg gst-launch-1.0 tesseract; do \
        if command -v "$tool" >/dev/null 2>&1; then \
            echo "  ok      $tool"; \
        else \
            echo "  missing $tool"; \
        fi; \
    done
    @echo ""
    @echo "ffmpeg and GStreamer are required by snappea-edit."
    @echo "tesseract enables OCR."

# Per-user, so resolve the invoking user's home even under sudo.
portal-conf := '"$(getent passwd "${SUDO_USER:-$(id -un)}" | cut -d: -f6)/.config/xdg-desktop-portal/cosmic-portals.conf"'

# Install portal config to use SnapPea as the default screenshot tool
install-portal:
    @CONF={{portal-conf}}; \
    mkdir -p "$(dirname "$CONF")"; \
    printf '[preferred]\ndefault=cosmic;gtk;\norg.freedesktop.impl.portal.Screenshot=snappea\n' > "$CONF"; \
    echo "Portal config written to $CONF"; \
    echo "Restart xdg-desktop-portal to apply: run 'just restart-portal' as your user (not sudo),"; \
    echo "or log out and back in."

# Restart xdg-desktop-portal under any init: systemd, dinit, OpenRC, runit, s6, sysvinit, ...
restart-portal:
    #!/bin/sh
    if [ "$(id -u)" = 0 ]; then echo "Run this as your user, not root: it restarts your session's portal." >&2; exit 1; fi
    if [ -d /run/systemd/system ] && systemctl --user restart xdg-desktop-portal 2>/dev/null; then echo "Restarted with systemctl"; exit 0; fi
    if command -v dinitctl >/dev/null && dinitctl --user restart xdg-desktop-portal >/dev/null 2>&1; then echo "Restarted with dinitctl"; exit 0; fi
    if command -v rc-service >/dev/null && rc-service --user xdg-desktop-portal restart >/dev/null 2>&1; then echo "Restarted with rc-service"; exit 0; fi
    # No service manager owns it: stop the frontend (not the -gtk/-cosmic backends)
    # and let a supervisor (runit, s6, ...) or D-Bus activation start it again.
    me="$(id -u)"
    old="$(pgrep -u "$me" -f '(^|/)xdg-desktop-portal( |$)')"
    [ -n "$old" ] && kill -TERM $old
    # Wait for those processes only: a supervisor may already have started a new one.
    i=0
    while [ -n "$old" ] && kill -0 $old 2>/dev/null && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i+1)); done
    dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus.StartServiceByName string:org.freedesktop.portal.Desktop uint32:0 >/dev/null
    echo "Restarted xdg-desktop-portal"

# Uninstall files
uninstall:
    rm -f {{bin-dst}}
    rm -f {{trim-bin-dst}}
    rm -f {{desktop-dst}}
    rm -f {{trim-desktop-dst}}
    rm -f {{metainfo-dst}}
    rm -f {{appicon-dst}}
    @for f in {{icons-src}}/*.svg; do \
        rm -f "{{icons-dst}}/$(basename "$f")"; \
    done
    rm -f {{portal-dst}}
    rm -f {{service-dst}}
    @just rootdir={{rootdir}} prefix={{prefix}} _refresh-caches
    @OURS="$(printf '[preferred]\ndefault=cosmic;gtk;\norg.freedesktop.impl.portal.Screenshot=snappea\n')"; \
    CONF={{portal-conf}}; \
    if [ -f "$CONF" ]; then \
        if [ "$(cat "$CONF")" = "$OURS" ]; then \
            rm -f "$CONF"; \
            echo "Removed $CONF"; \
        else \
            echo "Note: $CONF has custom content — not removing."; \
        fi; \
    fi
