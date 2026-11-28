<p align="center">
  <img src="src-ui/assets/quark.svg" width="96" height="96" alt="The Quark logo: a letter Q holding three quarks">
</p>

<h1 align="center">Quark</h1>

<p align="center">
  A batteries-included IDE written in Rust.<br>
  Everything you need to write, run and debug code, in one small package.
</p>

![Quark editing a Rust project, with the assistant open](assets/screenshots/editor.png)

> **Alpha software.** Version 0.1.0 is the first tagged release. It is usable,
> and it is young: expect rough edges, keep your work under version control,
> and please report what breaks. See [What has been tested](#what-has-been-tested).

Quark is a desktop IDE for **Rust**, **Python** and **JavaScript/TypeScript**
(on Node.js and Bun). It is built with [Tauri], [Leptos] and
[Tailwind CSS]: the backend is Rust, and the interface is Rust compiled to
WebAssembly. **No JavaScript runs in the IDE's interface** — not a framework,
not an editor component, not a single npm package.

## What is in the box

- **A code editor written from scratch in Rust**: multiple cursors, find and
  replace with regular expressions, bracket matching, auto-indent, comment
  toggling, snippets, undo history, a minimap, indentation guides, syntax
  highlighting for some twenty languages.
- **Language intelligence** for all three languages: diagnostics as you type
  (unused code is drawn faded), completion, hover documentation, signature
  help, inlay hints, go to definition, type definition and implementations,
  find references, rename (across files, moving files where needed),
  formatting in your project's own style, code actions, an outline, and
  symbol search.
- **Run and build buttons that work out what to do.** Quark detects Cargo
  packages, Python scripts and projects, and `package.json` scripts, puts a
  **Run** marker next to every `main` function and test, and lets you describe
  your own tasks in `.quark/tasks.toml`.
- **A debugger**: breakpoints (conditional and log points too), stepping, the
  call stack, variables, watch expressions and a debug console.
- **A test explorer** for `cargo test`, pytest and unittest, `bun test`,
  `node --test`, Vitest and Jest.
- **Source control** like you know it: stage, unstage, discard, commit, amend,
  branches, fetch, pull, push, stash, history, and a diff view. Changed lines
  are marked in the editor's gutter, and Quark can show who last changed the
  line you are on.
- **Integrated terminals**, a run log, a Problems panel and project-wide
  search and replace. Ctrl-click a file name in any output —
  `src/main.rs:41:9`, a Python traceback — and Quark opens it there.
- **Markdown preview** (side by side or alone) and an **image viewer**.
- **An AI assistant** with its own harness: add as many OpenAI-compatible and
  Ollama servers as you like, pick from a catalogue of some three hundred
  known providers (OpenAI, OpenRouter, Moonshot AI / Kimi, DeepSeek, Mistral, Groq …),
  or sign in with your ChatGPT plan. In Agent mode it can read, search and edit
  files, run commands and check diagnostics — asking you first, if you want.
  Type `@` in a message to hand it a file or a folder and `$` to call a
  **skill**; connect **MCP servers** for more tools, or let it connect one
  itself.
- **An embedded browser pane** for trying out the web application you are
  working on. The assistant can drive it too: open a page, click, type, read
  the console.
- **Material Design 3 Expressive**, light and dark (following your system),
  with an accent colour of your choice: six "flavours" or any colour from the
  picker. Every panel can be dragged to another side; Settings has a button to
  put them back.

![The debugger paused on a breakpoint](assets/screenshots/debug.png)

## Languages

| Language                 | Diagnostics, completion, navigation               | Formatting          | Run and test                         | Debugging             |
| ------------------------ | ------------------------------------------------- | ------------------- | ------------------------------------ | --------------------- |
| Rust                     | [rust-analyzer]                                   | rustfmt (through rust-analyzer) | Cargo                    | gdb, lldb-dap, CodeLLDB |
| Python                   | Built in ([Ruff]'s parser, linter and type model); optionally ty, basedpyright, Pyright or python-lsp-server | Built in (Ruff's formatter) | The interpreter of your virtual environment, uv, pytest, unittest | debugpy |
| JavaScript and TypeScript | Built in ([oxc]'s parser and semantic analysis); optionally typescript-language-server, vtsls or tsgo | Built in ([Biome]'s formatter, following `.editorconfig`, Prettier or Biome settings) | Node.js and Bun, `package.json` scripts, Vitest, Jest | Built in (the runtimes' inspector protocol) |
| JSON, TOML               | Built in                                          | Built in            |                                      |                       |

Wherever a Rust library does the job, Quark uses it in-process instead of
starting a program: parsing, linting, formatting, searching (ripgrep's
libraries), fuzzy matching, file watching, Git reads (gitoxide), terminal
emulation and Markdown rendering.

## Installing

Installers for Linux (AppImage, DEB, RPM), Windows (MSI) and macOS (DMG) are
attached to each [release]. Quark is not signed yet, so Windows and macOS will
ask you to confirm that you trust it.

### System dependencies

Quark itself needs only your platform's webview:

- **Linux**: WebKitGTK 4.1 (`libwebkit2gtk-4.1-0` on Debian and Ubuntu,
  `webkit2gtk4.1` on Fedora, `webkit2gtk-4.1` on Arch).
- **Windows**: WebView2, which is part of Windows 10 and 11.
- **macOS**: nothing.

Everything else is optional. Quark looks for these tools when it needs them
and, when one is missing, says what to install. **Settings → Languages** lists
the language servers and debuggers it found, and how to get the ones that are
missing:

| Tool                         | Used for                                  | How to get it                                           |
| ---------------------------- | ----------------------------------------- | ------------------------------------------------------- |
| `git`                        | Network operations (fetch, pull, push), commits, stashes | Your package manager, or [git-scm.com] |
| `rust-analyzer`, `cargo`     | Rust intelligence, building, running, tests | `rustup component add rust-analyzer`                  |
| `gdb` 14 or newer (built with Python), `lldb-dap` (`lldb-vscode` in older LLVM) or CodeLLDB | Debugging Rust and other native programs | Your package manager; CodeLLDB is found on the `PATH` or in its VS Code extension. With gdb, `rust-gdb` from the Rust toolchain is used when present, for readable Rust values |
| `python3`                    | Running and testing Python                | Your package manager, or [uv]                           |
| `debugpy`                    | Debugging Python                          | `pip install debugpy` in the project's environment      |
| `node` and/or `bun`          | Running, testing and debugging JavaScript and TypeScript. Node.js runs TypeScript from version 22.18; `.jsx` and `.tsx` files are debugged with Bun | [nodejs.org], [bun.sh] |
| `pgrep` (Linux, macOS)       | Ending everything a debugged program started when a debug session stops | Part of procps, which most systems have |
| A Python language server     | Type-aware Python features beyond the built-in analysis | `uv tool install ty`, or `npm install -g pyright` |
| A TypeScript language server | Type-aware TypeScript features beyond the built-in analysis | `npm install -g typescript-language-server typescript` |
| [Ollama]                     | Running models for the assistant on your machine | [ollama.com]                                     |
| Whatever an MCP server is started with (`npx`, `uvx`, `docker` …) | MCP servers that run as programs on your machine; servers reached over the network need nothing | [nodejs.org], [uv], or what the server's documentation names |

## Building from source

You need Rust (stable; `rust-toolchain.toml` selects the toolchain, the
`wasm32-unknown-unknown` target and the components), the
[Tauri prerequisites] for your system, and two build tools:

```sh
cargo install --locked tauri-cli --version '=2.12.1'
cargo install --locked trunk --version '=0.22.2'
```

Trunk downloads the Tailwind CSS standalone CLI, `wasm-bindgen` and `wasm-opt`
on first use. Node.js and npm are not needed.

```sh
cargo tauri dev                        # run with live reload
cargo tauri build                      # build installers for this system
trunk serve --features demo            # the interface alone, in a browser, with a mock backend
cargo test --workspace
cargo clippy --workspace --all-targets
```

`cargo tauri build` also attempts an Android build when the Android SDK is set
up; set `TAURI_BUILD_MOBILE=false` to skip that.

## Configuring build, run and debug

Most projects need no configuration. To change what the buttons do, or to add
commands of your own, choose **Configure build and run tasks** from the Run
menu. It creates `.quark/tasks.toml` with every option explained:

```toml
[build]
command = "cargo build --release"

[run]
command = "cargo run --release -- --port 8080"
env = { LOG_LEVEL = "debug" }

[test]
command = "cargo test --workspace"

[debug]
program = "target/debug/server"
args = ["--port", "8080"]
pre_command = "cargo build"

[[task]]
name = "Lint"
command = "cargo clippy --all-targets && cargo fmt --check"
shell = true
```

## The assistant and your data

The assistant talks only to the providers you add, with the keys you give it.
Keys and sign-in tokens are stored on your computer, in a file only your user
can read; a key can also be read from an environment variable instead.
Conversations are stored locally. Nothing is sent anywhere until you send a
message, and then only to the provider you chose: your message, the files and
selections you attached, and — in Agent mode — what the tools it calls return.

The file tools are confined to the folder you have open. By default the
assistant asks before it changes a file, runs a command or drives the browser
pane; you can loosen that per conversation or in Settings. The loosest setting
is **YOLO mode** ("Never ask"): everything the assistant wants to do is
accepted as it comes. Switch it on from the shield button under the message
box, in Settings, or with *Assistant: Toggle YOLO mode* in the command palette;
while it is on the message box says so. Switching it on while the assistant
waits for an answer lets the waiting action go ahead.

"Sign in with ChatGPT" registers Quark as your own client with OpenAI's
accounts service and uses the access your plan includes.

![The assistant asking before it edits a file](assets/screenshots/assistant.png)

### Pointing at files and folders: `@`

Type `@` in a message and Quark offers the files and folders of the open
folder; keep typing to narrow the list, press Enter or Tab to take one. A file
comes along with its text, a folder with a listing of what is in it (picking a
folder also lets you go on into it). A path with spaces is written
`@"my docs/plan.md"`. Nothing depends on the list: `@src/main.rs` typed by hand
works the same, and so does `@src/main.rs:12-40`.

### Skills: `$`

A skill teaches the assistant one kind of task. It is a folder with a
`SKILL.md` in it, in the format Claude Code and Codex use, so skills written
for them work as they are:

```markdown
---
name: release-notes
description: Write release notes from the Git log since the last tag.
---

1. Run `git log --oneline` since the last tag.
2. Group the changes by what users will notice.
3. Run `scripts/format.sh` on the result.
```

Type `$` in a message to pick a skill; its instructions then come with the
message. In Agent mode the assistant is also told which skills exist and loads
one itself when its description fits the task. Scripts and reference files can
sit next to `SKILL.md`. Quark looks for skills in `.quark/skills` of the open
folder and in `skills` of its own configuration directory
(`~/.config/quark/skills` on Linux), and also where other assistants keep
theirs: `.agents/skills`, `.claude/skills` and `.codex/skills`, in the folder
and in your home directory. **Settings → Skills** lists them and starts new
ones.

### MCP servers

[Model Context Protocol] servers lend the assistant tools: an issue tracker, a
database, a documentation search. They are configured in the format Claude
uses, so an entry from a server's documentation can be pasted as it is — into
**Settings → MCP servers**, or into the file itself:

```json
{
  "mcpServers": {
    "files": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "${QUARK_WORKSPACE}"]
    },
    "tracker": {
      "type": "http",
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" }
    }
  }
}
```

- `mcp.json` in Quark's configuration directory (`~/.config/quark/mcp.json` on
  Linux) holds the servers for every folder; only your user can read it.
- `.quark/mcp.json` in a folder holds the servers of that project. A
  `.mcp.json` in the folder's root, the file Claude Code reads, is read too.
- `${NAME}` stands for an environment variable, `${NAME:-fallback}` falls back
  when it is not set, and `${QUARK_WORKSPACE}` is the open folder. Programs are
  started in the open folder. `"disabled": true` switches an entry off.
- A server is a program Quark starts (`command`, `args`, `env`) or an address
  it connects to over Streamable HTTP (`"type": "http"`, `url`, `headers`). The
  older SSE transport and servers that require signing in through a browser
  are not supported yet; a server that accepts a token in a header works.

The tools of a server appear to the assistant as `mcp__server__tool`, and
calling one is asked about like running a command. **A server that a folder
defines never starts on its own**: Quark shows what the folder asks to run and
waits for you to allow exactly that definition; if the definition changes, it
asks again.

In Agent mode the assistant can also look after the servers itself: it can see
which are connected and why one failed, and it can add one when a task needs a
service it has no tool for — after asking you, unless you told it never to
ask. What it adds is written to the same files, where you can see and change
it.

## How it is built

| Crate            | Role                                                                 |
| ---------------- | -------------------------------------------------------------------- |
| `quark-protocol` | The data types shared by the backend and the interface               |
| `quark-syntax`   | Incremental syntax highlighting                                      |
| `quark-editor`   | The editing model: rope buffer, cursors, undo, find, snippets        |
| `quark-theme`    | Material Design 3 colour schemes from an accent colour               |
| `quark-proc`     | Finding tools and starting processes                                 |
| `quark-core`     | Files, project detection, file watching, search, settings            |
| `quark-term`     | Pseudo-terminals                                                     |
| `quark-run`      | Build and run detection, `.quark/tasks.toml`, the test explorer      |
| `quark-git`      | Source control                                                       |
| `quark-analysis` | Native Python and JavaScript/TypeScript analysis                     |
| `quark-lang`     | Documents, the language server client, the facade over native analysis |
| `quark-debug`    | Debug Adapter Protocol client; inspector bridge for Node.js and Bun  |
| `quark-ai`       | The assistant's harness: providers, sessions, tools, skills, MCP servers, the agent loop |
| `src-tauri`      | The desktop shell: commands that forward to the crates above         |
| `src-ui`         | The interface (Leptos, compiled to WebAssembly)                      |

The rules of the project — above all, no JavaScript in the interface — are in
[`AGENTS.md`](AGENTS.md).

## What has been tested

Quark is developed on Linux, and that is where it has been exercised: the
crates have more than a thousand tests, among them end-to-end tests against
the real rust-analyzer, gdb, Node.js and debugpy. The application itself has
been driven on Linux through WebDriver, with real input against the real
backend: editing with rust-analyzer, building and running, the test explorer,
a debugging session with gdb, committing, the terminal, the assistant against
an OpenAI-compatible server, and the browser pane. The assistant's `@` and `$`
completion, its skills and its MCP servers were driven the same way, against
MCP servers started as programs; servers reached over HTTP are covered by the
crate's tests, for the current protocol (2026-07-28) and the ones before it.

The code that exists only for Windows is type-checked and linted on every
change (for the crates that need no C toolchain to check), but it has not
been run.

**Windows and macOS** builds are produced and tested by CI, but have not been
used day to day. **Android and iOS** builds are attempted on release, best
effort: an IDE that starts compilers, debuggers and language servers has little
to work with on a phone. Bun's debugger speaks a dialect of the inspector
protocol that could not be verified here.

## Android and iOS

These builds are experimental. Follow the [Tauri prerequisites] for the
platform, then:

```sh
# Android: signing key (once), native project (once), then the build
cargo xtask android-signing init
cargo tauri android init
cargo tauri android build --ci --target aarch64 --apk --aab

# iOS (on macOS)
brew install xcodegen cocoapods libimobiledevice
cargo tauri ios init
cargo tauri ios build --ci --target aarch64 --no-sign
```

The Android signing material lives in `keys/`, which Git ignores: back it up,
and never commit it. `cargo xtask android-signing github` copies it into the
repository's Actions secrets for release builds.

## Bundled work and thanks

- The typeface is [Recursive] (SIL Open Font License 1.1), and the icons are a
  subset of Google's [Material Symbols] (Apache License 2.0). Both are in
  `src-ui/assets/fonts/` with their licences.
- The provider catalogue in `quark-ai/presets/` is generated from
  [opencode]'s snapshot of [models.dev] (MIT License); see the README there.
- The "official" Rust libraries for the model APIs are the community's:
  [async-openai] and [ollama-rs]. Neither OpenAI nor Ollama publishes a Rust
  SDK of its own. MCP servers are spoken to through the protocol's official
  Rust SDK, [rmcp] (Apache License 2.0).
- Quark stands on [Tauri], [Leptos], [Ruff], [oxc], [Biome], [gitoxide], ripgrep's
  crates, `ropey`, `vt100`, `pulldown-cmark`, `material-colors` and many more.
  Thank you.

## Licence

Quark is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [`LICENSE.md`](LICENSE.md) and [`COPYRIGHT.md`](COPYRIGHT.md).

Copyright (C) 2026 James David Clarke

[Tauri]: https://tauri.app/
[Leptos]: https://leptos.dev/
[Tailwind CSS]: https://tailwindcss.com/
[rust-analyzer]: https://rust-analyzer.github.io/
[Ruff]: https://docs.astral.sh/ruff/
[oxc]: https://oxc.rs/
[Biome]: https://biomejs.dev/
[gitoxide]: https://github.com/GitoxideLabs/gitoxide
[uv]: https://docs.astral.sh/uv/
[Model Context Protocol]: https://modelcontextprotocol.io/
[rmcp]: https://github.com/modelcontextprotocol/rust-sdk
[Ollama]: https://ollama.com/
[ollama.com]: https://ollama.com/
[git-scm.com]: https://git-scm.com/
[nodejs.org]: https://nodejs.org/
[bun.sh]: https://bun.sh/
[release]: https://github.com/JamesClarke7283/Quark/releases
[Tauri prerequisites]: https://v2.tauri.app/start/prerequisites/
[Recursive]: https://www.recursive.design/
[Material Symbols]: https://fonts.google.com/icons
[opencode]: https://github.com/anomalyco/opencode
[models.dev]: https://models.dev/
[async-openai]: https://crates.io/crates/async-openai
[ollama-rs]: https://crates.io/crates/ollama-rs
