// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Regenerates the Material Symbols subset font used by the interface.

use std::path::Path;

use anyhow::Result;

pub fn generate(_root: &Path) -> Result<()> {
    anyhow::bail!("`cargo xtask icons` is not implemented yet")
}
