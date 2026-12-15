#!/usr/bin/env bash
# bootstrap.sh - build, install, and enable z440fan as a systemd service.
#
# One-shot (from your git instance, adjust the URL to match):
#   curl -fsSL https://your-git-instance/hp-fan-control/raw/branch/main/bootstrap.sh | sudo bash
#
# Or from an existing clone:
#   sudo ./bootstrap.sh
#
# Run from a clone, it builds in place. Piped through curl (no source tree
# next to it), it clones the repository first, builds there, and removes the
# temporary clone afterwards.

set -euo pipefail

# Where to clone from when run outside a source tree. Point this at your
# git instance, or override with Z440FAN_REPO_URL.
REPO_URL="${Z440FAN_REPO_URL:-https://your-git-instance/hp-fan-control.git}"

BIN_NAME="z440fan"
BIN_DEST="/usr/local/bin/$BIN_NAME"
SERVICE_NAME="z440fan-daemon.service"
SERVICE_DEST="/etc/systemd/system/$SERVICE_NAME"
CONF_DIR="/etc/z440fan"
CONF_FILE="$CONF_DIR/z440fan.conf"

log() { echo "==> $*"; }
die() { echo "error: $*" >&2; exit 1; }

# --- preflight -------------------------------------------------------------

if [[ $EUID -ne 0 ]]; then
    die "this script must be run as root (try: sudo $0)"
fi

# rustup installs cargo to ~/.cargo/bin, which sudo's secure_path often
# omits. Add the usual locations before giving up on cargo.
if ! command -v cargo >/dev/null 2>&1; then
    for d in "$HOME/.cargo/bin" /root/.cargo/bin /usr/local/cargo/bin; do
        if [[ -x "$d/cargo" ]]; then
            export PATH="$d:$PATH"
            break
        fi
    done
fi
command -v cargo >/dev/null 2>&1 ||
    die "cargo not found — install Rust (https://rustup.rs), or put cargo on sudo's PATH"

# --- locate the source tree ------------------------------------------------

SCRIPT_PATH="${BASH_SOURCE[0]:-}"
CLONED=0
WORKDIR=""

if [[ -n "$SCRIPT_PATH" && -f "$(dirname "$SCRIPT_PATH")/Cargo.toml" ]]; then
    # Run from inside a clone: build in place.
    SRC_DIR="$(cd "$(dirname "$SCRIPT_PATH")" && pwd)"
else
    # Piped through curl, or run from outside a clone: fetch the source.
    command -v git >/dev/null 2>&1 || die "git not found — cannot fetch the source tree"
    CLONED=1
    WORKDIR="$(mktemp -d /tmp/z440fan-bootstrap.XXXXXX)"
    SRC_DIR="$WORKDIR/hp-fan-control"
    log "cloning $REPO_URL"
    git clone --depth 1 "$REPO_URL" "$SRC_DIR" || die "git clone failed"
fi

cleanup() {
    if [[ $CLONED -eq 1 && -n "$WORKDIR" ]]; then
        rm -rf "$WORKDIR"
    fi
}
trap cleanup EXIT

SERVICE_SRC="$SRC_DIR/$SERVICE_NAME"
[[ -f "$SERVICE_SRC" ]] || die "missing $SERVICE_NAME in the source tree"

# The daemon refuses to touch hardware on a non-Z440 board unless given
# --force, and the unit does not pass --force. Warn early instead of letting
# the service fail to start.
DMI_PRODUCT="$(cat /sys/class/dmi/id/product_name 2>/dev/null || echo unknown)"
if [[ "${DMI_PRODUCT^^}" != *Z440* ]]; then
    echo "warning: DMI product name is '$DMI_PRODUCT', not an HP Z440." >&2
    echo "         the daemon will refuse to start on this board without --force." >&2
fi

# --- build -----------------------------------------------------------------

log "building release binary"
cd "$SRC_DIR"
cargo build --release
[[ -x "$SRC_DIR/target/release/$BIN_NAME" ]] ||
    die "build did not produce target/release/$BIN_NAME"

# --- install binary --------------------------------------------------------

log "installing binary to $BIN_DEST"
install -m 0755 "$SRC_DIR/target/release/$BIN_NAME" "$BIN_DEST"

# --- config ----------------------------------------------------------------

# Never overwrite an existing config. A missing file is fine: the binary falls
# back to built-in defaults (every fan on the CPU curve). We write a template
# only when there is nothing there, so the operator has a file to edit.
if [[ -f "$CONF_FILE" ]]; then
    log "config $CONF_FILE already exists — leaving it alone"
else
    log "writing default config to $CONF_FILE"
    mkdir -p "$CONF_DIR"
    cat > "$CONF_FILE" <<'EOF'
# HP Z440 fan control configuration
# Format: fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<temp_source>]
#   name: cpu, rear, front, mem0, mem1
#   mode: bios | manual | curve | off
#   min_rpm/max_rpm: operating range, set by `z440fan fan_scan`
#   temp_source (curve fans): cpu | gpu[:PCI[:LABEL]] | sysfs:PATH
#
# Default below: every fan follows the CPU temperature curve. To drive a fan
# from a GPU sensor instead, add a temp_source. Example for a box with two
# passively cooled MI50s, one fan per card:
#   fan_front: curve, 1604, 7326, gpu:0000:04:00.0
#   fan_rear:  curve, 643, 3683, gpu:0000:07:00.0
#
# EDIT THIS FILE, then reload the running daemon with: sudo z440fan reload
fan_cpu: curve, 0, 0
fan_rear: curve, 0, 0
fan_front: curve, 0, 0
fan_mem0: curve, 0, 0
fan_mem1: curve, 0, 0
EOF
    echo "    >> review $CONF_FILE before trusting the quiet end of the curve"
fi

# --- service ---------------------------------------------------------------

log "installing service to $SERVICE_DEST"
install -m 0644 "$SERVICE_SRC" "$SERVICE_DEST"

log "reloading systemd"
systemctl daemon-reload

log "enabling and starting $SERVICE_NAME"
systemctl enable "$SERVICE_NAME"
systemctl restart "$SERVICE_NAME"

# --- verify ----------------------------------------------------------------

sleep 2
if systemctl is-active --quiet "$SERVICE_NAME"; then
    log "$SERVICE_NAME is running"
    echo
    echo "First-run check — confirm the fans respond and each follows its source:"
    echo "  journalctl -u $SERVICE_NAME -n 20 --no-pager"
    echo "  sudo $BIN_NAME status"
    echo
    systemctl status "$SERVICE_NAME" --no-pager || true
else
    echo "warning: $SERVICE_NAME is not active. Check with:" >&2
    echo "  systemctl status $SERVICE_NAME" >&2
    echo "  journalctl -u $SERVICE_NAME -n 30 --no-pager" >&2
    exit 1
fi

echo
log "installation complete"
echo "  logs:    journalctl -u $SERVICE_NAME -f"
echo "  config:  $CONF_FILE"
echo "  reload:  sudo $BIN_NAME reload"
echo "  restore BIOS control: sudo $BIN_NAME auto"