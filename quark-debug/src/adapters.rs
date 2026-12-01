// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The debuggers Quark can drive: what they are called, where they live on
//! this machine, whether they are usable, and which one suits a program.
//!
//! Nothing here is required at build time. Every tool is looked up when it is
//! needed, and a missing tool yields a message that says how to install it.

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use quark_protocol::debug::DebugAdapterInfo;

/// How long a tool may take to answer a `--version`-style question.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// The oldest GDB whose built-in Debug Adapter Protocol server is complete
/// enough to drive (it first appeared in GDB 14).
pub(crate) const MIN_GDB_MAJOR: u32 = 14;

/// The oldest Delve that can be told to connect to its client
/// (`--client-addr`), which is how Quark reaches it.
pub(crate) const MIN_DELVE: (u32, u32, u32) = (1, 7, 3);

/// A debugger back end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AdapterKind {
    /// GDB's built-in Debug Adapter Protocol server.
    Gdb,
    /// LLVM's `lldb-dap` (formerly `lldb-vscode`).
    LldbDap,
    /// The adapter of the CodeLLDB extension.
    CodeLldb,
    /// Microsoft's debugger for Python.
    Debugpy,
    /// Delve, the debugger for Go.
    Delve,
    /// Node.js through its V8 inspector.
    Node,
    /// Bun through its WebKit inspector.
    Bun,
}

impl AdapterKind {
    /// Every adapter, in the order they are listed to the user.
    pub(crate) const ALL: [AdapterKind; 7] = [
        AdapterKind::Gdb,
        AdapterKind::LldbDap,
        AdapterKind::CodeLldb,
        AdapterKind::Debugpy,
        AdapterKind::Delve,
        AdapterKind::Node,
        AdapterKind::Bun,
    ];

    /// The identifier used in `DebugSpec::adapter`.
    pub(crate) fn id(self) -> &'static str {
        match self {
            AdapterKind::Gdb => "gdb",
            AdapterKind::LldbDap => "lldb-dap",
            AdapterKind::CodeLldb => "codelldb",
            AdapterKind::Debugpy => "debugpy",
            AdapterKind::Delve => "delve",
            AdapterKind::Node => "node",
            AdapterKind::Bun => "bun",
        }
    }

    /// The adapter with identifier `id`, ignoring case and surrounding space.
    pub(crate) fn from_id(id: &str) -> Option<AdapterKind> {
        let id = id.trim().to_ascii_lowercase();
        AdapterKind::ALL.into_iter().find(|kind| kind.id() == id)
    }

    /// The name shown to the user.
    pub(crate) fn name(self) -> &'static str {
        match self {
            AdapterKind::Gdb => "GDB",
            AdapterKind::LldbDap => "LLDB",
            AdapterKind::CodeLldb => "CodeLLDB",
            AdapterKind::Debugpy => "debugpy",
            AdapterKind::Delve => "Delve",
            AdapterKind::Node => "Node.js",
            AdapterKind::Bun => "Bun",
        }
    }

    /// What the adapter debugs, for display.
    pub(crate) fn languages(self) -> &'static str {
        match self {
            AdapterKind::Gdb | AdapterKind::CodeLldb => "Rust, C, C++",
            AdapterKind::LldbDap => "Rust, C, C++, Swift",
            AdapterKind::Debugpy => "Python",
            AdapterKind::Delve => "Go",
            AdapterKind::Node => "JavaScript, TypeScript",
            AdapterKind::Bun => "JavaScript, TypeScript, JSX",
        }
    }

    /// True for the adapters that debug compiled programs.
    pub(crate) fn is_native(self) -> bool {
        matches!(
            self,
            AdapterKind::Gdb | AdapterKind::LldbDap | AdapterKind::CodeLldb
        )
    }

    /// True for the runtimes debugged through their own inspector rather than
    /// through a Debug Adapter Protocol server.
    pub(crate) fn is_inspector(self) -> bool {
        matches!(self, AdapterKind::Node | AdapterKind::Bun)
    }

    /// How to get the adapter, in one or two sentences.
    pub(crate) fn install_hint(self) -> &'static str {
        match self {
            AdapterKind::Gdb => {
                if cfg!(target_os = "macos") {
                    "Install GDB 14 or newer with `brew install gdb` (Intel Macs only), or use LLDB instead: `xcode-select --install`."
                } else if cfg!(windows) {
                    "Install GDB 14 or newer with MSYS2 (`pacman -S mingw-w64-ucrt-x86_64-gdb`) and add it to PATH, or use CodeLLDB."
                } else {
                    "Install GDB 14 or newer with your package manager, for example `sudo apt install gdb`, `sudo dnf install gdb` or `sudo pacman -S gdb`."
                }
            }
            AdapterKind::LldbDap => {
                if cfg!(target_os = "macos") {
                    "Install the Xcode command line tools (`xcode-select --install`) or LLVM (`brew install llvm`); both include `lldb-dap`."
                } else if cfg!(windows) {
                    "Install LLVM from https://releases.llvm.org (it includes `lldb-dap`) and add its `bin` directory to PATH."
                } else {
                    "Install LLDB 18 or newer with your package manager, for example `sudo apt install lldb`, `sudo dnf install lldb` or `sudo pacman -S lldb`."
                }
            }
            AdapterKind::CodeLldb => {
                "Install the CodeLLDB extension (vadimcn.vscode-lldb) in VS Code, VSCodium, Cursor or Windsurf, or put its `codelldb` adapter on PATH."
            }
            AdapterKind::Debugpy => {
                "Run `python -m pip install debugpy` in the project's Python environment."
            }
            AdapterKind::Delve => {
                "Install Delve with `go install github.com/go-delve/delve/cmd/dlv@latest`. It needs Go itself, from https://go.dev/dl."
            }
            AdapterKind::Node => {
                "Install Node.js from https://nodejs.org or with your package manager."
            }
            AdapterKind::Bun => "Install Bun from https://bun.sh.",
        }
    }
}

