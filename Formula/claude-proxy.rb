class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.12.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.12.0/claude-proxy-macos-arm64.zip"
      sha256 "2a202675a02b38e44606fd3a13b489b9591ae1c56355adfc00afd9a8df0f75b8"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.12.0/claude-proxy-linux-x86_64.zip"
      sha256 "d8e746414db500bc4875464f6199dddeb8151fc1758df15570341d04f9e9984d"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
