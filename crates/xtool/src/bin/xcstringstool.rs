//! xcstringstool, the string-catalog compiler xtool implements, as a binary
//! of its own: `cargo install` puts it on `PATH`, answering as `xtool
//! xcstringstool` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("xcstringstool").await
}
