# Homebrew Cask template (auto-updated with real SHA-256 hashes by .github/workflows/release.yml)
# Users install via:
#   brew tap <owner>/tylos
#   brew install --cask tylos

cask "tylos" do
  arch arm: "arm64", intel: "x64"

  version "0.1.0"
  sha256 arm:   "REPLACE_ARM64_SHA256",
         intel: "REPLACE_X64_SHA256"

  url "https://github.com/ThanhLoc1964/Tylos/releases/download/v#{version}/Tylos-macos-#{arch}.dmg",
      verified: "github.com/ThanhLoc1964/Tylos/"
  name "Tylos"
  desc "Native Rust & GPUI code editor and multi-agent worktree orchestrator"
  homepage "https://tylos.locchomchia.io.vn"

  depends_on macos: ">= :monterey"

  app "Tylos.app"
  binary "#{appdir}/Tylos.app/Contents/MacOS/tylos-cli", target: "tylos"

  zap trash: [
    "~/Library/Application Support/Tylos",
    "~/Library/Caches/Tylos",
    "~/Library/Preferences/dev.tylos.desktop.plist",
  ]
end
