#!/bin/sh
# Installs the latest dressrun release to ~/.local/bin, or to $DRESSRUN_DIR.
# That is all it does. It does not touch your .zshrc.
set -eu

repo=junjunup/dressrun
dir=${DRESSRUN_DIR:-$HOME/.local/bin}

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=aarch64-apple-darwin ;;
  Darwin-x86_64) target=x86_64-apple-darwin ;;
  *) echo "dressrun only works on macOS. For Linux there is https://github.com/binpash/try" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
file=dressrun-$target.tar.gz
base=https://github.com/$repo/releases/latest/download
curl -fsSL -o "$tmp/$file" "$base/$file"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"
cd "$tmp"
grep " $file\$" SHA256SUMS | shasum -a 256 -c - >/dev/null || { echo "checksum mismatch, not installing" >&2; exit 1; }
tar -xzf "$file"
mkdir -p "$dir"
install -m 755 dressrun "$dir/dressrun"
echo "installed $("$dir/dressrun" --version) to $dir"
case ":$PATH:" in *":$dir:"*) ;; *) echo "add $dir to your PATH to use it" ;; esac
