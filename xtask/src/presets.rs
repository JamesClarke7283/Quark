// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Regenerates `quark-ai/presets/providers.json` from opencode's model catalogue.

use std::path::Path;

use anyhow::Result;

pub fn import(_root: &Path, _source: &Path) -> Result<()> {
    anyhow::bail!("`cargo xtask import-presets` is not implemented yet")
}
