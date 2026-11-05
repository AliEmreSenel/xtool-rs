//! xcrun, the tool launcher xtool implements, as a binary of its own:
//! `cargo install` puts it on `PATH`, answering as `xtool xcrun` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("xcrun").await
}
