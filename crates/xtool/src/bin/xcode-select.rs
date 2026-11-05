//! Per-user developer-directory selection, also available as xtool xcode-select.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("xcode-select").await
}
