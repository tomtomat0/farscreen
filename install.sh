#!/bin/sh
# Installs or updates Farscreen on Linux from the latest release on GitHub:
#
#   curl -fsSL https://raw.githubusercontent.com/tomtomat0/farscreen/main/install.sh | sh
#
# It takes the .deb where apt is, the .rpm where dnf or zypper is, and otherwise the .tar.gz, which
# goes below ~/.local and needs no root. Every download is checked against the SHA-512 of the
# release. A copy that is there already is updated the way it was installed. Options, after "sh -s --"
# when piped:
#
#   --user            install below ~/.local, also where apt, dnf or zypper is
#   --version X.Y.Z   install this version instead of the latest one, also over a newer one
#   --uninstall       remove Farscreen; settings stay in ~/.config/Farscreen
#   --dry-run         download and check, then only show what would be run

set -eu

REPO=${FARSCREEN_REPO_URL:-https://github.com/tomtomat0/farscreen}
WORK=

say() { printf '%s\n' "$*"; }
fail() {
  printf 'Farscreen: %s\n' "$*" >&2
  exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }

usage() {
  say 'Usage: install.sh [--user] [--version X.Y.Z] [--uninstall] [--dry-run]'
}

# wget follows a redirect to http without a word (--https-only is only for whole sites), so this
# follows them itself.
fetch_with_wget() { # url file
  at=$1
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    case $at in https://*) ;; *) return 1 ;; esac
    if LC_ALL=C wget -nv -S --max-redirect=0 --tries=3 -O "$2" "$at" 2>"$WORK/answer"; then
      return 0
    fi
    at=$(sed -n 's/^[[:space:]][[:space:]]*[Ll]ocation:[[:space:]]*//p' "$WORK/answer" | tail -n 1 | tr -d '\r')
  done
  return 1
}

fetch() { # url file
  if has curl; then
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 2 -o "$2" "$1"
  elif has wget; then
    fetch_with_wget "$1" "$2"
  else
    fail 'curl or wget is needed.'
  fi
}

run() {
  say "+ $*"
  [ "$DRY" = 1 ] || "$@"
}

as_root() {
  if [ "$(id -u)" = 0 ]; then
    run "$@"
  elif has sudo; then
    run sudo "$@"
  elif has doas; then
    run doas "$@"
  else
    fail 'root is needed for the package, and neither sudo nor doas is here. Try --user.'
  fi
}

deb_is_here() {
  # The state "installed" only: a removed package can still be known to dpkg.
  has dpkg-query && dpkg-query -W -f '${db:Status-Status}' farscreen 2>/dev/null | grep -qx installed
}
rpm_is_here() {
  # Where rpm is only a tool, as on Debian, asking it would make a database in the home folder.
  if has dnf || has zypper; then has rpm && rpm -q farscreen >/dev/null 2>&1; else return 1; fi
}

# What --user and the .tar.gz leave below ~/.local.
own_copy() { printf '%s' "${XDG_DATA_HOME:-$HOME/.local/share}/farscreen/uninstall.sh"; }

# Whether some copy runs, whoever started it.
is_running() {
  for file in /proc/[0-9]*/comm; do
    { read -r name <"$file"; } 2>/dev/null || continue
    [ "$name" != farscreen ] || return 0
  done
  return 1
}

# deb, rpm or tar: what this system installs.
kind() {
  # On an image-based system (Silverblue, Bazzite) packages do not go in this way.
  if [ "$USER_ONLY" = 1 ] || [ -e /run/ostree-booted ]; then
    echo tar
  # A package beside this copy would change nothing: the menu and the PATH find ~/.local first.
  elif [ -f "$(own_copy)" ] && ! deb_is_here && ! rpm_is_here; then
    echo tar
  elif has apt-get && has dpkg; then
    echo deb
  elif has dnf || has zypper; then
    echo rpm
  else
    echo tar
  fi
}

# The SHA-512 of file $2 in the manifest $1, as hex.
expected_hash() {
  awk -v want="$2" '
    { gsub(/["\047\r]/, "") }
    $1 == "-" && $2 == "url:" { here = ($3 == want) }
    here && $1 == "sha512:" { print $2; exit }
  ' "$1" | base64 -d 2>/dev/null | od -An -v -tx1 | tr -d ' \n'
}

uninstall() {
  removed=0
  if deb_is_here; then
    as_root apt-get remove -y farscreen
    removed=1
  elif rpm_is_here; then
    if has dnf; then as_root dnf remove -y farscreen; else as_root zypper --non-interactive remove farscreen; fi
    removed=1
  fi
  own=$(own_copy)
  if [ -f "$own" ]; then
    run sh "$own"
    removed=1
  fi
  [ "$removed" = 1 ] || fail 'it is not installed.'
}

install() {
  [ "$(uname -s)" = Linux ] || fail 'this script is for Linux. For Windows see the releases page.'
  case $(uname -m) in
    x86_64 | amd64) ;;
    *) fail "there is no version for $(uname -m) yet, only for x86_64." ;;
  esac
  for tool in awk base64 od sha512sum mktemp; do
    has "$tool" || fail "$tool is needed."
  done

  if [ -n "$VERSION" ]; then
    from=$REPO/releases/download/v$VERSION
  else
    from=$REPO/releases/latest/download
  fi
  WORK=$(mktemp -d)
  trap 'rm -rf -- "$WORK"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM HUP

  fetch "$from/latest-linux.yml" "$WORK/latest-linux.yml" ||
    fail "no Linux version was found at $REPO/releases, or GitHub cannot be reached."
  found=$(sed -n 's/^version:[[:space:]]*//p' "$WORK/latest-linux.yml" | head -n 1 | tr -d "\"'\r")
  # It becomes part of a file name and an address.
  case $found in
    '' | *[!0-9A-Za-z.-]*) fail 'the release information cannot be read.' ;;
  esac
  [ -z "$VERSION" ] || [ "$VERSION" = "$found" ] || fail "the release names version $found, not $VERSION."

  how=$(kind)
  case $how in
    deb) file=farscreen_${found}_amd64.deb ;;
    rpm) file=farscreen-$found-1.x86_64.rpm ;;
    tar) file=farscreen-$found-linux-x86_64.tar.gz ;;
  esac
  want=$(expected_hash "$WORK/latest-linux.yml" "$file")
  [ "${#want}" = 128 ] || fail "the release has no checksum for $file."

  say "Downloading Farscreen $found ($file)"
  # From the version's own address: "latest" can move on between two downloads.
  fetch "$REPO/releases/download/v$found/$file" "$WORK/$file" || fail "$file could not be downloaded."
  got=$(sha512sum "$WORK/$file" | cut -d ' ' -f 1)
  [ "$got" = "$want" ] || fail "$file is damaged: its checksum is wrong. Nothing was installed."

  case $how in
    deb)
      # apt reads the file as its own user.
      chmod 755 "$WORK"
      chmod 644 "$WORK/$file"
      # A broken source of another program must not stop this.
      as_root apt-get update || say 'apt could not refresh all its lists; going on.'
      # Whoever names a version may want an older one; apt and zypper then need a word more.
      as_root apt-get install -y ${VERSION:+--allow-downgrades} "$WORK/$file"
      ;;
    rpm)
      # The package has no signature; its checksum was compared above. This must hold for that file
      # only: --nogpgcheck would also take unsigned dependencies from the network.
      if has dnf; then
        as_root dnf install -y --setopt=localpkg_gpgcheck=0 "$WORK/$file"
      else
        as_root zypper --non-interactive install --allow-unsigned-rpm ${VERSION:+--oldpackage} "$WORK/$file"
      fi
      ;;
    tar)
      mkdir "$WORK/files"
      tar -xzf "$WORK/$file" -C "$WORK/files" --no-same-owner
      set -- "$WORK"/files/*/install.sh
      [ -f "$1" ] || fail "$file has no install.sh."
      run sh "$1"
      ;;
  esac
  if [ "$DRY" = 1 ]; then
    say 'Nothing was installed (--dry-run).'
  elif [ "$how" != tar ]; then
    say "Farscreen $found is installed. Start it from the list of programs, or with: farscreen"
    if is_running; then
      say 'Farscreen is running, and stays the old version until you quit it (in the menu of its icon) and start it again.'
    fi
    own=$(own_copy)
    if [ -f "$own" ]; then
      say 'There is a second copy below ~/.local, and it is the one that your menu starts. To remove it:'
      say "  sh \"$own\""
    fi
  fi
}

# In a function, so that a download that breaks off runs nothing.
main() {
  USER_ONLY=0
  DRY=0
  VERSION=
  REMOVE=0
  while [ $# -gt 0 ]; do
    case $1 in
      --user) USER_ONLY=1 ;;
      --dry-run) DRY=1 ;;
      --uninstall) REMOVE=1 ;;
      --version)
        [ $# -ge 2 ] || fail '--version needs a version, such as 0.2.0.'
        VERSION=${2#v}
        case $VERSION in '' | *[!0-9A-Za-z.-]*) fail "\"$2\" is not a version." ;; esac
        shift
        ;;
      -h | --help)
        usage
        return
        ;;
      *)
        usage >&2
        fail "unknown option $1"
        ;;
    esac
    shift
  done
  if [ "$REMOVE" = 1 ]; then uninstall; else install; fi
}

main "$@"
