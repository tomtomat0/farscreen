#!/bin/sh
# Runs a command on a desktop of its own: an X server without a screen, a D-Bus session, and
# PipeWire with one output that nobody hears. Nothing of the real desktop is seen or heard, and
# everything ends with the command.
#
#   crates/engine/tests/desktop.sh cargo test -p farscreen-engine -- --ignored --test-threads 1
#
# Needs xvfb, dbus, pipewire, pipewire-pulse, wireplumber, pulseaudio-utils and ffmpeg.
set -eu

if [ -z "${FARSCREEN_TEST_DESKTOP:-}" ]; then
    FARSCREEN_TEST_DESKTOP=$(mktemp -d)
    export FARSCREEN_TEST_DESKTOP
    chmod 700 "$FARSCREEN_TEST_DESKTOP"
    # Without a login manager, the Bluetooth part of WirePlumber 0.4 ends it.
    mkdir -p "$FARSCREEN_TEST_DESKTOP/config/wireplumber/bluetooth.lua.d"
    echo "--" >"$FARSCREEN_TEST_DESKTOP/config/wireplumber/bluetooth.lua.d/90-enable-all.lua"
    status=0
    env -u WAYLAND_DISPLAY -u PULSE_SERVER -u PIPEWIRE_REMOTE \
        XDG_RUNTIME_DIR="$FARSCREEN_TEST_DESKTOP" XDG_SESSION_TYPE=x11 \
        dbus-run-session -- "$0" "$@" || status=$?
    rm -rf "$FARSCREEN_TEST_DESKTOP"
    exit "$status"
fi

# The settings of the user play no part, and nothing is written into them.
sound() {
    begin env XDG_CONFIG_HOME="$FARSCREEN_TEST_DESKTOP/config" \
        XDG_STATE_HOME="$FARSCREEN_TEST_DESKTOP/state" "$@"
}

children=
finish() {
    for child in $children; do
        kill "$child" 2>/dev/null || true
    done
    # Those that were killed may still write into the folder.
    wait 2>/dev/null || true
}
trap finish EXIT
trap 'exit 1' INT TERM

begin() {
    "$@" >>"$FARSCREEN_TEST_DESKTOP/log" 2>&1 &
    children="$! $children"
}

# Waits until a command works.
until_ready() {
    for _ in $(seq 100); do
        if "$@" >/dev/null 2>&1; then
            return
        fi
        sleep 0.1
    done
    echo "not ready: $*" >&2
    cat "$FARSCREEN_TEST_DESKTOP/log" >&2
    exit 1
}

# The server finds a free number and writes it down. It would begin anew after each last window.
Xvfb -displayfd 3 -noreset -screen 0 1920x1200x24 -nolisten tcp \
    3>"$FARSCREEN_TEST_DESKTOP/display" >>"$FARSCREEN_TEST_DESKTOP/log" 2>&1 &
children="$!"
until_ready grep -q . "$FARSCREEN_TEST_DESKTOP/display"
DISPLAY=":$(cat "$FARSCREEN_TEST_DESKTOP/display")"
export DISPLAY

sound pipewire
until_ready test -S "$FARSCREEN_TEST_DESKTOP/pipewire-0"
sound wireplumber
# Asking and starting both make this folder, and the server gives up when the other one was faster.
mkdir -m 700 "$FARSCREEN_TEST_DESKTOP/pulse"
sound pipewire-pulse
until_ready pactl info
pactl load-module module-null-sink sink_name=farscreen-test >/dev/null
until_ready pactl set-default-sink farscreen-test
until_ready sh -c 'pactl info | grep -q "Default Sink: farscreen-test"'

# The app sets the same for itself. With more heaps the C library keeps more memory now and then, which
# the tests that measure it would take for growth.
export MALLOC_ARENA_MAX=2

"$@"
