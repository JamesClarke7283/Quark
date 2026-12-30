// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Child-process plumbing shared by Quark's backend crates.
//!
//! A desktop application does not live in the environment its user's shell
//! does. Launched from a dock or an application menu it gets a minimal `PATH`
//! that misses `~/.cargo/bin`, Homebrew, `nvm`, `pyenv` and friends; launched
//! from an AppImage it carries library paths that break every system program
//! it starts; on Windows each console child flashes a window. This crate hides
//! all of that:
//!
//! * [`find`] locates a tool the way the user's shell would.
//! * [`command`] (and [`tokio_command`] with the `tokio` feature) builds a
//!   child-process command with a repaired environment.
//! * [`child_env`] gives the same environment to code that spawns through
//!   another API, such as a pseudo-terminal.
//! * [`venv`] finds a project's Python environment and activates it.
//!
//! Every Quark crate that starts a process goes through these functions.

pub mod venv;

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

/// The environment children are started with, computed once.
struct Environment {
    /// Search path for tools, also exported to children as `PATH`.
    path: OsString,
    /// Complete variable set for children.
    vars: BTreeMap<OsString, OsString>,
}

static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();

fn environment() -> &'static Environment {
    ENVIRONMENT.get_or_init(Environment::detect)
}

/// Compute the child environment now instead of on first use.
///
/// On Unix this may start the user's login shell once to learn its `PATH`
/// (bounded by a short timeout), so call it from a background thread during
/// startup rather than from the UI thread.
pub fn init() {
    environment();
}

/// The `PATH` Quark uses to look up tools and exports to children.
pub fn path_var() -> OsString {
    environment().path.clone()
}

/// The complete, repaired environment for a child process.
pub fn child_env() -> Vec<(OsString, OsString)> {
    environment()
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Locate `program`.
///
/// A path with a directory component is checked as is; a bare name is
/// searched on [`path_var`], honouring `PATHEXT` on Windows.
pub fn find(program: impl AsRef<OsStr>) -> Option<PathBuf> {
    find_in(program, &[])
}

/// Like [`find`] but searches `extra_dirs` first (for example a project's
/// `node_modules/.bin` or `.venv/bin`).
pub fn find_in(program: impl AsRef<OsStr>, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
    let program = program.as_ref();
    if program.is_empty() {
        return None;
    }
    let as_path = Path::new(program);
    if as_path.components().count() > 1 {
        return which::which(as_path).ok();
    }
    let mut dirs: Vec<PathBuf> = extra_dirs.to_vec();
    dirs.extend(env::split_paths(&environment().path));
    let joined = env::join_paths(dirs).ok()?;
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    which::which_in(program, Some(joined), cwd).ok()
}

/// True when `program` can be found (see [`find`]).
pub fn exists(program: impl AsRef<OsStr>) -> bool {
    find(program).is_some()
}

/// A [`Command`] for `program` with Quark's child environment and, on
/// Windows, no console window.
///
/// `program` is resolved with [`find`] when possible so that tools outside
/// the process's own `PATH` still start.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let resolved = find(program)
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| program.to_owned());
    let mut command = Command::new(resolved);
    command.env_clear().envs(environment().vars.iter());
    hide_window(&mut command);
    command
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

/// The asynchronous twin of [`command`]. The child is killed when its handle
/// is dropped.
#[cfg(feature = "tokio")]
pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::from(command(program));
    command.kill_on_drop(true);
    command
}

/// The user's interactive shell and the arguments to start it with.
pub fn default_shell() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        for candidate in ["pwsh.exe", "powershell.exe"] {
            if let Some(path) = find(candidate) {
                return (path.to_string_lossy().into_owned(), vec!["-NoLogo".into()]);
            }
        }
        let comspec = env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
        (comspec, Vec::new())
    }
    #[cfg(not(windows))]
    {
        let shell = env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty() && Path::new(s).exists())
            .or_else(|| {
                ["/bin/bash", "/bin/zsh", "/bin/sh"]
                    .into_iter()
                    .find(|s| Path::new(s).exists())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "/bin/sh".into());
        // macOS terminals start login shells by convention; elsewhere an
        // interactive shell is what users expect.
        let args = if cfg!(target_os = "macos") {
            vec!["-l".into()]
        } else {
            Vec::new()
        };
        (shell, args)
    }
}

