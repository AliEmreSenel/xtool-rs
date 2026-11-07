//! The `xtool` binary: the whole CLI, which lives in the library where the
//! Xcode tools' own command code is. Invoked under a tool's own name — one of
//! the links `xtool install-links` puts on `PATH` beside it — it answers that
//! tool's command line, the way `xtool <name>` does.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let invoked = args
        .first()
        .and_then(|arg| std::path::Path::new(arg).file_stem())
        .map(|name| name.to_string_lossy().into_owned());
    match invoked.as_deref() {
        Some(name) if xtool::TOOLS.contains(&name) => xtool::run_as(name, &args[1..]).await,
        _ => xtool::run().await,
    }
}
