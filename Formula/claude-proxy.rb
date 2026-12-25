class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.12.1"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.12.1/claude-proxy-macos-arm64.zip"
      sha256 "6edf6747a6deec81fd1ac94cd1d9b0e0247e17a1961c3fdf333a7f1c2d4d2971"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.12.1/claude-proxy-linux-x86_64.zip"
      sha256 "89e15e9d47561f180d04c8224c40c1bb967c570fb19dfdf7b7878add2c796f9f"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
