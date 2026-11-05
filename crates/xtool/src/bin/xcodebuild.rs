//! xcodebuild, the project builder xtool implements, as a binary of its own:
//! `cargo install` puts it on `PATH`, answering as `xtool xcodebuild` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("xcodebuild").await
}
