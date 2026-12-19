class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.9.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.0/claude-proxy-macos-arm64.zip"
      sha256 "9208e53e401bf3ef0e1117b84fa8df120c07d5580351ac21e85bfa815c819f9b"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.0/claude-proxy-linux-x86_64.zip"
      sha256 "f963355f49a5f96e1848795891c8f5c344671252df1629d1c9062bf8956e784a"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
