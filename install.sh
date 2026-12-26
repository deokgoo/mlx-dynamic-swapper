#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET_DIR="$HOME/.mlx-server"
LAUNCH_AGENTS_DIR="$HOME/Library/LaunchAgents"
PLIST_FILE="$LAUNCH_AGENTS_DIR/ai.mlx.server.plist"
LAUNCH_LABEL="ai.mlx.server"
SKIP_TRAY=0

for arg in "$@"; do
    case "$arg" in
        --skip-tray)
            SKIP_TRAY=1
            ;;
        -h|--help)
            echo "Usage: ./install.sh [--skip-tray]"
            echo "  --skip-tray  Install only the daemon and CLI, without building the tray app."
            exit 0
            ;;
        *)
            echo "Unknown argument: $arg" >&2
            echo "Usage: ./install.sh [--skip-tray]" >&2
            exit 1
            ;;
    esac
done

# Install a binary without ever overwriting the running one in place:
# copy to a temp file in the same directory, ad-hoc codesign it there,
# then atomically rename over the destination. Replacing a running
# macOS binary with cp, or swapping it without re-signing, gets the
# new process SIGKILLed by the kernel's code-signing enforcement.
install_binary() {
    local src="$1"
    local dest="$2"
    local tmp
    tmp="$(dirname "$dest")/.$(basename "$dest").tmp.$$"

    cp "$src" "$tmp"
    chmod +x "$tmp"
    if ! codesign --force -s - "$tmp"; then
        rm -f "$tmp"
        echo "codesign failed for $dest; existing binary left untouched." >&2
        exit 1
    fi
    mv -f "$tmp" "$dest"
}

echo "=== MLX Dynamic Model Swapper Installer ==="

# 1. Ensure target directory exists
mkdir -p "$TARGET_DIR/bin"
mkdir -p "$HOME/.local/bin"

# 2. Build and install Rust native swapper
echo "[1/5] Building rust-swapper in release mode..."
(cd "$SCRIPT_DIR/rust-swapper" && cargo build --release)
install_binary \
    "$SCRIPT_DIR/rust-swapper/target/release/mlx-swapper" \
    "$TARGET_DIR/bin/mlx-swapper"

# 3. Install CLI tool and configuration
echo "[2/5] Installing mlx CLI and default configuration..."
ln -sf "$SCRIPT_DIR/bin/mlx" "$HOME/.local/bin/mlx"
chmod +x "$HOME/.local/bin/mlx"

if [ ! -f "$TARGET_DIR/config.toml" ]; then
    echo "Creating default configuration at $TARGET_DIR/config.toml..."
    cp "$SCRIPT_DIR/config.example.toml" "$TARGET_DIR/config.toml"
fi

# 4. Build and install the tray app (web bundle first: the Tauri
#    frontendDist points at ../web/dist)
if [ "$SKIP_TRAY" -eq 1 ]; then
    echo "[3/5] Skipping tray app (--skip-tray)."
elif ! command -v npm >/dev/null 2>&1; then
    echo "[3/5] WARNING: npm not found; skipping tray app build." >&2
    echo "      Install Node.js and re-run ./install.sh to build the tray app." >&2
else
    echo "[3/5] Building tray app (desktop web bundle + Tauri binary)..."
    if [ -f "$SCRIPT_DIR/desktop/web/package-lock.json" ]; then
        npm --prefix "$SCRIPT_DIR/desktop/web" ci
    else
        npm --prefix "$SCRIPT_DIR/desktop/web" install
    fi
    npm --prefix "$SCRIPT_DIR/desktop/web" run build
    (cd "$SCRIPT_DIR/desktop/src-tauri" && cargo build --release)
    install_binary \
        "$SCRIPT_DIR/desktop/src-tauri/target/release/mlx-swapper-tray" \
        "$TARGET_DIR/bin/mlx-swapper-tray"
fi

# 4.5 Build and install the web dashboard. The daemon serves
#     ~/.mlx-server/web/dist (config web_dist_dir default ./web/dist
#     relative to the LaunchAgent working directory); without this
#     step it keeps serving whatever stale build is lying around.
if ! command -v npm >/dev/null 2>&1; then
    echo "WARNING: npm not found; dashboard not rebuilt (existing dist kept)." >&2
