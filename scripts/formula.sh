#!/bin/sh
# Writes the Homebrew formula for a release. Usage: formula.sh VERSION SHA256SUMS > Formula/ontrial.rb
set -eu
sum() { awk -v file="ontrial-$1.tar.gz" '$2 == file { print $1; found = 1 } END { exit !found }' "$2"; }
arm=$(sum aarch64-apple-darwin "$2")
intel=$(sum x86_64-apple-darwin "$2")
base=https://github.com/junjunup/ontrial/releases/download/v$1
cat <<EOF
class Ontrial < Formula
  desc "See what an install script would do to your Mac, before it does it"
  homepage "https://github.com/junjunup/ontrial"
  version "$1"
  license "MIT"

  depends_on :macos

  on_arm do
    url "$base/ontrial-aarch64-apple-darwin.tar.gz"
    sha256 "$arm"
  end
  on_intel do
    url "$base/ontrial-x86_64-apple-darwin.tar.gz"
    sha256 "$intel"
  end

  def install
    bin.install "ontrial"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/ontrial --version")
  end
end
EOF
