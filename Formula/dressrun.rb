class Dressrun < Formula
  desc "See what an install script would do to your Mac, before it does it"
  homepage "https://github.com/junjunup/dressrun"
  version "0.1.0"
  license "MIT"

  depends_on :macos

  on_arm do
    url "https://github.com/junjunup/dressrun/releases/download/v0.1.0/dressrun-aarch64-apple-darwin.tar.gz"
    sha256 "3d0f7d2e4305d405a7296f080cf064287795af65ed006b9b249d9d7ac9b4d129"
  end
  on_intel do
    url "https://github.com/junjunup/dressrun/releases/download/v0.1.0/dressrun-x86_64-apple-darwin.tar.gz"
    sha256 "95b70c1ec96485d325a3a39634343c12a4314a304c66753a107d9ded4494ac64"
  end

  def install
    bin.install "dressrun"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/dressrun --version")
  end
end
