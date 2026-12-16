class Reclaim < Formula
  desc "Free disk space on a developer machine, with real sizes for copy-on-write clones"
  homepage "https://github.com/gabrielkoerich/reclaim"
  version "0.0.0"
  license "MIT"

  on_macos do
    on_arm do
      url "URL_MAC_ARM"
      sha256 "SHA_MAC_ARM"
    end

    on_intel do
      url "URL_MAC_INTEL"
      sha256 "SHA_MAC_INTEL"
    end
  end

  on_linux do
    on_arm do
      url "URL_LINUX_ARM"
      sha256 "SHA_LINUX_ARM"
    end

    on_intel do
      url "URL_LINUX_INTEL"
      sha256 "SHA_LINUX_INTEL"
    end
  end

  def install
    bin.install "reclaim"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/reclaim --version")
    assert_match "usage: reclaim", shell_output("#{bin}/reclaim --help")
  end
end
