#!/usr/bin/env bash
# One-shot Ringboard installer: builds from THIS repository (so you get your
# local patches), installs binaries + systemd units + desktop entry, and
# wires the toggle hotkey for KDE. Safe to re-run.
#
# Usage: ./install.sh [--hotkey KEY] [--skip-hotkey]
set -euo pipefail

cd "$(dirname "$0")"

HOTKEY='Meta+`'
SKIP_HOTKEY=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --hotkey) HOTKEY="$2"; shift 2 ;;
        --skip-hotkey) SKIP_HOTKEY=1; shift ;;
        *) echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

echo '==> Checking nightly Rust toolchain'
if ! rustup toolchain list | grep -q nightly; then
    echo '    Installing nightly (required by this repo: rust-toolchain)'
    rustup toolchain install nightly --profile minimal
fi
if ! rustup which cargo >/dev/null 2>&1; then
    echo 'rustup/cargo not found. Install from https://rustup.rs and re-run.' >&2
    exit 1
fi
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"

echo '==> Building release binaries (this can take a few minutes)'
rustup run nightly cargo build --release -p clipboard-history-server
rustup run nightly cargo build --release \
    -p clipboard-history-egui \
    --no-default-features --features "${XDG_SESSION_TYPE:-wayland}"
rustup run nightly cargo build --release \
    -p clipboard-history-"${XDG_SESSION_TYPE:-wayland}" \
    --no-default-features
rustup run nightly cargo build --release -p clipboard-history
BIN="$PWD/target/release"

echo '==> Installing binaries to ~/.local/bin'
mkdir -p "$HOME/.local/bin"
install -m 755 "$BIN/ringboard-server" "$BIN/ringboard-egui" "$BIN/ringboard" \
    "$BIN/ringboard-${XDG_SESSION_TYPE:-wayland}" "$HOME/.local/bin/"
if ! [[ ":$PATH:" == *":$HOME/.local/bin:"* ]]; then
    echo '    NOTE: add ~/.local/bin to your PATH (or re-login; most distros set it up).'
fi

echo '==> Installing systemd user units'
mkdir -p "$HOME/.config/systemd/user"
install -m 644 ringboard.slice "$HOME/.config/systemd/user/"
install -m 644 server/ringboard-server.service "$HOME/.config/systemd/user/"
sed "s|ExecStart=ringboard-server|ExecStart=$HOME/.local/bin/ringboard-server|" \
    server/ringboard-server.service > "$HOME/.config/systemd/user/ringboard-server.service"
sed "s|ExecStart=ringboard-${XDG_SESSION_TYPE:-wayland}|ExecStart=$HOME/.local/bin/ringboard-${XDG_SESSION_TYPE:-wayland}|" \
    "${XDG_SESSION_TYPE:-wayland}/ringboard-${XDG_SESSION_TYPE:-wayland}.service" \
    > "$HOME/.config/systemd/user/ringboard-${XDG_SESSION_TYPE:-wayland}.service"

echo '==> Installing desktop entry + icon'
install -m 755 egui/ringboard-egui.desktop "$HOME/.local/share/applications/" 2>/dev/null || true
sed -i "s|^Exec=ringboard-egui.*|Exec=$HOME/.local/bin/ringboard-egui toggle|" \
    "$HOME/.local/share/applications/ringboard-egui.desktop"
mkdir -p "$HOME/.local/share/icons/hicolor/1024x1024/"
install -m 644 logo.jpeg "$HOME/.local/share/icons/hicolor/1024x1024/ringboard.jpeg"
sed -i "s|^Icon=.*|Icon=$HOME/.local/share/icons/hicolor/1024x1024/ringboard.jpeg|" \
    "$HOME/.local/share/applications/ringboard-egui.desktop"
# Keep the window-list matching stable
grep -q 'StartupWMClass' "$HOME/.local/share/applications/ringboard-egui.desktop" || \
    echo 'StartupWMClass=ringboard-egui' >> "$HOME/.local/share/applications/ringboard-egui.desktop"

echo '==> Starting services'
systemctl --user daemon-reload
systemctl --user enable --now ringboard-server.service
# Stop an old watcher if the session type changed, then enable the current one.
systemctl --user disable --now ringboard-x11.service 2>/dev/null || true
systemctl --user enable --now "ringboard-${XDG_SESSION_TYPE:-wayland}.service"

if [[ $SKIP_HOTKEY -eq 0 ]]; then
    echo "==> Wiring toggle hotkey: $HOTKEY"
    DESKTOP_FILE="$HOME/.local/share/applications/ringboard-egui.desktop"
    # Declare the shortcut on the desktop file so KDE picks it up as a
    # command shortcut (this is what makes it appear in kglobalaccel).
    sed -i '/^X-KDE-Shortcuts=/d; /^X-KDE-GlobalAccel-CommandShortcut=/d' "$DESKTOP_FILE"
    printf 'X-KDE-GlobalAccel-CommandShortcut=true\nX-KDE-Shortcuts=%s\n' "$HOTKEY" >> "$DESKTOP_FILE"
    # Mirror it in kglobalshortcutsrc (editing this file alone does nothing
    # until kglobalaccel reloads it — kbuildsycoca's databaseChanged signal
    # plus a kglobalaccel restart make it take).
    KGSRC="$HOME/.config/kglobalshortcutsrc"
    mkdir -p "$HOME/.config"
    sed -i '/^\[services\]\[ringboard-egui.desktop\]/,/^$/{/^_launch=/d}' "$KGSRC" 2>/dev/null || true
    printf '\n[services][ringboard-egui.desktop]\n_launch=%s\n' "$HOTKEY" >> "$KGSRC"
    kbuildsycoca6 --noincremental 2>/dev/null || true
    if pgrep -x kglobalaccel >/dev/null; then
        pkill -x kglobalaccel   # respawns (D-Bus-activatable) and re-reads
    fi
    echo "    Bound: $HOTKEY runs ringboard-egui toggle (show ⇄ hide)."
fi

echo
echo 'Ringboard installed.'
echo '  Toggle the popup with your hotkey, then:'
echo '  - /     focus search'
echo '  - ↑/↓   move highlight, Enter to paste'
echo '  - Space right-click / entry details'
echo '  - Esc   close (second press clears the search)'
