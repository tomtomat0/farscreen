#!/bin/sh
# Removes what install.sh put below ~/.local. The settings in ~/.config/Farscreen stay.
set -eu

if [ "$(id -u)" = 0 ]; then
  echo "Run this as the user who installed Farscreen, not as root." >&2
  exit 1
fi

bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
config="${XDG_CONFIG_HOME:-$HOME/.config}"

rm -f -- "$bin/farscreen" "$data/applications/app.farscreen.desktop" "$data/metainfo/app.farscreen.metainfo.xml"
for size in "$data"/icons/hicolor/*/apps; do
  rm -f -- "$size/app.farscreen.png"
done
for file in LICENSE THIRD_PARTY_NOTICES.md copyright; do
  rm -f -- "$data/doc/farscreen/$file"
done
rmdir -- "$data/doc/farscreen" 2>/dev/null || true

# "Start when I sign in" would look for a program that is gone. An entry of a package stays.
start="$config/autostart/app.farscreen.desktop"
if [ -f "$start" ] && grep -qF -- "$bin/farscreen" "$start"; then rm -f -- "$start"; fi

if [ -f "$data/icons/hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f "$data/icons/hicolor" 2>/dev/null || true
fi

rm -f -- "$data/farscreen/uninstall.sh"
rmdir -- "$data/farscreen" 2>/dev/null || true
printf 'Farscreen is removed. Your settings are still in %s; delete that folder if you do not want them.\n' "$config/Farscreen"
