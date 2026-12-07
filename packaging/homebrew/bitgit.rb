# frozen_string_literal: true

# Copy of Formula/bitgit.rb in the tap gq-guo/homebrew-tap
# (brew install gq-guo/tap/bitgit). For each release vX.Y.Z:
#   1. push the tag vX.Y.Z to https://github.com/gq-guo/bitgit
#   2. curl -fsSL https://github.com/gq-guo/bitgit/archive/refs/tags/vX.Y.Z.tar.gz | shasum -a 256
#   3. set url to that tag and sha256 to that checksum, here and in the tap
class Bitgit < Formula
  desc "Git workspaces for many concurrent coding agents"
  homepage "https://github.com/gq-guo/bitgit"
  url "https://github.com/gq-guo/bitgit/archive/refs/tags/v0.0.1.tar.gz"
  sha256 "4cec2ee6b153276a94cf2dbd30330481d005e13a6b899b9d80ce2d4508070c4d"
  license "MIT"
  head "https://github.com/gq-guo/bitgit.git", branch: "main"

  depends_on "rust" => :build

  def install
    # The source archive has no .git; this is what `bitgit --version` shows.
    ENV["BITGIT_BUILD_COMMIT"] = "v#{version}" unless build.head?
    system "cargo", "install", *std_cargo_args
    pkgshare.install "skills", "README.md", "README.zh-CN.md"
  end

  def caveats
    <<~EOS
      To let Claude Code agents use bitgit, link its skill:
        mkdir -p ~/.claude/skills
        ln -sfn #{opt_pkgshare}/skills/bitgit ~/.claude/skills/bitgit
    EOS
  end

  test do
    assert_match "bitgit #{version}", shell_output("#{bin}/bitgit --version")
  end
end
