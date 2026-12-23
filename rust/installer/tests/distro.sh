#!/bin/sh
# Does install.sh of the repository bring a working Farscreen onto this distribution? For a throwaway
# container, as root (see the job "distributions" in .github/workflows/release-rust.yml):
#
#   distro.sh <folder of the repository> <folder for the picture and the log>
#
# FARSCREEN_REPO_URL names a server that holds the packages the way GitHub does, and CURL_CA_BUNDLE
# its certificate. Programs that only the test needs are installed first and apart, so that they
# cannot stand in for a dependency that the package forgot to name. A font is among them: every
# desktop has one, and without it the panel shows no text.
set -eu

repo=$1
out=$2
mkdir -p "$out"
chmod 777 "$out"

step() { printf '\n=== %s\n' "$*"; }
fail() {
  printf 'FAILED: %s\n' "$*" >&2
  [ ! -f "$out/farscreen.log" ] || tail -n 60 "$out/farscreen.log" >&2
  exit 1
}

# shellcheck source=/dev/null
. /etc/os-release
step "$PRETTY_NAME"

if command -v apt-get >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -q
  apt-get install -qy --no-install-recommends curl ca-certificates procps xvfb dbus imagemagick \
    fonts-dejavu-core >/dev/null
elif command -v dnf >/dev/null; then
  dnf install -qy /usr/bin/Xvfb /usr/bin/dbus-run-session /usr/bin/import /usr/bin/pgrep \
    /usr/bin/su /usr/bin/awk /usr/sbin/useradd dejavu-sans-fonts
elif command -v zypper >/dev/null; then
  zypper --non-interactive --quiet refresh
  zypper --non-interactive --quiet install --no-recommends curl gawk util-linux shadow procps \
    xorg-x11-server-Xvfb dbus-1-daemon ImageMagick dejavu-fonts
elif command -v pacman >/dev/null; then
  # The .tar.gz names what it needs and leaves installing it to the user.
  pacman -Syu --noconfirm --quiet --needed curl procps-ng xorg-server-xvfb dbus imagemagick ttf-dejavu \
    gtk3 webkit2gtk-4.1 libpulse gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly \
    gst-libav gst-plugin-pipewire ffmpeg >/dev/null
else
  fail 'no package manager that this script knows'
fi
useradd -m tester
mkdir -p /tmp/.X11-unix
chmod 1777 /tmp/.X11-unix

# As a normal user where nothing needs root, as a person would.
as_tester() {
  su tester -s /bin/sh -c "export FARSCREEN_REPO_URL='$FARSCREEN_REPO_URL' CURL_CA_BUNDLE='$CURL_CA_BUNDLE' PATH=\"\$HOME/.local/bin:\$PATH\"; $1"
}
if command -v pacman >/dev/null; then
  setup() { as_tester "sh -s -- $* < '$repo/install.sh'"; }
  home=$(getent passwd tester | cut -d : -f 6)
  places="$home/.local"
else
  setup() { sh -s -- "$@" <"$repo/install.sh"; }
  places='/usr/bin /usr/share/applications /usr/share/icons /usr/share/metainfo'
fi

step 'Install, with the command of the README'
setup
# Running it again is how a person updates.
step 'Install once more over it'
setup

step 'Start'
cat >/tmp/session.sh <<'S'
Xvfb :77 -screen 0 1280x1000x24 -noreset >/dev/null 2>&1 &
x=$!
export DISPLAY=:77
for _ in $(seq 50); do [ -S /tmp/.X11-unix/X77 ] && break; sleep 0.1; done
dbus-run-session -- farscreen
code=$?
kill "$x"
exit "$code"
S
as_tester 'sh /tmp/session.sh' >"$out/farscreen.log" 2>&1 &
run=$!
ok=
for _ in $(seq 60); do
  if curl -fsS --max-time 2 http://127.0.0.1:4747/api/info; then
    ok=1
    break
  fi
  kill -0 "$run" 2>/dev/null || break
  sleep 1
done
[ -n "$ok" ] || fail 'Farscreen did not answer'
echo

# There is no tray here, so the panel opens by itself. Its page needs WebKitGTK, which the package
# loads only then: a dependency that is missing would show here.
ok=
for _ in $(seq 40); do
  if pgrep -f WebKitWebProcess >/dev/null; then
    ok=1
    break
  fi
  sleep 1
done
sleep 5
as_tester "DISPLAY=:77 import -window root '$out/panel.png'" || fail 'no picture was taken'
[ -n "$ok" ] || fail 'the panel did not open'
# A page that stayed empty has a handful of colours; text and icons bring hundreds.
colours=$(identify -format '%k' "$out/panel.png")
echo "::group::The panel, $colours colours (base64 of the PNG)"
base64 "$out/panel.png"
echo '::endgroup::'
[ "$colours" -ge 150 ] || fail "the panel looks empty: $colours colours"

step 'End'
kill "$(pgrep -x farscreen)"
code=0
wait "$run" || code=$?
[ "$code" = 0 ] || fail "ended with $code"

step 'Remove'
setup --uninstall
# shellcheck disable=SC2086 # several folders
left=$(find $places -name '*farscreen*' 2>/dev/null || true)
[ -z "$left" ] || fail "left behind: $left"

step 'What Farscreen wrote'
cat "$out/farscreen.log"
cp "$(getent passwd tester | cut -d : -f 6)/.config/Farscreen/logs/farscreen.log" "$out/program.log" 2>/dev/null || true
cat "$out/program.log" 2>/dev/null || true
step "$PRETTY_NAME: passed"
