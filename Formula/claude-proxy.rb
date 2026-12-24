class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.11.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.11.0/claude-proxy-macos-arm64.zip"
      sha256 "ad25e1af1700a5daa91b6c7e790dd77cd3d2e25e99d8dddfe7b05a4d963f9b68"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.11.0/claude-proxy-linux-x86_64.zip"
      sha256 "6c9df7b54b8ad2338894e56d10bd1f77e360f1c454c2fa9aa70aa4b910eee608"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
