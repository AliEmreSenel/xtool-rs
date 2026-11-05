//! metallib, the Metal library linker xtool implements, as a binary of its
//! own: `cargo install` puts it on `PATH`, answering as `xtool metallib` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("metallib").await
}
