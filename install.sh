#!/bin/sh
# DownVid CLI installer for Linux.
#
#   curl -fsSL https://raw.githubusercontent.com/reinanbr/downvid_cli/main/install.sh | sh
#
# Downloads the latest release for this machine (x86_64 or aarch64), checks
# its SHA-256 against the release's SHA256SUMS.txt and installs `downvid` in
# ~/.local/bin. Environment variables:
#   DOWNVID_INSTALL_DIR  install folder (default: ~/.local/bin)
#   DOWNVID_VERSION      a release tag such as v0.1.0 (default: the latest)
#   DOWNVID_DOWNLOAD_URL folder with the release files (mirrors, tests)
set -eu

REPO="reinanbr/downvid_cli"
DIR="${DOWNVID_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${DOWNVID_VERSION:-latest}"

say() { printf '%s\n' "$*"; }
fail() { printf 'downvid installer: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Linux" ] || fail "this installer is for Linux; on Windows use install.ps1 (see the README)"

case "$(uname -m)" in
  x86_64 | amd64) ARCH="x86_64" ;;
  aarch64 | arm64) ARCH="aarch64" ;;
  *) fail "no prebuilt binary for $(uname -m); build from source: cargo install --git https://github.com/$REPO" ;;
esac

if command -v curl > /dev/null 2>&1; then
  fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget > /dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
else
  fail "curl or wget is required"
fi

if [ -n "${DOWNVID_DOWNLOAD_URL:-}" ]; then
  BASE="${DOWNVID_DOWNLOAD_URL%/}"
elif [ "$VERSION" = "latest" ]; then
  BASE="https://github.com/$REPO/releases/latest/download"
else
  BASE="https://github.com/$REPO/releases/download/$VERSION"
fi
ASSET="downvid-linux-$ARCH.tar.gz"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT INT TERM

say "Downloading $ASSET ($VERSION)…"
fetch "$BASE/$ASSET" "$TMP/$ASSET" || fail "download failed: $BASE/$ASSET"

if fetch "$BASE/SHA256SUMS.txt" "$TMP/SHA256SUMS.txt" 2> /dev/null; then
  if command -v sha256sum > /dev/null 2>&1; then
    (cd "$TMP" && grep " $ASSET\$" SHA256SUMS.txt | sha256sum -c - > /dev/null) \
      || fail "checksum mismatch for $ASSET"
    say "Checksum OK."
  fi
fi

tar -xzf "$TMP/$ASSET" -C "$TMP"
mkdir -p "$DIR"
# Replace atomically, so a running downvid is never half-written.
cp "$TMP/downvid-linux-$ARCH/downvid" "$DIR/.downvid.new"
chmod 755 "$DIR/.downvid.new"
mv -f "$DIR/.downvid.new" "$DIR/downvid"

say "Installed: $("$DIR/downvid" --version) → $DIR/downvid"
case ":$PATH:" in
  *":$DIR:"*) say "Try it: downvid https://music.youtube.com/watch?v=dyVCd0MkCcw" ;;
  *)
    say ""
    say "$DIR is not on your PATH. Add it, then open a new terminal:"
    say "  echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile"
    ;;
esac
