//! cc, the C compiler a build script bakes into its `$CC`, as a binary of
//! its own: `cargo install` puts it on `PATH`, and it carries the Apple
//! defaults xcrun hands clang, so `$CC` builds for the SDK it is given.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("cc").await
}
