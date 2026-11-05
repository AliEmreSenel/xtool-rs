//! The `xtool` binary: the whole CLI, which lives in the library where the
//! Xcode tools' own binaries — `xcodebuild`, `actool`, `xcrun`, the rest of
//! `src/bin` — reach the same command code.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run().await
}
