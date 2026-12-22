class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.9.2"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.2/claude-proxy-macos-arm64.zip"
      sha256 "906323140ae20fabdf17d5a30919c0c834a45cc294380f2e39519565fac63253"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.2/claude-proxy-linux-x86_64.zip"
      sha256 "c43c8921f01623ca3784769cb4537e00f3e0798be7b0ff3e07a54f4129856d32"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
