class ClaudeProxy < Formula
  desc "Local HTTPS MITM proxy, API translator, and aggregator for Claude, Gemini, and OpenAI clients"
  homepage "https://github.com/aeroxy/claude-proxy"
  version "1.6.2"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.6.2/claude-proxy-macos-arm64.zip"
      sha256 "1edb3bc9c318de4d56ef4ac1d29c973241184d9d1c4b8dd01b6058379c87017e"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/aeroxy/claude-proxy/releases/download/1.6.2/claude-proxy-linux-x86_64.zip"
      sha256 "a5a54cb7f434c64fe8db38f02524d55d9e57346bc8dbab5ca1ea07a8d594294c"
    end
  end

  def install
    bin.install "claude-proxy"
  end

  test do
    assert_match "claude-proxy #{version}", shell_output("#{bin}/claude-proxy --version")
  end
end
