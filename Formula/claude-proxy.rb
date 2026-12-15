class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.7.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.7.0/claude-proxy-macos-arm64.zip"
      sha256 "09c439bc6185ff1767df1d2b5a63051ca9c874dc666de8026d6c8db19357a37f"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.7.0/claude-proxy-linux-x86_64.zip"
      sha256 "85e51c572a9f56ea455452901d3b79ad222c4781b161dca4ba5d71a4189c8bd4"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
