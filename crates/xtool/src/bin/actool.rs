//! actool, the asset-catalog compiler xtool implements, as a binary of its
//! own: `cargo install` puts it on `PATH`, answering as `xtool actool` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("actool").await
}
