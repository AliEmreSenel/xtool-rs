//! Host OS metadata, also available as xtool sw_vers.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xtool::run_named("sw_vers").await
}
