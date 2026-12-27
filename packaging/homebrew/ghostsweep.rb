# Formula for a Homebrew tap (a repository named homebrew-tap).
# After each release: set version, and the sha256 of each archive
# (they are in SHA256SUMS of the release).
class Ghostsweep < Formula
  desc "Cleans up what dead AI coding-agent sessions leave running"
  homepage "https://github.com/m-kokhanskyi/ghostsweep"
  version "0.1.0"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/m-kokhanskyi/ghostsweep/releases/download/v#{version}/ghostsweep-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256"
    end
    on_intel do
      url "https://github.com/m-kokhanskyi/ghostsweep/releases/download/v#{version}/ghostsweep-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/m-kokhanskyi/ghostsweep/releases/download/v#{version}/ghostsweep-aarch64-unknown-linux-musl.tar.gz"
      sha256 "REPLACE_WITH_SHA256"
    end
    on_intel do
      url "https://github.com/m-kokhanskyi/ghostsweep/releases/download/v#{version}/ghostsweep-x86_64-unknown-linux-musl.tar.gz"
      sha256 "REPLACE_WITH_SHA256"
    end
  end

  def install
    bin.install "ghostsweep"
  end

  def caveats
    <<~EOS
      Check `ghostsweep status`, then start it:
        ghostsweep install    # turn cleaning on, a pass every 15 minutes
    EOS
  end

  test do
    assert_match "ghostsweep", shell_output("#{bin}/ghostsweep --version")
  end
end