/// What kind of program a path names, judged by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramKind {
    /// A Python script.
    Python,
    /// A Go source file, or the directory of a Go package.
    Go,
    /// A script for a JavaScript runtime.
    Script {
        /// Needs type annotations removed before it runs.
        typescript: bool,
        /// Contains JSX, which Node cannot run at all.
        jsx: bool,
    },
    /// Anything else: an executable for a native debugger.
    Native,
}

/// Classify `program` by its extension. (A Go package is a directory, which
/// has none: see [`is_go_package`].)
pub(crate) fn program_kind(program: &str) -> ProgramKind {
    let extension = Path::new(program)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "py" | "pyw" => ProgramKind::Python,
        "go" => ProgramKind::Go,
        "js" | "mjs" | "cjs" => ProgramKind::Script {
            typescript: false,
            jsx: false,
        },
        "ts" | "mts" | "cts" => ProgramKind::Script {
            typescript: true,
            jsx: false,
        },
        "jsx" => ProgramKind::Script {
            typescript: false,
            jsx: true,
        },
        "tsx" => ProgramKind::Script {
            typescript: true,
            jsx: true,
        },
        _ => ProgramKind::Native,
    }
}

/// The native debuggers in the order they are preferred on this platform.
///
/// LLDB is the system debugger on macOS, where GDB barely works any more; on
/// Windows the LLDB family understands both PDB and DWARF; everywhere else
/// GDB is what distributions ship.
pub(crate) fn native_preference() -> [AdapterKind; 3] {
    if cfg!(any(target_os = "macos", target_os = "ios", windows)) {
        [
            AdapterKind::CodeLldb,
            AdapterKind::LldbDap,
            AdapterKind::Gdb,
        ]
    } else {
        [
            AdapterKind::Gdb,
            AdapterKind::CodeLldb,
            AdapterKind::LldbDap,
        ]
    }
}

/// Pick the adapter for a program when the user did not name one.
///
/// `available` says whether an adapter is installed. When nothing suitable is
/// installed the first choice is returned anyway, so that the session can
/// fail with advice on installing it.
pub(crate) fn choose_adapter(
    program: ProgramKind,
    bun_project: bool,
    available: &dyn Fn(AdapterKind) -> bool,
) -> AdapterKind {
    match program {
        ProgramKind::Python => AdapterKind::Debugpy,
        ProgramKind::Go => AdapterKind::Delve,
        ProgramKind::Script { .. } => {
            if bun_project || (available(AdapterKind::Bun) && !available(AdapterKind::Node)) {
                AdapterKind::Bun
            } else {
                AdapterKind::Node
            }
        }
        ProgramKind::Native => {
            let preference = native_preference();
            preference
                .into_iter()
                .find(|kind| available(*kind))
                .unwrap_or(preference[0])
        }
    }
}

/// True when `program` belongs to a project managed with Bun: a Bun lock file
/// or `bunfig.toml` sits next to it or in a directory above it, up to the
/// workspace root.
pub(crate) fn is_bun_project(workspace_root: Option<&Path>, program: &Path) -> bool {
    const MARKERS: [&str; 3] = ["bun.lock", "bun.lockb", "bunfig.toml"];
    let has_marker = |dir: &Path| MARKERS.iter().any(|marker| dir.join(marker).is_file());
    if workspace_root.is_some_and(has_marker) {
        return true;
    }
    let mut dir = program.parent();
    // Without a workspace only the script's own directory counts; with one,
    // every directory between the script and the root does.
    let mut budget = if workspace_root.is_some() { 32 } else { 1 };
    while let Some(current) = dir {
        if budget == 0 || current.as_os_str().is_empty() {
            break;
        }
        if has_marker(current) {
            return true;
        }
        if workspace_root.is_some_and(|root| root == current) {
            break;
        }
        budget -= 1;
        dir = current.parent();
    }
    false
}

/// True when `dir` is a directory with Go sources in it: a package that
/// Delve can build and debug.
pub(crate) fn is_go_package(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().take(4096).any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|ext| ext == "go") && path.is_file()
        })
    })
}

/// True when `program` is most likely built from Rust: Cargo builds it, or a
/// `Cargo.toml` sits in the workspace or above the executable (Cargo puts
/// executables in `target/<profile>/` below the manifest).
pub(crate) fn is_rust_program(
    cargo_artifact: bool,
    pre_command: Option<&str>,
    workspace_root: Option<&Path>,
    program: &Path,
) -> bool {
    if cargo_artifact {
        return true;
    }
    if pre_command.is_some_and(|command| {
        Path::new(command)
            .file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo"))
    }) {
        return true;
    }
    if workspace_root.is_some_and(|root| root.join("Cargo.toml").is_file()) {
        return true;
    }
    program
        .ancestors()
        .skip(1)
        .take(6)
        .any(|dir| !dir.as_os_str().is_empty() && dir.join("Cargo.toml").is_file())
}

/// Locate GDB.
pub(crate) fn find_gdb() -> Option<PathBuf> {
    quark_proc::find("gdb")
}

/// Locate `rust-gdb`, the wrapper that loads the Rust pretty-printers of the
/// active toolchain. It is a shell script, so it is not used on Windows.
pub(crate) fn find_rust_gdb() -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    quark_proc::find("rust-gdb")
}