else
    echo "[3.5/5] Building web dashboard..."
    if [ -f "$SCRIPT_DIR/web/package-lock.json" ]; then
        npm --prefix "$SCRIPT_DIR/web" ci
    else
        npm --prefix "$SCRIPT_DIR/web" install
    fi
    npm --prefix "$SCRIPT_DIR/web" run build
    rm -rf "$TARGET_DIR/web/dist"
    mkdir -p "$TARGET_DIR/web"
    cp -R "$SCRIPT_DIR/web/dist" "$TARGET_DIR/web/dist"
fi

# 5. Generate and copy LaunchAgent plist (via temp file so a failed
#    render never truncates the installed plist)
echo "[4/5] Configuring macOS LaunchAgent..."
mkdir -p "$LAUNCH_AGENTS_DIR"
PLIST_TMP="$PLIST_FILE.tmp.$$"
sed "s|{{HOME}}|$HOME|g" "$SCRIPT_DIR/ai.mlx.server.plist.template" > "$PLIST_TMP"
mv -f "$PLIST_TMP" "$PLIST_FILE"

# 6. (Re)start the LaunchAgent. bootout is a no-op error when the
#    service was never loaded (first install), so don't let it abort.
echo "[5/5] Starting service via launchctl..."
LAUNCH_DOMAIN="gui/$(id -u)"

# Validate the config with the freshly installed binary before touching
# the running service: a broken config must fail here, loudly, not as a
# launchd crash loop after the old daemon is already down.
if ! "$TARGET_DIR/bin/mlx-swapper" check-config; then
    echo "ERROR: config validation failed; service left as-is." >&2
    echo "       Fix $TARGET_DIR/config.toml and re-run ./install.sh" >&2
    exit 1
fi

# If the proxy port is held by a daemon launchd does not manage (e.g.
# started by hand or another supervisor), bootstrap would crash-loop on
# AddrInUse. Refuse with instructions instead of failing silently.
PROXY_PORT="$(sed -n 's/^[[:space:]]*proxy_port_main[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$TARGET_DIR/config.toml" 2>/dev/null | head -1)"
PROXY_PORT="${PROXY_PORT:-1234}"
if ! launchctl print "$LAUNCH_DOMAIN/$LAUNCH_LABEL" >/dev/null 2>&1; then
    PORT_PID="$(lsof -nP -iTCP:"$PROXY_PORT" -sTCP:LISTEN -t 2>/dev/null | head -1 || true)"
    if [ -n "$PORT_PID" ]; then
        echo "ERROR: port $PROXY_PORT is already in use by PID $PORT_PID, and" >&2
        echo "       $LAUNCH_LABEL is not loaded in launchd. A daemon started" >&2
        echo "       outside launchd is running unsupervised; stop it first" >&2
        echo "       (kill $PORT_PID), then re-run ./install.sh so launchd" >&2
        echo "       manages the service with KeepAlive." >&2
        exit 1
    fi
fi

launchctl bootout "$LAUNCH_DOMAIN/$LAUNCH_LABEL" 2>/dev/null || true
if ! BOOTSTRAP_ERR="$(launchctl bootstrap "$LAUNCH_DOMAIN" "$PLIST_FILE" 2>&1)"; then
    if launchctl print "$LAUNCH_DOMAIN/$LAUNCH_LABEL" >/dev/null 2>&1; then
        # Already loaded (e.g. bootout raced a respawn): restart in place
        # so the freshly installed binary is the one running.
        launchctl kickstart -k "$LAUNCH_DOMAIN/$LAUNCH_LABEL"
    else
        echo "ERROR: launchctl bootstrap failed: $BOOTSTRAP_ERR" >&2
        exit 1
    fi
fi

echo "✔ Installation complete!"
echo "Check status with: mlx status"
echo "View logs with:   mlx logs"
if [ "$SKIP_TRAY" -eq 0 ] && [ -x "$TARGET_DIR/bin/mlx-swapper-tray" ]; then
    echo "Tray app:         $TARGET_DIR/bin/mlx-swapper-tray"
fi
