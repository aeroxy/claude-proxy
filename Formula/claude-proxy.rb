class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.9.1"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.1/claude-proxy-macos-arm64.zip"
      sha256 "5a4dc57e09a764c11362b175a6b62022a4bfc07fbd04517cdb1eacaf3e632e4c"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.9.1/claude-proxy-linux-x86_64.zip"
      sha256 "16d5ff4a40fc9d546ebfd559c2fa2883d63dfce441bfaa2ff09d2364e3ff414a"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