/// Locate `lldb-dap`, under any of the names distributions give it.
pub(crate) fn find_lldb_dap() -> Option<PathBuf> {
    for name in ["lldb-dap", "lldb-vscode"] {
        if let Some(path) = quark_proc::find(name) {
            return Some(path);
        }
    }
    // Debian and Ubuntu install versioned binaries only.
    for version in (14..=30).rev() {
        for stem in ["lldb-dap", "lldb-vscode"] {
            if let Some(path) = quark_proc::find(format!("{stem}-{version}")) {
                return Some(path);
            }
        }
    }
    let fixed: &[&str] = if cfg!(target_os = "macos") {
        // Homebrew's LLVM is keg-only: it is installed but not on PATH.
        &[
            "/opt/homebrew/opt/llvm/bin/lldb-dap",
            "/usr/local/opt/llvm/bin/lldb-dap",
        ]
    } else if cfg!(windows) {
        &[
            r"C:\Program Files\LLVM\bin\lldb-dap.exe",
            r"C:\Program Files (x86)\LLVM\bin\lldb-dap.exe",
        ]
    } else {
        &[]
    };
    if let Some(path) = fixed.iter().map(PathBuf::from).find(|path| path.is_file()) {
        return Some(path);
    }
    xcode_tool("lldb-dap")
}

/// Ask Xcode where one of its bundled tools is; they are not on PATH.
#[cfg(target_os = "macos")]
fn xcode_tool(name: &str) -> Option<PathBuf> {
    let mut command = quark_proc::command("xcrun");
    command.args(["--find", name]);
    let output = run_capture(command, PROBE_TIMEOUT)?;
    if !output.success {
        return None;
    }
    let path = PathBuf::from(output.stdout.trim());
    path.is_file().then_some(path)
}

#[cfg(not(target_os = "macos"))]
fn xcode_tool(_name: &str) -> Option<PathBuf> {
    None
}

/// Locate the CodeLLDB adapter: on PATH, or inside the extension directory of
/// an editor that has the CodeLLDB extension installed.
pub(crate) fn find_codelldb() -> Option<PathBuf> {
    quark_proc::find("codelldb")
        .or_else(|| dirs::home_dir().and_then(|home| find_codelldb_in(&home)))
}

/// Search the editor extension directories below `home` for CodeLLDB and
/// return the adapter of the newest version found.
pub(crate) fn find_codelldb_in(home: &Path) -> Option<PathBuf> {
    const EDITORS: [&str; 6] = [
        ".vscode",
        ".vscode-oss",
        ".vscode-insiders",
        ".cursor",
        ".windsurf",
        ".vscode-server",
    ];
    const PREFIX: &str = "vadimcn.vscode-lldb-";
    let binary = if cfg!(windows) {
        "codelldb.exe"
    } else {
        "codelldb"
    };
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    for editor in EDITORS {
        let Ok(entries) = std::fs::read_dir(home.join(editor).join("extensions")) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(version) = name.strip_prefix(PREFIX) else {
                continue;
            };
            let adapter = entry.path().join("adapter").join(binary);
            if !adapter.is_file() {
                continue;
            }
            let version = leading_version(version);
            if best.as_ref().is_none_or(|(found, _)| version > *found) {
                best = Some((version, adapter));
            }
        }
    }
    best.map(|(_, adapter)| adapter)
}

/// The numeric components at the start of a version string:
/// `1.11.4-linux-x64` gives `[1, 11, 4]`.
fn leading_version(text: &str) -> Vec<u32> {
    let mut parts = Vec::new();
    for piece in text.split('.') {
        let digits: String = piece.chars().take_while(char::is_ascii_digit).collect();
        match digits.parse::<u32>() {
            Ok(number) => parts.push(number),
            Err(_) => break,
        }
        if digits.len() != piece.len() {
            break;
        }
    }
    parts
}

/// Locate the Python interpreter to debug with: the workspace's, or the first
/// of `python3` and `python` on PATH.
pub(crate) fn find_python(python: Option<&Path>) -> Option<PathBuf> {
    match python {
        Some(path) => quark_proc::find(path),
        None => quark_proc::find("python3").or_else(|| quark_proc::find("python")),
    }
}

/// Where `go install` puts programs, most specific first: `GOBIN`, the
/// `bin` of every `GOPATH` entry, and `~/go/bin`, which is where they land
/// when neither is set. None of these has to be on PATH.
pub(crate) fn go_bin_dirs(
    gobin: Option<&std::ffi::OsStr>,
    gopath: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(gobin) = gobin.filter(|value| !value.is_empty()) {
        dirs.push(PathBuf::from(gobin));
    }
    if let Some(gopath) = gopath.filter(|value| !value.is_empty()) {
        dirs.extend(
            std::env::split_paths(gopath)
                .filter(|entry| !entry.as_os_str().is_empty())
                .map(|entry| entry.join("bin")),
        );
    }
    if let Some(home) = home {
        dirs.push(home.join("go").join("bin"));
    }
    dirs
}

/// Locate Delve: on PATH, or where `go install` put it.
pub(crate) fn find_dlv() -> Option<PathBuf> {
    quark_proc::find("dlv").or_else(|| {
        let name = if cfg!(windows) { "dlv.exe" } else { "dlv" };
        go_bin_dirs(
            std::env::var_os("GOBIN").as_deref(),
            std::env::var_os("GOPATH").as_deref(),
            dirs::home_dir().as_deref(),
        )
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
    })
}

