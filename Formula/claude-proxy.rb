class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.6.3"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.6.3/claude-proxy-macos-arm64.zip"
      sha256 "6882b2aafe4e634a7e6d22c04ebf238ffd12ca9930bdb8be0c6a94875c27a97e"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.6.3/claude-proxy-linux-x86_64.zip"
      sha256 "3a35e8209494f62a342c4e8aeedfbfbdca8fdb357e341a24a9bd939a129fcc16"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
