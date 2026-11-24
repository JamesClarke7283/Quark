// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Build automation for Quark, run as `cargo xtask <command>`.

mod android_signing;
mod build;
mod icons;
mod presets;
mod theme;

use std::{env, path::Path, process::Command};

use anyhow::{Context, Result, bail};

const USAGE: &str = "\
Usage: cargo xtask <command>

Commands:
  before-build                      Build the frontend (run by `cargo tauri build`)
  android-signing <init|github|configure>
                                    Manage the Android release signing key
  icons                             Regenerate the Material Symbols subset font
                                    from src-ui/assets/icons.txt
  import-presets <path>             Regenerate the AI provider presets from an
                                    opencode checkout or models snapshot
  theme                             Regenerate src-ui/styles/tokens.css, the
                                    default colour tokens";

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next().as_deref(), args.next()) {
        (Some("before-build"), None, None) => build::before_build(root),
        (Some("android-signing"), Some("init"), None) => android_signing::initialize(root),
        (Some("android-signing"), Some("github"), None) => android_signing::configure_github(root),
        (Some("android-signing"), Some("configure"), None) => android_signing::configure(root),
        (Some("icons"), None, None) => icons::generate(root),
        (Some("import-presets"), Some(source), None) => presets::import(root, Path::new(source)),
        (Some("theme"), None, None) => theme::generate(root),
        _ => bail!("{USAGE}"),
    }
}

fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .with_context(|| format!("Could not run {program}"))?;
    check_status(&program, status)
}

fn check_status(program: &str, status: std::process::ExitStatus) -> Result<()> {
    anyhow::ensure!(status.success(), "{program} failed ({status})");
    Ok(())
}
