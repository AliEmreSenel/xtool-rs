//! The `xtool` binary: the whole CLI, which lives in the library where the
//! Xcode tools' own command code is. Invoked under a tool's own name — one of
//! the links `xtool install-links` puts on `PATH` beside it — it answers that
//! tool's command line, the way `xtool <name>` does. `xtool
//! __swift-plugin-server` - what the `swift-plugin-server` script in each
//! platform of xtool's SDK runs - is the compiler's plugin server for the
//! Apple macros xtool implements.

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // The compiler talks to its plugin server over stdin and stdout, so
    // nothing else may write there: no runtime, no logging.
    if args.get(1).map(String::as_str) == Some(xkit::macros::SERVER_COMMAND) {
        return Ok(xkit::macros::serve_stdio()?);
    }
    let invoked = args
        .first()
        .and_then(|arg| std::path::Path::new(arg).file_stem())
        .map(|name| name.to_string_lossy().into_owned());
    run(invoked)
}

#[tokio::main]
async fn run(invoked: Option<String>) -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match invoked.as_deref() {
        Some(name) if xtool::TOOLS.contains(&name) => xtool::run_as(name, &args[1..]).await,
        _ => xtool::run().await,
    }
}