/// The version in what `dlv version` prints (`Version: 1.25.2`).
pub(crate) fn parse_delve_version(text: &str) -> Option<(u32, u32, u32)> {
    let version = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Version:"))?;
    parse_runtime_version(version)
}

/// What to tell the user about a Delve of version `numbers` that is too old
/// to be driven, or `None` when it will do.
pub(crate) fn delve_too_old(dlv: &Path, numbers: (u32, u32, u32)) -> Option<String> {
    if numbers >= MIN_DELVE {
        return None;
    }
    let (major, minor, patch) = numbers;
    let (need_major, need_minor, need_patch) = MIN_DELVE;
    Some(format!(
        "Delve {major}.{minor}.{patch} at {} is too old: Quark needs Delve \
         {need_major}.{need_minor}.{need_patch} or newer. Update it with `go install \
         github.com/go-delve/delve/cmd/dlv@latest`.",
        dlv.display()
    ))
}

/// Ask Delve for its version.
pub(crate) fn delve_version(dlv: &Path) -> Option<(u32, u32, u32)> {
    let mut command = quark_proc::command(dlv);
    command.arg("version");
    let output = run_capture(command, PROBE_TIMEOUT)?;
    parse_delve_version(&output.stdout)
}

/// Locate Node.js.
pub(crate) fn find_node() -> Option<PathBuf> {
    quark_proc::find("node")
}

/// Locate Bun.
pub(crate) fn find_bun() -> Option<PathBuf> {
    quark_proc::find("bun")
}

/// The output of a short-lived helper process.
#[derive(Debug, Clone, Default)]
pub(crate) struct Captured {
    /// Whether it exited with status zero.
    pub(crate) success: bool,
    /// Standard output, decoded leniently.
    pub(crate) stdout: String,
    /// Standard error, decoded leniently.
    pub(crate) stderr: String,
}

