class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.8.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.8.0/claude-proxy-macos-arm64.zip"
      sha256 "5affea86a92c294908040ce82d9bd42eb6410f53cea1f5ef9c3424849f40934e"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.8.0/claude-proxy-linux-x86_64.zip"
      sha256 "997bb21165d91ef08a73a22df6f756a8cd0832cbefa8c6e9d74f626c45ddd6f6"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
