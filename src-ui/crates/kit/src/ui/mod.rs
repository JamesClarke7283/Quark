// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Quark's component library: Material Design 3 Expressive at IDE density.
//!
//! The visual side of most components lives in `src-ui/styles/components.css`
//! (`.btn`, `.icon-btn`, `.field`, `.menu` …); the components here add
//! behaviour and keep markup consistent. Colours always come from the theme
//! tokens — never write a colour literal in a view.

pub mod brand;
pub mod button;
pub mod color_picker;
pub mod controls;
pub mod dialog;
pub mod field;
pub mod icon;
pub mod list;
pub mod logo;
pub mod menu;
pub mod misc;
pub mod overlays;
pub mod splitter;
pub mod toast;
pub mod tooltip;
