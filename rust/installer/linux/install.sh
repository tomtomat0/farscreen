#!/bin/sh
# Installs Farscreen for the user who runs this, below ~/.local. Needs no root and changes nothing
# outside the home folder. Running it again, or the one of a newer version, replaces the program
# and keeps the settings.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

if [ "$(id -u)" = 0 ]; then
  echo "Run this as yourself, not as root: it installs into your own home folder." >&2
  echo "For all users of this computer there are the .deb and .rpm packages." >&2
  exit 1
fi
if [ "$(uname -m)" != x86_64 ]; then
  echo "This Farscreen is for x86_64 processors; this computer is $(uname -m)." >&2
  exit 1
fi

bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"

# Copies next to the target and renames, so that a running Farscreen is not disturbed.
put() { # mode source target
  mkdir -p "$(dirname -- "$3")"
  cp -- "$2" "$3.new"
  chmod "$1" "$3.new"
  mv -f -- "$3.new" "$3"
}

put 755 "$here/bin/farscreen" "$bin/farscreen"
(cd "$here/share" && find icons metainfo doc -type f) | while IFS= read -r file; do
  put 644 "$here/share/$file" "$data/$file"
done
put 755 "$here/uninstall.sh" "$data/farscreen/uninstall.sh"

# ~/.local/bin is not in the PATH of every desktop, so the menu entry names the program in full.
# In Exec a path is quoted, with \ before " ` $ \, and that \ is doubled as in every string there.
string=$(printf '%s' "$bin/farscreen" | sed 's/\\/\\\\/g')
quoted=$(printf '%s' "$bin/farscreen" | sed 's/[\\"`$]/\\\\&/g; s/%/%%/g; s/\\\\\\/\\\\\\\\/g')
entry="$data/applications/app.farscreen.desktop"
mkdir -p "$data/applications"
while IFS= read -r line; do
  case $line in
    Exec=*) printf 'Exec="%s"%s\n' "$quoted" "${line#Exec=farscreen}" ;;
    TryExec=*) printf 'TryExec=%s\n' "$string" ;;
    *) printf '%s\n' "$line" ;;
  esac
done < "$here/share/applications/app.farscreen.desktop" > "$entry.new"
mv -f -- "$entry.new" "$entry"

# An icon cache that is there already has to learn of the new icons. Where there is none, none is
# made: it would hide the icons that other programs add later.
if [ -f "$data/icons/hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f "$data/icons/hicolor" 2>/dev/null || true
fi

printf 'Farscreen is installed: open it from your applications, or run %s\n' "$bin/farscreen"
printf 'To remove it: sh "%s"\n' "$data/farscreen/uninstall.sh"

# The packages bring what Farscreen needs with them; here it can only be named.
missing=$(ldd "$bin/farscreen" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p' | sort -u)
if [ -n "$missing" ]; then
  echo
  echo "These libraries are missing, and Farscreen does not start without them:"
  printf '%s\n' "$missing" | sed 's/^/  /'
fi
absent=
if command -v gst-inspect-1.0 >/dev/null 2>&1; then
  for element in videoconvert h264parse pipewiresrc; do
    gst-inspect-1.0 "$element" >/dev/null 2>&1 || absent="$absent $element"
  done
  if ! gst-inspect-1.0 x264enc >/dev/null 2>&1 && ! gst-inspect-1.0 openh264enc >/dev/null 2>&1; then absent="$absent x264enc-or-openh264enc"; fi
  if [ -n "$absent" ]; then
    echo
    echo "GStreamer has no$absent. Without them Farscreen cannot send a screen on every computer."
  fi
fi
command -v ffmpeg >/dev/null 2>&1 || { echo; echo "ffmpeg was not found. Farscreen needs it for files that a device cannot play itself."; }
if [ -n "$missing$absent" ]; then
  echo
  echo "Debian, Ubuntu:  sudo apt install @DEBIAN@"
  echo "Fedora:          sudo dnf install @FEDORA@"
fi
