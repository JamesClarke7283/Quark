# AGENTS.md

Guidance for AI agents (and humans) working on **Quark**, a batteries-included
IDE written in Rust with Tauri and Leptos. Read this before changing anything.

## The rule that is never broken: no JavaScript in the webview

Quark's interface is **HTML, CSS (Tailwind CSS v4) and WebAssembly compiled
from Rust**. Nothing else runs in the IDE's webview.

Never add any of the following, anywhere in the repository:

- `.js`, `.mjs`, `.cjs`, `.ts`, `.jsx`, `.tsx` source files that are part of
  Quark (sample files used as test fixtures for the JavaScript/TypeScript
  language support are fine — they are data, never loaded by the UI);
- `package.json`, `node_modules`, a bundler, or any npm/Bun/Yarn dependency;
- `<script>` elements, inline event-handler attributes (`onclick="…"`),
  `javascript:` URLs;
- `js_sys::eval`, `js_sys::Function::new_*`, or any other way of compiling
  JavaScript from a string;
- `#[wasm_bindgen(inline_js = …)]`, `#[wasm_bindgen(module = …)]`, or a crate
  that ships JavaScript "snippets". After `trunk build`, `src-ui/dist` must not
  contain a `snippets/` directory.

Two pieces of JavaScript exist at run time. Neither is written or vendored by
us, and neither may grow:

1. the **wasm-bindgen loader** that Trunk generates to instantiate the
   WebAssembly module (a browser cannot start WebAssembly without it);
2. **Tauri's IPC bridge** (`window.__TAURI__`), injected by the Tauri runtime.
   It is bound from Rust with plain `#[wasm_bindgen] extern "C"` blocks in
   `src-ui/crates/kit/src/ipc.rs`. Do not use the bridge from anywhere else.

Everything that would normally be a JavaScript library is Rust:

| Usually JavaScript       | In Quark                                              |
| ------------------------ | ----------------------------------------------------- |
| Monaco / CodeMirror      | `quark-editor` (model) + `src-ui/src/editor` (view)   |
| TextMate / Shiki         | `quark-syntax`                                        |
| xterm.js                 | the `vt100` crate, rendered by `src-ui/src/terminal`  |
| marked / markdown-it     | `pulldown-cmark`                                      |
| Material Web components  | Leptos components in `src-ui/src/ui`                  |
| Material Color Utilities | the `material-colors` crate, through `quark-theme`    |

**The one documented exception** concerns *other people's pages*, not the IDE:
the embedded browser pane is a separate native webview that displays the web
application under test. To let the assistant click, type and read such a page,
the backend evaluates small automation scripts **inside that page**. They are
string constants in `src-tauri/src/browser.rs`, they never execute in the IDE's
own webview, and they must stay minimal. That webview has no capability
(`src-tauri/capabilities/default.json` names the `main` webview only) and
refuses to load the IDE's own origin: keep both true.

## Other hard rules

- **Prefer Rust-native libraries.** Parsing, linting, formatting, searching,
  diffing, terminal emulation and Git reads are done in-process with Rust
  crates. An external program is acceptable only where no Rust library does
  the job (`rust-analyzer`, debuggers, `git` for network operations). It must
  be detected at run time, be optional wherever possible, fail with a
  `MissingTool` error that says how to install it, and be listed under
  "System dependencies" in `README.md`.
- **Licence.** Quark is GPL-3.0-or-later. Every source file starts with

  ```rust
  // SPDX-License-Identifier: GPL-3.0-or-later
  // Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>
  ```

  (use `#` comments in TOML, YAML and shell). Dependencies must be compatible
  with the GPL; note anything bundled (fonts, data files) in `README.md`.
- **Design.** The UI follows Material Design 3 Expressive. Never hard-code a
  colour: use the role utilities generated from the theme tokens
  (`bg-surface-container`, `text-on-surface-variant`, `bg-primary` …) so that
  light/dark mode and the user's accent colour keep working. Icons come from
  the bundled Material Symbols subset; add new names to
  `src-ui/assets/icons.txt` and run `cargo xtask icons`.
- **Do not commit secrets**, signing keys or anything under `keys/`.

## Repository map

| Path             | Package          | Role                                                                 |
| ---------------- | ---------------- | -------------------------------------------------------------------- |
| `quark-protocol` | `quark-protocol` | Plain data types shared by backend and UI; event names; text indices |
| `quark-syntax`   | `quark-syntax`   | Incremental lexical highlighting and per-language editing config     |
| `quark-editor`   | `quark-editor`   | Editing model: rope buffer, multi-cursor, undo, find, snippets        |
| `quark-theme`    | `quark-theme`    | Material Design 3 colour tokens from an accent colour                |
| `quark-proc`     | `quark-proc`     | Tool lookup and child-process environment                            |
| `quark-core`     | `quark-core`     | Files, project detection, file watching, search, settings            |
| `quark-term`     | `quark-term`     | Pseudo-terminals                                                     |
| `quark-run`      | `quark-run`      | Build/run task detection, `.quark/tasks.toml`, test explorer         |
| `quark-git`      | `quark-git`      | Source control                                                       |
| `quark-analysis` | `quark-analysis` | Native Python (Ruff) and JavaScript/TypeScript (oxc) analysis        |
| `quark-lang`     | `quark-lang`     | Document store, LSP client, facade over native analysis              |
| `quark-debug`    | `quark-debug`    | Debug Adapter Protocol client; inspector bridge for Node and Bun     |
| `quark-ai`       | `quark-ai`       | AI harness: providers, presets, sessions, tools, ChatGPT sign-in     |
| `src-tauri`      | `quark`          | The desktop shell: Tauri commands that forward to the crates above   |
| `src-ui`         | `quark-ui`       | The interface (Leptos → WebAssembly): shell, panels, editor view      |
| `src-ui/crates/kit` | `quark-ui-kit` | The interface's foundation: IPC, commands, state, components, demo backend |
| `xtask`          | `quark-xtask`    | Build automation (`cargo xtask …`)                                   |

