// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The inspector bridge: debugging Node and Bun by speaking their inspector
//! protocol directly, without a debug adapter in between.

pub(crate) mod client;
pub(crate) mod convert;
pub(crate) mod session;
