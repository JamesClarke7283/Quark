// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! End-to-end tests of `quark-git` against real repositories.
//!
//! Each test builds its own repositories in a temporary directory with the
//! `git` executable and then checks what this crate reads from, or does to,
//! them. Tests skip themselves when Git is not installed.

mod support;

mod branches;
mod commit;
mod diff;
mod formats;
mod history;
mod misc;
mod pending;
mod remote;
mod staging;
mod status;
