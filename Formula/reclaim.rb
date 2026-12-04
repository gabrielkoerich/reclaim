class Reclaim < Formula
  desc "Free disk space on a developer Mac, with real sizes for copy-on-write clones"
  homepage "https://github.com/gabrielkoerich/reclaim"
  url "URL_CRATE"
  sha256 "SHA_CRATE"
  license "MIT"

  depends_on "rust" => :build
  depends_on :macos

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "usage: reclaim", shell_output("#{bin}/reclaim --help")
    assert_match "worktrees", shell_output("#{bin}/reclaim --list")
  end
end