`quark-protocol`, `quark-syntax`, `quark-editor` and `quark-theme` compile for
`wasm32-unknown-unknown` and are used by the UI directly; keep them free of
I/O, threads, clocks and native-only dependencies. All logic for a feature
lives in its crate — `src-tauri` only forwards, `src-ui` only presents.

## Conventions

- **Errors.** Public functions of backend crates return
  `quark_protocol::Result<T>`. Pick the `ErrorKind` deliberately and write
  messages a user can act on. No `unwrap`/`expect`/indexing that can panic on
  runtime data; they are fine in tests and for invariants that are explained
  in a comment.
- **Positions** are zero-based `(line, col)` with `col` counted in `char`s
  (`quark_protocol::Pos`). Convert at the border with `quark_protocol::text`
  (`LineIndex`, UTF-8/UTF-16 column helpers). Text in memory uses `\n`; the
  original line ending is restored on save.
- **Paths** crossing the IPC bridge are absolute, platform-native strings.
- **Processes** are started only through `quark-proc` (`command`,
  `tokio_command`, `find`, `child_env`): it repairs `PATH`, strips bundle
  library paths and hides console windows on Windows.
- **Events** go through `quark_protocol::events::EventSink` using the names in
  `quark_protocol::events`.
- **Platforms.** Linux, macOS and Windows must compile and work. Android and
  iOS are best effort: gate desktop-only code with `#[cfg(desktop)]` in
  `src-tauri` and with `cfg(not(any(target_os = "android", target_os = "ios")))`
  elsewhere.
- **Tests.** Logic is tested where it lives, natively: `cargo test -p <crate>`.
  Tests must not need network access; tests that need an optional tool (a
  debugger, `rust-analyzer`, `node` …) skip themselves with a message when it
  is missing.
- **Style.** `cargo fmt --all`; `cargo clippy --workspace --all-targets` must
  be free of warnings. Public items carry doc comments that say what they are
  for. UI copy is sentence case, plain and specific: buttons say what happens
  ("Save changes"), errors say what went wrong and what to do next.

## Working on the interface

- **A new backend command** has four places: the function in
  `src-ui/crates/kit/src/api.rs`, the `#[tauri::command]` in
  `src-tauri/src/commands/`, the handler list in `src-tauri/src/lib.rs`, and —
  when the feature should work in `trunk serve --features demo` — the mock in
  `src-ui/crates/kit/src/demo/`.
- **State that outlives a panel** (open documents, terminals, test results,
  the debug session, the conversation) is created once under the root owner
  and provided as context: see `Docs`, `Terms`, `Tests`, `Debugger` and
  `Assistant`. Signals created inside a component die with it.
- **The browser pane is a native webview on top of the interface.** Anything
  of the interface that floats (menus, dialogs, the settings) is hidden behind
  it, so the browser panel hides the pane while such a surface is open.
- **Icons** are ligatures of the bundled subset font: a name that is not in
  `src-ui/assets/icons.txt` renders as text.

## Continuous integration

`.github/workflows/ci.yml` runs on every push and pull request: formatting,
Clippy with warnings as errors, the tests, a build of the interface and of the
application on Linux, Windows and macOS, and the checks behind the first rule
of this file (no JavaScript sources, no `package.json`, no `snippets/` in the
built interface). `.github/workflows/release.yml` builds the installers when a
`v*` tag is pushed; Android and iOS are attempted there and may fail without
failing the release.

## Commands

```sh
cargo tauri dev                      # run the app with live reload
cargo tauri build                    # build installers for the host platform
trunk serve --features demo          # UI only, in a browser, with a mock backend
cargo test --workspace --exclude quark-ui
cargo clippy --workspace --all-targets
cargo xtask icons                    # refresh the Material Symbols subset
cargo xtask theme                    # refresh src-ui/styles/tokens.css
cargo xtask import-presets <opencode checkout>   # refresh AI provider presets
cargo tauri icon src-ui/assets/quark.svg         # refresh the application icons
```

## Working in parallel

Several agents may share this checkout. To stay out of each other's way:

- Edit only the crate you were assigned (plus files your brief names).
- Build and test only that crate (`cargo test -p <crate>`); other crates may be
  mid-edit. Builds share `target/`, so they queue behind one another — keep
  them targeted.
- Add dependencies in your crate's `Cargo.toml` with explicit versions; leave
  the root `Cargo.toml` alone unless your brief says otherwise.
- Do not run `git add`, `git commit`, `git stash`, `git checkout` or anything
  else that changes the index or the working tree outside your crate. The
  coordinating agent commits.
