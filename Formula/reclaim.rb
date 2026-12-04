class Reclaim < Formula
  desc "Free disk space on a developer Mac, with real sizes for copy-on-write clones"
  homepage "https://github.com/gabrielkoerich/reclaim"
  version "0.0.0"
  license "MIT"

  depends_on :macos

  on_arm do
    url "URL_ARM"
    sha256 "SHA_ARM"
  end

  on_intel do
    url "URL_INTEL"
    sha256 "SHA_INTEL"
  end

  def install
    bin.install "reclaim"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/reclaim --version")
    assert_match "usage: reclaim", shell_output("#{bin}/reclaim --help")
  end
end
