class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.10.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.10.0/claude-proxy-macos-arm64.zip"
      sha256 "52d61f4944d393fab5886520c4b7645f4c44f0cd5c4e25cafd04f1606965e34f"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.10.0/claude-proxy-linux-x86_64.zip"
      sha256 "de144824d047c1abcff1e7994e557562284f25d47f22e74c058cac55b1ff50b4"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
