#!/bin/sh
# Installs the latest Sonde release for this machine:
#   curl -fsSL https://raw.githubusercontent.com/duozokker/sonde/main/install.sh | sh
# SONDE_INSTALL_DIR changes the target, default ~/.local/bin. Nothing else is touched.
set -eu

fail() { echo "error: $1" >&2; exit 1; }

main() {
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64 | Linux-amd64) name=sonde-x86_64-linux ;;
    Linux-aarch64 | Linux-arm64) name=sonde-aarch64-linux ;;
    Darwin-arm64) name=sonde-aarch64-macos ;;
    *) fail "no build for $(uname -s) $(uname -m). Build it: https://github.com/duozokker/sonde/blob/main/docs/install.md" ;;
  esac
  dir=${SONDE_INSTALL_DIR:-$HOME/.local/bin}
  url=https://github.com/duozokker/sonde/releases/latest/download/$name.tar.gz

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  echo "Downloading $name"
  curl -fsSL "$url" -o "$tmp/$name.tar.gz" || fail "could not download $url"
  curl -fsSL "$url.sha256" -o "$tmp/$name.tar.gz.sha256" || fail "could not download the checksum"
  (
    cd "$tmp"
    if command -v sha256sum >/dev/null; then sha256sum -c "$name.tar.gz.sha256"
    else shasum -a 256 -c "$name.tar.gz.sha256"; fi
  ) >/dev/null || fail "the checksum does not match, nothing was installed"
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"

  mkdir -p "$dir"
  # A rename replaces a binary that is running; writing into it would fail.
  cp "$tmp/$name/sonde" "$dir/.sonde.new"
  chmod 755 "$dir/.sonde.new"
  mv -f "$dir/.sonde.new" "$dir/sonde"
  echo "Installed $("$dir/sonde" --version) in $dir/sonde"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "Add it to your PATH: export PATH=\"$dir:\$PATH\"" ;;
  esac
}

main