/// Wrap `line` so the user's shell runs it: pipes, globs and `&&` work.
/// Returns `(program, args)`.
pub fn shell_command(line: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        let comspec = env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
        (
            comspec,
            vec!["/d".into(), "/s".into(), "/c".into(), line.to_owned()],
        )
    }
    #[cfg(not(windows))]
    {
        let (shell, _) = default_shell();
        (shell, vec!["-c".into(), line.to_owned()])
    }
}

/// Split a command line into program and arguments the way a POSIX shell
/// would, without running a shell: quotes group, backslash escapes, no
/// expansion of any kind.
///
/// Returns an error for an unterminated quote or a trailing backslash.
pub fn split_command_line(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("unterminated single quote".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => current.push(c),
                            Some(c) => {
                                current.push('\\');
                                current.push(c);
                            }
                            None => return Err("unterminated double quote".into()),
                        },
                        Some(c) => current.push(c),
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            '\\' if !cfg!(windows) => {
                in_word = true;
                match chars.next() {
                    Some(c) => current.push(c),
                    None => return Err("trailing backslash".into()),
                }
            }
            c => {
                in_word = true;
                current.push(c);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// Stop the process `pid` and its descendants. Best effort: errors are
/// ignored because the process may already be gone.
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // Children first, so that a parent cannot respawn them.
        if let Ok(output) = command("pgrep")
            .args(["-P", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            for child in String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok())
            {
                if child != pid {
                    kill_tree(child);
                }
            }
        }
        let _ = command("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Environment {
    fn detect() -> Self {
        let mut vars: BTreeMap<OsString, OsString> = env::vars_os().collect();
        strip_bundle_paths(&mut vars);

        let mut dirs: Vec<PathBuf> = Vec::new();
        let push = |dir: PathBuf, dirs: &mut Vec<PathBuf>| {
            if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        };
        if let Some(shell_path) = login_shell_path() {
            for dir in env::split_paths(&shell_path) {
                push(dir, &mut dirs);
            }
        }
        if let Some(path) = vars.get(OsStr::new(PATH_KEY)) {
            for dir in env::split_paths(path) {
                push(dir, &mut dirs);
            }
        }
        for dir in well_known_dirs() {
            if dir.is_dir() {
                push(dir, &mut dirs);
            }
        }
        let path =
            env::join_paths(dirs).unwrap_or_else(|_| env::var_os(PATH_KEY).unwrap_or_default());
        vars.insert(PATH_KEY.into(), path.clone());
        Self { path, vars }
    }
}

#[cfg(windows)]
const PATH_KEY: &str = "Path";
#[cfg(not(windows))]
const PATH_KEY: &str = "PATH";

/// Directories developer tools commonly install into that a GUI session's
/// `PATH` often lacks.
fn well_known_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for rel in [
            ".cargo/bin",
            ".local/bin",
            ".bun/bin",
            ".deno/bin",
            ".volta/bin",
            ".rye/shims",
            ".pyenv/shims",
            ".asdf/shims",
            ".local/share/mise/shims",
            ".nix-profile/bin",
            ".dotnet/tools",
            "go/bin",
            "bin",
        ] {
            dirs.push(home.join(rel));
        }
        #[cfg(windows)]
        dirs.push(home.join("scoop").join("shims"));
    }
    #[cfg(not(windows))]
    for abs in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
        // Where Go's own installer puts the toolchain.
        "/usr/local/go/bin",
        "/home/linuxbrew/.linuxbrew/bin",
        "/snap/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ] {
        dirs.push(PathBuf::from(abs));
    }
    dirs
}

/// Bundles (AppImage, Snap, Flatpak-less tarballs) prepend their own library
/// and plugin directories to the environment. Those must not leak into the
/// user's compilers, interpreters and shells.
fn strip_bundle_paths(vars: &mut BTreeMap<OsString, OsString>) {
    let Some(appdir) = vars
        .get(OsStr::new("APPDIR"))
        .map(PathBuf::from)
        .filter(|dir| !dir.as_os_str().is_empty())
    else {
        return;
    };
    let keys: Vec<OsString> = vars.keys().cloned().collect();
    for key in keys {
        let value = vars[&key].clone();
        let entries: Vec<PathBuf> = env::split_paths(&value).collect();
        if !entries.iter().any(|entry| entry.starts_with(&appdir)) {
            continue;
        }
        let kept: Vec<PathBuf> = entries
            .into_iter()
            .filter(|entry| !entry.starts_with(&appdir))
            .collect();
        match env::join_paths(kept) {
            Ok(joined) if !joined.is_empty() => {
                vars.insert(key, joined);
            }
            _ => {
                vars.remove(&key);
            }
        }
    }
    for key in [
        "APPDIR",
        "APPIMAGE",
        "ARGV0",
        "OWD",
        "APPIMAGE_EXTRACT_AND_RUN",
    ] {
        vars.remove(OsStr::new(key));
    }
}

