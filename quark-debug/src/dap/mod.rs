// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Debug Adapter Protocol client: wire format, connection, translation
//! of adapter messages, and the session built on them.

pub(crate) mod client;
pub(crate) mod codec;
pub(crate) mod convert;
pub(crate) mod session;
