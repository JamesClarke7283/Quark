// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Writes the default colour tokens into the interface's stylesheet.
//!
//! The interface computes its colours at run time from the user's accent
//! (see the `quark-theme` crate). So that the very first frame — before the
//! WebAssembly module has started — is already coloured, and so that Tailwind
//! knows which colour utilities exist, the default theme is also written to
//! `src-ui/styles/tokens.css`. A test in `quark-theme` fails when that file
//! is stale.

use std::{fs, path::Path};

use anyhow::{Context, Result};

const OUTPUT: &str = "src-ui/styles/tokens.css";

pub fn generate(root: &Path) -> Result<()> {
    let output = root.join(OUTPUT);
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let css = quark_theme::default_css();
    fs::write(&output, &css).with_context(|| format!("Could not write {OUTPUT}"))?;
    println!("{OUTPUT}: {} tokens", css.matches("--color-").count() / 2);
    Ok(())
}