/// Ask the user's login shell for its `PATH`.
///
/// Skipped on Windows (the registry `PATH` is already complete) and when
/// Quark was started from a terminal, whose environment is the shell's.
#[cfg(windows)]
fn login_shell_path() -> Option<OsString> {
    None
}

#[cfg(not(windows))]
fn login_shell_path() -> Option<OsString> {
    use std::io::{IsTerminal, Read};

    if env::var_os("QUARK_NO_SHELL_ENV").is_some() || std::io::stdin().is_terminal() {
        return None;
    }
    let shell = env::var("SHELL").ok().filter(|s| Path::new(s).exists())?;
    const START: &str = "__QUARK_ENV_START__";
    const END: &str = "__QUARK_ENV_END__";
    let script = format!("echo {START}; env; echo {END}");
    let mut child = Command::new(&shell)
        .args(["-l", "-i", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    let out = match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(out) => out,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    let _ = child.wait();
    let body = out.split(START).nth(1)?.split(END).next()?;
    body.lines()
        .find_map(|line| line.strip_prefix("PATH="))
        .filter(|path| !path.is_empty())
        .map(OsString::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_split_like_a_shell() {
        assert_eq!(
            split_command_line(r#"cargo run --bin "my app" -- 'a b' c\ d"#).unwrap(),
            if cfg!(windows) {
                vec!["cargo", "run", "--bin", "my app", "--", "a b", r"c\", "d"]
            } else {
                vec!["cargo", "run", "--bin", "my app", "--", "a b", "c d"]
            }
        );
        assert_eq!(split_command_line("  ").unwrap(), Vec::<String>::new());
        assert_eq!(split_command_line(r#"a "" b"#).unwrap(), vec!["a", "", "b"]);
        assert!(split_command_line("echo 'oops").is_err());
        assert!(split_command_line("echo \"oops").is_err());
    }

    #[test]
    fn bundle_paths_are_removed_from_the_child_environment() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let mut vars: BTreeMap<OsString, OsString> = BTreeMap::new();
        vars.insert("APPDIR".into(), "/tmp/.mount_quark".into());
        vars.insert("APPIMAGE".into(), "/home/u/Quark.AppImage".into());
        vars.insert(
            "LD_LIBRARY_PATH".into(),
            format!("/tmp/.mount_quark/usr/lib{sep}/opt/lib").into(),
        );
        vars.insert(
            "GTK_PATH".into(),
            "/tmp/.mount_quark/usr/lib/gtk-3.0".into(),
        );
        vars.insert("HOME".into(), "/home/u".into());
        strip_bundle_paths(&mut vars);
        assert_eq!(
            vars.get(OsStr::new("LD_LIBRARY_PATH")),
            Some(&OsString::from("/opt/lib"))
        );
        assert!(!vars.contains_key(OsStr::new("GTK_PATH")));
        assert!(!vars.contains_key(OsStr::new("APPDIR")));
        assert!(!vars.contains_key(OsStr::new("APPIMAGE")));
        assert_eq!(
            vars.get(OsStr::new("HOME")),
            Some(&OsString::from("/home/u"))
        );
    }

    #[test]
    fn tools_are_found_in_extra_directories_first() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) {
            "quark-test-tool.cmd"
        } else {
            "quark-test-tool"
        };
        let tool = dir.path().join(name);
        std::fs::write(
            &tool,
            if cfg!(windows) {
                "@echo off\r\n"
            } else {
                "#!/bin/sh\n"
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(find("quark-test-tool").is_none());
        let found = find_in("quark-test-tool", &[dir.path().to_path_buf()]).unwrap();
        assert_eq!(found.file_stem(), tool.file_stem());
        assert!(find("").is_none());
    }

    #[test]
    fn the_child_environment_has_a_path() {
        let env = child_env();
        assert!(env.iter().any(|(k, v)| k == PATH_KEY && !v.is_empty()));
        assert_eq!(path_var(), environment().path);
    }

    #[cfg(unix)]
    #[test]
    fn commands_run_with_the_repaired_environment() {
        let output = command("sh")
            .args(["-c", "printf %s \"$PATH\""])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            path_var().to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[test]
    fn shell_commands_go_through_the_users_shell() {
        let (program, args) = shell_command("echo a && echo b");
        let output = command(program).args(args).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "a\nb\n");
    }
}
