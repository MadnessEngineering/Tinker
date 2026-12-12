# Releasing Tinker

A release is a version tag. CI builds the downloads; the Homebrew cask points
at them.

## Steps

1. **Bump the version** in `Cargo.toml` (`version = "0.3.0"`), then run
   `cargo build` so `Cargo.lock` picks it up. Commit both and merge to `main`.
2. **Tag and push:**
   ```bash
   git tag v0.3.0
   git push origin v0.3.0
   ```
   The **Release** workflow (`.github/workflows/release.yml`) checks the tag
   matches `Cargo.toml`, builds `Tinker.app` on macOS (Apple Silicon) and
   `tinker.exe` on Windows, and publishes a GitHub release with
   `Tinker-0.3.0-darwin-arm64.zip` and `Tinker-0.3.0-windows-x64.zip`.
   About 15 minutes.
3. **Point the cask at it**, in the
   [homebrew-tap](https://github.com/MadnessEngineering/homebrew-tap) repo:
   ```bash
   scripts/bump-tinker.sh 0.3.0   # downloads the zip, writes version + sha256
   git commit -am "tinker 0.3.0" && git push
   ```
4. **Upgrade:** `brew update && brew upgrade --cask tinker`.

## Trying a build without releasing

Actions > Release > **Run workflow** builds both zips as workflow artifacts
and stops there (no tag, no release).

## Notes

- Versions follow semver loosely: bump the middle number for new features,
  the last for fixes.
- The macOS app is ad-hoc signed, not notarized (that needs a paid Apple
  Developer account). The cask strips the quarantine flag so it opens; a zip
  downloaded by hand from the releases page will need right-click > Open.
- If you already installed Tinker with `scripts/bundle-macos.sh --install`,
  the first `brew install --cask` needs `--force` to take over
  `/Applications/Tinker.app`.
