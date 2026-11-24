// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Workspace services for Quark: files, project detection, file watching, search and settings.

pub mod fs;
pub mod search;
pub mod store;
pub mod workspace;

mod natural;
mod rules;
mod util;

use quark_protocol::fs::AppInfo;

/// Facts about the running application for the interface.
/// `startup_path` is a folder or file given on the command line.
pub fn app_info(version: &str, startup_path: Option<String>) -> AppInfo {
    AppInfo {
        version: version.to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        home_dir: dirs::home_dir()
            .map(|home| util::path_string(&home))
            .unwrap_or_default(),
        desktop: !cfg!(any(target_os = "android", target_os = "ios")),
        startup_path,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn app_info_describes_this_build() {
        let info = super::app_info("1.2.3", Some("/tmp/project".into()));
        assert_eq!(info.version, "1.2.3");
        assert_eq!(info.os, std::env::consts::OS);
        assert!(info.desktop);
        assert_eq!(info.startup_path.as_deref(), Some("/tmp/project"));
    }
}
