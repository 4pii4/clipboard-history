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
    echo "==> Desktop shortcut hint: $HOTKEY"
    # Declare the shortcut on the desktop file so KDE's shortcut settings
    # (System Settings > Shortcuts) list it; binding it there is one click.
    sed -i '/^X-KDE-Shortcuts=/d' "$HOME/.local/share/applications/ringboard-egui.desktop"
    echo "X-KDE-Shortcuts=$HOTKEY" >> "$HOME/.local/share/applications/ringboard-egui.desktop"
    kbuildsycoca6 --noincremental 2>/dev/null || true
    echo "    If it is not active yet, open System Settings > Shortcuts and"
    echo "    bind 'Ringboard' to $HOTKEY (it runs: ringboard-egui toggle)."
fi

echo
echo 'Ringboard installed.'
echo '  Toggle the popup with your hotkey, then:'
echo '  - /     focus search'
echo '  - ↑/↓   move highlight, Enter to paste'
echo '  - Space right-click / entry details'
echo '  - Esc   close (second press clears the search)'
