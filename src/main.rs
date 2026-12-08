//! ccsm — browse, preview, trash and restore Claude Code sessions.
#![cfg_attr(feature = "standalone", windows_subsystem = "windows")]

mod app;
mod cli;
mod sessions;
mod view;
// Render host: the real terminal, or (feature `standalone`) a self-contained egui window.
#[cfg_attr(feature = "standalone", path = "standalone.rs")]
#[cfg_attr(not(feature = "standalone"), path = "terminal.rs")]
mod host;

fn main() -> anyhow::Result<std::process::ExitCode> {
    let root = sessions::claude_home();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli::run(&root, &args)? {
        return Ok(code);
    }
    host::run(app::Model::new(root))?;
    Ok(std::process::ExitCode::SUCCESS)
}
