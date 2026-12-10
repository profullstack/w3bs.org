#!/bin/sh
# Elements over AT-SPI, for real: the built binary reads and drives a GTK and a Qt application
# under Xvfb, with the accessibility-only backend. No desktop, GPU or window manager needed.
#
#   W3BS_DESKTOP_BIN=target/release/w3bs-desktop tests/rig/accessibility.sh
#   DOCKER=1 ... tests/rig/accessibility.sh          # in a throwaway ubuntu:24.04 container
#
# Needs xvfb, dbus, at-spi2-core, python3-gi, gir1.2-gtk-3.0, python3-pyqt6, xclip.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$(realpath "${W3BS_DESKTOP_BIN:-$HERE/../../target/release/w3bs-desktop}")
DEPS="xvfb dbus at-spi2-core python3-gi gir1.2-gtk-3.0 python3-pyqt6 xclip"
if [ "${DOCKER:-0}" = 1 ]; then
    exec docker run --rm --memory 2g -v "$HERE":/rig:ro -v "$BIN":/w3bs-desktop:ro ubuntu:24.04 sh -c \
        "apt-get -qq update >/dev/null && DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends $DEPS >/dev/null 2>&1 && W3BS_DESKTOP_BIN=/w3bs-desktop sh /rig/accessibility.sh"
fi
if [ -z "${IN_SESSION:-}" ]; then
    IN_SESSION=1 BIN=$BIN exec dbus-run-session -- xvfb-run -a -s "-screen 0 1280x900x24" sh "$0"
fi
# No GL in here, and say so before any toolkit asks.
export QT_QPA_PLATFORM=xcb LIBGL_ALWAYS_SOFTWARE=1 NO_AT_BRIDGE=0 QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1 W3BS_DESKTOP_NO_SYSTEMD=1
exec python3 "$HERE/accessibility/run.py" "$BIN" "$HERE/accessibility"