/// Run `command` to completion and capture what it prints.
///
/// Blocks for at most `timeout` (plus a moment to collect the output); a tool
/// that hangs is killed and reported as `None`, as is one that cannot start.
pub(crate) fn run_capture(mut command: Command, timeout: Duration) -> Option<Captured> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    // The pipes are drained on their own threads so that a chatty tool cannot
    // block on a full pipe, and so that a grandchild holding a pipe open
    // cannot make this function hang.
    let (out_tx, out_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = out_tx.send(bytes);
    });
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        let _ = err_tx.send(bytes);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(4));
    };
    let grace = Duration::from_millis(500);
    let stdout = out_rx.recv_timeout(grace).unwrap_or_default();
    let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
    Some(Captured {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// The `(major, minor)` version in the first line `gdb --version` prints.
///
/// Distributions decorate the line (`GNU gdb (Ubuntu 15.0.50.20240403-0ubuntu1)
/// 15.0.50.20240403-git`, `GNU gdb (Fedora Linux) 15.2-4.fc41`); the version
/// proper is always the last word.
pub(crate) fn parse_gdb_version(first_line: &str) -> Option<(u32, u32)> {
    let word = first_line.split_whitespace().last()?;
    let mut numbers = word.split(|c: char| !c.is_ascii_digit());
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// Ask GDB for its version.
pub(crate) fn gdb_version(gdb: &Path) -> Option<(u32, u32)> {
    let mut command = quark_proc::command(gdb);
    command.arg("--version");
    let output = run_capture(command, PROBE_TIMEOUT)?;
    parse_gdb_version(output.stdout.lines().next()?)
}

/// The version of debugpy importable by `python`, or why it cannot be used.
pub(crate) fn debugpy_version(python: &Path) -> Result<String, String> {
    let mut command = quark_proc::command(python);
    command.args(["-c", "import debugpy; print(debugpy.__version__)"]);
    match run_capture(command, PROBE_TIMEOUT) {
        Some(output) if output.success => Ok(output.stdout.trim().to_owned()),
        Some(output)
            if output.stderr.contains("No module named") || output.stderr.trim().is_empty() =>
        {
            Err(format!(
                "debugpy is not installed for {}. Run `{} -m pip install debugpy`.",
                python.display(),
                python.display()
            ))
        }
        // Installed, but broken: Python's own explanation helps more than
        // advice to install it again.
        Some(output) => Err(format!(
            "debugpy could not be loaded by {}: {}. Reinstalling it may help: `{} -m pip install --force-reinstall debugpy`.",
            python.display(),
            crate::util::last_nonblank_line(&output.stderr),
            python.display()
        )),
        None => Err(format!(
            "{} could not be started to check for debugpy.",
            python.display()
        )),
    }
}

/// The three numbers of a runtime's `--version` output (`v22.18.0`, `1.2.3`).
pub(crate) fn parse_runtime_version(text: &str) -> Option<(u32, u32, u32)> {
    let word = text.split_whitespace().next()?;
    let mut numbers = word
        .trim_start_matches(['v', 'V'])
        .split(|c: char| !c.is_ascii_digit());
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let patch = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// Ask Node.js or Bun for its version.
pub(crate) fn runtime_version(runtime: &Path) -> Option<(u32, u32, u32)> {
    let mut command = quark_proc::command(runtime);
    command.arg("--version");
    let output = run_capture(command, PROBE_TIMEOUT)?;
    parse_runtime_version(&output.stdout)
}

/// Whether this Node.js runs TypeScript files directly. Type stripping is on
/// by default from 22.18 on the 22 line and from 23.6 on.
pub(crate) fn node_runs_typescript(version: (u32, u32, u32)) -> bool {
    match version {
        (major, ..) if major >= 24 => true,
        (23, minor, _) => minor >= 6,
        (22, minor, _) => minor >= 18,
        _ => false,
    }
}

/// The sysroot of the Rust toolchain active in `cwd`, where the debugger
/// pretty-printers for the standard library are.
pub(crate) fn rust_sysroot(cwd: Option<&Path>) -> Option<PathBuf> {
    let mut command = quark_proc::command("rustc");
    command.args(["--print", "sysroot"]);
    if let Some(cwd) = cwd.filter(|dir| dir.is_dir()) {
        command.current_dir(cwd);
    }
    let output = run_capture(command, PROBE_TIMEOUT)?;
    if !output.success {
        return None;
    }
    let sysroot = PathBuf::from(output.stdout.trim());
    sysroot.is_dir().then_some(sysroot)
}

/// Describe every adapter Quark knows: whether it can be used right now, and
/// where it is or how to get it.
///
/// Runs a handful of quick `--version` probes side by side; meant to be
/// called off the UI thread.
pub(crate) fn adapter_infos(python: Option<&Path>) -> Vec<DebugAdapterInfo> {
    thread::scope(|scope| {
        let handles: Vec<_> = AdapterKind::ALL
            .into_iter()
            .map(|kind| scope.spawn(move || adapter_info(kind, python)))
            .collect();
        handles
            .into_iter()
            .zip(AdapterKind::ALL)
            .map(|(handle, kind)| {
                handle.join().unwrap_or_else(|_| DebugAdapterInfo {
                    id: kind.id().to_owned(),
                    name: kind.name().to_owned(),
                    languages: kind.languages().to_owned(),
                    available: false,
                    detail: kind.install_hint().to_owned(),
                })
            })
            .collect()
    })
}

fn adapter_info(kind: AdapterKind, python: Option<&Path>) -> DebugAdapterInfo {
    let (available, detail) = match locate(kind, python) {
        Ok(found) => (true, found.describe()),
        Err(reason) => (false, reason),
    };
    DebugAdapterInfo {
        id: kind.id().to_owned(),
        name: kind.name().to_owned(),
        languages: kind.languages().to_owned(),
        available,
        detail,
    }
}

/// An adapter that was found and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Located {
    /// The executable to start: the adapter itself, the Python interpreter
    /// for debugpy, the runtime for Node and Bun.
    pub(crate) program: PathBuf,
    /// The version it reported, when it was asked.
    pub(crate) version: Option<String>,
    /// That version as numbers, for the runtimes whose abilities depend on
    /// it.
    pub(crate) numbers: Option<(u32, u32, u32)>,
}

impl Located {
    fn describe(&self) -> String {
        match &self.version {
            Some(version) => format!("{} ({version})", self.program.display()),
            None => self.program.display().to_string(),
        }
    }
}

/// Find `kind` on this machine and make sure it is usable. The error says
/// what is wrong and what to install.
pub(crate) fn locate(kind: AdapterKind, python: Option<&Path>) -> Result<Located, String> {
    let missing = |what: &str| format!("{what} {}", kind.install_hint());
    match kind {
        AdapterKind::Gdb => {
            let program = find_gdb().ok_or_else(|| missing("GDB is not installed."))?;
            match gdb_version(&program) {
                Some((major, minor)) if major >= MIN_GDB_MAJOR => Ok(Located {
                    program,
                    version: Some(format!("GDB {major}.{minor}")),
                    numbers: Some((major, minor, 0)),
                }),
                Some((major, minor)) => Err(format!(
                    "GDB {major}.{minor} at {} is too old: its debug adapter mode needs GDB {MIN_GDB_MAJOR} or newer. {}",
                    program.display(),
                    kind.install_hint()
                )),
                None => Err(format!(
                    "{} did not report a version, so it cannot be used. {}",
                    program.display(),
                    kind.install_hint()
                )),
            }
        }
        AdapterKind::LldbDap => find_lldb_dap()
            .map(|program| Located {
                program,
                version: None,
                numbers: None,
            })
            .ok_or_else(|| missing("`lldb-dap` is not installed.")),
        AdapterKind::CodeLldb => find_codelldb()
            .map(|program| Located {
                program,
                version: None,
                numbers: None,
            })
            .ok_or_else(|| missing("CodeLLDB is not installed.")),
        AdapterKind::Debugpy => {
            let program = find_python(python).ok_or_else(|| match python {
                Some(path) => format!(
                    "The Python interpreter {} does not exist. Choose another interpreter for this workspace.",
                    path.display()
                ),
                None => "Python is not installed, or not on PATH. Install Python 3 from https://www.python.org or with your package manager.".to_owned(),
            })?;
            let version = debugpy_version(&program)?;
            Ok(Located {
                program,
                version: Some(format!("debugpy {version}")),
                numbers: None,
            })
        }
        AdapterKind::Delve => {
            let program = find_dlv().ok_or_else(|| missing("Delve is not installed."))?;
            // A `dlv` that cannot say what it is cannot be driven either
            // (another program of that name, or a broken installation).
            let numbers = delve_version(&program).ok_or_else(|| {
                format!(
                    "{} did not report a version, so it cannot be used. {}",
                    program.display(),
                    kind.install_hint()
                )
            })?;
            if let Some(problem) = delve_too_old(&program, numbers) {
                return Err(problem);
            }
            let (major, minor, patch) = numbers;
            Ok(Located {
                program,
                version: Some(format!("Delve {major}.{minor}.{patch}")),
                numbers: Some(numbers),
            })
        }
        AdapterKind::Node | AdapterKind::Bun => {
            let (program, what) = match kind {
                AdapterKind::Bun => (find_bun(), "Bun is not installed."),
                _ => (find_node(), "Node.js is not installed."),
            };
            let program = program.ok_or_else(|| missing(what))?;
            let numbers = runtime_version(&program);
            let version = numbers
                .map(|(major, minor, patch)| format!("{} {major}.{minor}.{patch}", kind.name()));
            Ok(Located {
                program,
                version,
                numbers,
            })
        }
    }
}

/// Whether `kind` is installed, judged cheaply (no process is started except
/// for GDB, whose version decides whether it can be used at all).
pub(crate) fn is_installed(kind: AdapterKind) -> bool {
    match kind {
        AdapterKind::Gdb => locate(kind, None).is_ok(),
        AdapterKind::LldbDap => find_lldb_dap().is_some(),
        AdapterKind::CodeLldb => find_codelldb().is_some(),
        AdapterKind::Debugpy => find_python(None).is_some(),
        AdapterKind::Delve => find_dlv().is_some(),
        AdapterKind::Node => find_node().is_some(),
        AdapterKind::Bun => find_bun().is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_round_trip() {
        for kind in AdapterKind::ALL {
            assert_eq!(AdapterKind::from_id(kind.id()), Some(kind));
            assert!(!kind.name().is_empty());
            assert!(!kind.languages().is_empty());
            assert!(!kind.install_hint().is_empty());
        }
        assert_eq!(AdapterKind::from_id(" GDB "), Some(AdapterKind::Gdb));
        assert_eq!(AdapterKind::from_id("LLDB-DAP"), Some(AdapterKind::LldbDap));
        assert_eq!(AdapterKind::from_id(""), None);
        assert_eq!(AdapterKind::from_id("windbg"), None);
        assert!(AdapterKind::Gdb.is_native() && !AdapterKind::Gdb.is_inspector());
        assert!(AdapterKind::Bun.is_inspector() && !AdapterKind::Bun.is_native());
        assert!(!AdapterKind::Debugpy.is_native() && !AdapterKind::Debugpy.is_inspector());
        assert!(!AdapterKind::Delve.is_native() && !AdapterKind::Delve.is_inspector());
        assert_eq!(AdapterKind::from_id("Delve"), Some(AdapterKind::Delve));
    }

    #[test]
    fn go_programs_use_delve() {
        assert_eq!(program_kind("/w/shop/main.go"), ProgramKind::Go);
        assert_eq!(program_kind("cart_test.GO"), ProgramKind::Go);
        // Whatever else is installed: no other debugger reads Go's runtime.
        assert_eq!(
            choose_adapter(ProgramKind::Go, false, &|_| true),
            AdapterKind::Delve
        );
        assert_eq!(
            choose_adapter(ProgramKind::Go, true, &|_| false),
            AdapterKind::Delve
        );
        // A package is a directory with Go sources in it.
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_go_package(dir.path()));
        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub.go")).unwrap();
        assert!(!is_go_package(dir.path()));
        std::fs::write(dir.path().join("main.go"), "package main\n").unwrap();
        assert!(is_go_package(dir.path()));
        assert!(!is_go_package(&dir.path().join("main.go")));
        assert!(!is_go_package(&dir.path().join("missing")));
    }

    #[test]
    fn delve_is_looked_for_where_go_installs_programs() {
        use std::ffi::OsStr;
        let home = Path::new("/home/ada");
        assert_eq!(
            go_bin_dirs(None, None, Some(home)),
            [PathBuf::from("/home/ada/go/bin")]
        );
        let two = std::env::join_paths(["/work/go", "/opt/gopath"]).unwrap();
        assert_eq!(
            go_bin_dirs(Some(OsStr::new("/tools/bin")), Some(&two), Some(home)),
            [
                PathBuf::from("/tools/bin"),
                PathBuf::from("/work/go/bin"),
                PathBuf::from("/opt/gopath/bin"),
                PathBuf::from("/home/ada/go/bin"),
            ]
        );
        // Set but empty counts as not set.
        assert_eq!(
            go_bin_dirs(Some(OsStr::new("")), Some(OsStr::new("")), None),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_delve_version("Delve Debugger\nVersion: 1.25.2\nBuild: $Id: af3d0f3 $\n"),
            Some((1, 25, 2))
        );
        assert_eq!(parse_delve_version("Version: 1.9\n"), Some((1, 9, 0)));
        assert_eq!(parse_delve_version("dlv: command not found"), None);
        assert_eq!(parse_delve_version(""), None);
        // A Delve from before it could connect to its client is named as
        // what stands in the way, with the way out.
        let dlv = Path::new("/usr/bin/dlv");
        assert_eq!(delve_too_old(dlv, (1, 7, 3)), None);
        assert_eq!(delve_too_old(dlv, (1, 27, 2)), None);
        let told = delve_too_old(dlv, (1, 7, 2)).unwrap();
        assert!(
            told.starts_with("Delve 1.7.2 at /usr/bin/dlv is too old"),
            "{told}"
        );
        assert!(
            told.contains("1.7.3 or newer") && told.contains("go install"),
            "{told}"
        );
    }

    #[test]
    fn programs_are_classified_by_extension() {
        assert_eq!(program_kind("/w/app/main.py"), ProgramKind::Python);
        assert_eq!(program_kind(r"C:\w\Tool.PYW"), ProgramKind::Python);
        for plain in ["a.js", "a.mjs", "a.CJS"] {
            assert_eq!(
                program_kind(plain),
                ProgramKind::Script {
                    typescript: false,
                    jsx: false
                },
                "{plain}"
            );
        }
        for typed in ["a.ts", "a.mts", "a.cts"] {
            assert_eq!(
                program_kind(typed),
                ProgramKind::Script {
                    typescript: true,
                    jsx: false
                },
                "{typed}"
            );
        }
        assert_eq!(
            program_kind("view.jsx"),
            ProgramKind::Script {
                typescript: false,
                jsx: true
            }
        );
        assert_eq!(
            program_kind("view.tsx"),
            ProgramKind::Script {
                typescript: true,
                jsx: true
            }
        );
        for native in ["/w/target/debug/app", "app.exe", "a.out", "", "lib.so.1"] {
            assert_eq!(program_kind(native), ProgramKind::Native, "{native}");
        }
    }

    #[test]
    fn python_programs_always_use_debugpy() {
        assert_eq!(
            choose_adapter(ProgramKind::Python, false, &|_| false),
            AdapterKind::Debugpy
        );
        assert_eq!(
            choose_adapter(ProgramKind::Python, true, &|_| true),
            AdapterKind::Debugpy
        );
    }

    #[test]
    fn scripts_use_node_unless_the_project_or_the_machine_says_bun() {
        let script = ProgramKind::Script {
            typescript: true,
            jsx: false,
        };
        let both = |kind| matches!(kind, AdapterKind::Node | AdapterKind::Bun);
        let only_bun = |kind| kind == AdapterKind::Bun;
        let only_node = |kind| kind == AdapterKind::Node;
        assert_eq!(choose_adapter(script, false, &both), AdapterKind::Node);
        assert_eq!(choose_adapter(script, false, &only_node), AdapterKind::Node);
        assert_eq!(choose_adapter(script, false, &only_bun), AdapterKind::Bun);
        assert_eq!(choose_adapter(script, true, &both), AdapterKind::Bun);
        // A Bun project needs Bun even when only Node is installed: the
        // session then fails with advice instead of running the wrong runtime.
        assert_eq!(choose_adapter(script, true, &only_node), AdapterKind::Bun);
        // Nothing installed: Node, so the error says to install Node.
        assert_eq!(choose_adapter(script, false, &|_| false), AdapterKind::Node);
    }

    #[test]
    fn native_programs_use_the_first_installed_debugger_in_platform_order() {
        let preference = native_preference();
        assert!(preference.iter().all(|kind| kind.is_native()));
        if cfg!(any(target_os = "macos", windows)) {
            assert_eq!(
                preference,
                [
                    AdapterKind::CodeLldb,
                    AdapterKind::LldbDap,
                    AdapterKind::Gdb
                ]
            );
        } else {
            assert_eq!(
                preference,
                [
                    AdapterKind::Gdb,
                    AdapterKind::CodeLldb,
                    AdapterKind::LldbDap
                ]
            );
        }
        assert_eq!(
            choose_adapter(ProgramKind::Native, false, &|_| true),
            preference[0]
        );
        assert_eq!(
            choose_adapter(ProgramKind::Native, false, &|kind| kind == preference[2]),
            preference[2]
        );
        assert_eq!(
            choose_adapter(ProgramKind::Native, false, &|kind| kind != preference[0]),
            preference[1]
        );
        // Nothing installed: the platform's first choice, for the error text.
        assert_eq!(
            choose_adapter(ProgramKind::Native, false, &|_| false),
            preference[0]
        );
        // Script runtimes never count for native programs.
        assert_eq!(
            choose_adapter(ProgramKind::Native, true, &|kind| !kind.is_native()),
            preference[0]
        );
    }

    #[test]
    fn bun_projects_are_recognised_by_their_marker_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let nested = root.join("packages").join("api").join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let script = nested.join("index.ts");
        std::fs::write(&script, "").unwrap();

        assert!(!is_bun_project(Some(root), &script));
        assert!(!is_bun_project(None, &script));

        // A lock file in a package directory between the script and the root.
        std::fs::write(root.join("packages").join("api").join("bun.lock"), "").unwrap();
        assert!(is_bun_project(Some(root), &script));
        // Without a workspace only the script's own directory is checked.
        assert!(!is_bun_project(None, &script));
        std::fs::write(nested.join("bunfig.toml"), "").unwrap();
        assert!(is_bun_project(None, &script));

        // A marker at the root counts for scripts anywhere, even outside.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("bun.lockb"), "").unwrap();
        assert!(is_bun_project(
            Some(other.path()),
            Path::new("/elsewhere/a.js")
        ));
    }

    #[test]
    fn rust_programs_are_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let exe = root.join("target").join("debug").join("app");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();

        assert!(!is_rust_program(false, None, None, &exe));
        assert!(is_rust_program(true, None, None, &exe));
        assert!(is_rust_program(false, Some("cargo"), None, &exe));
        assert!(is_rust_program(false, Some("/usr/bin/cargo"), None, &exe));
        assert!(is_rust_program(false, Some(r"C:\tools\Cargo.exe"), None, &exe) || !cfg!(windows));
        assert!(!is_rust_program(false, Some("make"), None, &exe));

        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        // Found above the executable, and in the workspace root.
        assert!(is_rust_program(false, None, None, &exe));
        assert!(is_rust_program(
            false,
            None,
            Some(root),
            Path::new("/somewhere/else")
        ));
    }

    #[test]
    fn gdb_versions_are_read_from_decorated_banners() {
        assert_eq!(parse_gdb_version("GNU gdb (GDB) 18.1"), Some((18, 1)));
        assert_eq!(parse_gdb_version("GNU gdb (GDB) 14.2"), Some((14, 2)));
        assert_eq!(
            parse_gdb_version("GNU gdb (Ubuntu 15.0.50.20240403-0ubuntu1) 15.0.50.20240403-git"),
            Some((15, 0))
        );
        assert_eq!(
            parse_gdb_version("GNU gdb (Fedora Linux) 15.2-4.fc41"),
            Some((15, 2))
        );
        assert_eq!(
            parse_gdb_version("GNU gdb (Debian 13.1-3) 13.1"),
            Some((13, 1))
        );
        assert_eq!(parse_gdb_version("GNU gdb (GDB) 16"), Some((16, 0)));
        assert_eq!(parse_gdb_version(""), None);
        assert_eq!(parse_gdb_version("not a debugger"), None);
    }

    #[test]
    fn runtime_versions_decide_typescript_support() {
        assert_eq!(parse_runtime_version("v26.13.1\n"), Some((26, 13, 1)));
        assert_eq!(parse_runtime_version("1.2.21"), Some((1, 2, 21)));
        assert_eq!(parse_runtime_version("v22.18.0-nightly"), Some((22, 18, 0)));
        assert_eq!(parse_runtime_version("v20"), Some((20, 0, 0)));
        assert_eq!(parse_runtime_version(""), None);
        assert_eq!(parse_runtime_version("node"), None);

        assert!(!node_runs_typescript((18, 20, 4)));
        assert!(!node_runs_typescript((20, 19, 0)));
        assert!(!node_runs_typescript((22, 17, 1)));
        assert!(node_runs_typescript((22, 18, 0)));
        assert!(node_runs_typescript((22, 20, 0)));
        assert!(!node_runs_typescript((23, 5, 0)));
        assert!(node_runs_typescript((23, 6, 0)));
        assert!(node_runs_typescript((24, 0, 0)));
        assert!(node_runs_typescript((26, 13, 1)));
    }

    #[test]
    fn the_newest_codelldb_extension_wins() {
        let home = tempfile::tempdir().unwrap();
        let binary = if cfg!(windows) {
            "codelldb.exe"
        } else {
            "codelldb"
        };
        let install = |editor: &str, version: &str, with_adapter: bool| {
            let adapter_dir = home
                .path()
                .join(editor)
                .join("extensions")
                .join(format!("vadimcn.vscode-lldb-{version}"))
                .join("adapter");
            std::fs::create_dir_all(&adapter_dir).unwrap();
            if with_adapter {
                std::fs::write(adapter_dir.join(binary), "").unwrap();
            }
            adapter_dir.join(binary)
        };
        assert_eq!(find_codelldb_in(home.path()), None);

        let old = install(".vscode", "1.9.2", true);
        assert_eq!(find_codelldb_in(home.path()), Some(old));
        // 1.11 is newer than 1.9 although it sorts before it as text.
        let new = install(".cursor", "1.11.4-linux-x64", true);
        assert_eq!(find_codelldb_in(home.path()), Some(new.clone()));
        // A newer directory without the adapter binary is not usable.
        install(".vscode-oss", "2.0.0", false);
        assert_eq!(find_codelldb_in(home.path()), Some(new));
        // Unrelated extensions are ignored.
        std::fs::create_dir_all(
            home.path()
                .join(".vscode/extensions/rust-lang.rust-analyzer-0.3.1/adapter"),
        )
        .unwrap();
        assert!(find_codelldb_in(home.path()).is_some());
    }

    #[test]
    fn version_prefixes_are_parsed_numerically() {
        assert_eq!(leading_version("1.11.4"), vec![1, 11, 4]);
        assert_eq!(leading_version("1.11.4-linux-x64"), vec![1, 11, 4]);
        assert_eq!(leading_version("2.0"), vec![2, 0]);
        assert_eq!(leading_version("beta"), Vec::<u32>::new());
        assert!(leading_version("1.11.4") > leading_version("1.9.2"));
    }

    #[test]
    fn helper_processes_are_captured_and_time_out() {
        // The test binary itself is a program that certainly exists.
        let me = std::env::current_exe().unwrap();
        let mut list = Command::new(&me);
        list.args(["--list", "--format", "terse"]);
        let output = run_capture(list, Duration::from_secs(30)).unwrap();
        assert!(output.success);
        assert!(
            output
                .stdout
                .contains("helper_processes_are_captured_and_time_out")
        );

        let missing = Command::new(me.with_file_name("quark-no-such-program"));
        assert!(run_capture(missing, Duration::from_secs(5)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_helper_is_killed() {
        let mut sleep = Command::new("sh");
        sleep.args(["-c", "sleep 30"]);
        let started = Instant::now();
        assert!(run_capture(sleep, Duration::from_millis(150)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn every_adapter_is_described() {
        let infos = adapter_infos(None);
        assert_eq!(infos.len(), AdapterKind::ALL.len());
        for (info, kind) in infos.iter().zip(AdapterKind::ALL) {
            assert_eq!(info.id, kind.id());
            assert_eq!(info.name, kind.name());
            // Either the resolved executable or advice on installing it.
            assert!(!info.detail.is_empty(), "{info:?}");
            if !info.available {
                assert!(
                    info.detail.contains("nstall") || info.detail.contains("Choose"),
                    "{info:?}"
                );
            }
        }
        // An interpreter that does not exist is reported, not guessed around.
        let bogus = Path::new("/definitely/not/here/python");
        let infos = adapter_infos(Some(bogus));
        let debugpy = infos.iter().find(|info| info.id == "debugpy").unwrap();
        assert!(!debugpy.available);
        assert!(debugpy.detail.contains("does not exist"), "{debugpy:?}");
    }
}
