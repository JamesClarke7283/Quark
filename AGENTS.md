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
and to let the user pin notes to it, the backend evaluates small scripts
**inside that page**. They are string constants in `src-tauri/src/browser.rs`,
they never execute in the IDE's own webview, and they must stay minimal. What
such a script reports is the page talking: it is cut to size, shown to the
user, and reaches the assistant only when the user sends it. That webview has
no capability (`src-tauri/capabilities/default.json` names the `main` webview
only) and refuses to load the IDE's own origin: keep both true.

## Other hard rules

- **Prefer Rust-native libraries.** Parsing, linting, formatting, searching,
  diffing, terminal emulation and Git reads are done in-process with Rust
  crates. An external program is acceptable only where no Rust library does
  the job (`rust-analyzer`, `gopls`, debuggers, `git` for network operations,
  the harness of an agent such as Claude Code). It must be detected at run
  time, be optional wherever possible, fail with a `MissingTool` error that
  says how to install it, and be listed under "System dependencies" in
  `README.md`.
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
- **A folder never runs anything on its own.** A project's Python environment
  goes on `PATH` only when it was made where it is (`Venv::made_here` in
  `quark-proc/src/venv.rs`): one that came with a repository could stand in for
  any program. Changing an environment is a `uv` task the user starts
  (`quark-run/src/environment.rs`). MCP servers that the open
  folder defines (`.quark/mcp.json`, `.mcp.json`) start only after the user
  has allowed that exact definition (`quark-ai/src/mcp`); a changed definition
  asks again. What the assistant may do unasked is the approval policy's
  business and nobody else's: a tool is classified in `quark-ai/src/tools`
  (`Class`), tools of MCP servers always count as acting, and "Never ask"
  (YOLO mode) is the only setting under which nothing asks. A subagent has
  nobody to ask, so what would need consent is refused to it. An agent that
  runs in its own harness (Claude Code, Codex …) decides there when to ask: the
  policy selects the agent's mode and answers what it still asks
  (`wanted_mode` and `allowed_unasked` in `quark-ai/src/acp/turn.rs`), and
  nothing else says yes on the user's behalf. An agent known by name is
  started so that it asks (`quark-ai/src/acp/launch.rs`); one that cannot
  (`KnownAgent::asks`, as Pi) works only in Agent mode under "Never ask".

## Repository map

| Path             | Package          | Role                                                                 |
| ---------------- | ---------------- | -------------------------------------------------------------------- |
| `quark-protocol` | `quark-protocol` | Plain data types shared by backend and UI; event names; text indices |
| `quark-syntax`   | `quark-syntax`   | Incremental highlighting (lexers; parsers for TOML, YAML and JSON) and per-language editing config |
| `quark-editor`   | `quark-editor`   | Editing model: rope buffer, multi-cursor, undo, find, snippets        |
| `quark-theme`    | `quark-theme`    | Material Design 3 colour tokens from an accent colour                |
| `quark-proc`     | `quark-proc`     | Tool lookup, child-process environment, Python environments          |
| `quark-core`     | `quark-core`     | Files, project detection, file watching, search, settings            |
| `quark-term`     | `quark-term`     | Pseudo-terminals                                                     |
| `quark-run`      | `quark-run`      | Build/run task detection, `.quark/tasks.toml`, test explorer, making and filling Python environments, the dependencies of Rust, Go and JavaScript projects |
| `quark-git`      | `quark-git`      | Source control                                                       |
| `quark-analysis` | `quark-analysis` | Native Python (Ruff) and JavaScript/TypeScript (oxc) analysis; JSON, TOML and YAML checks |
| `quark-lang`     | `quark-lang`     | Document store, LSP client (rust-analyzer, gopls, optional Python and TypeScript servers), facade over native analysis |
| `quark-debug`    | `quark-debug`    | Debug Adapter Protocol client (gdb, LLDB, debugpy, Delve); inspector bridge for Node and Bun |
| `quark-ai`       | `quark-ai`       | AI harness: providers, presets, sessions, tools, subagents, skills, MCP servers, project instructions (`AGENTS.md`), commit messages, ChatGPT sign-in; Agent Client Protocol client for agents with a harness of their own |
| `src-tauri`      | `quark`          | The desktop shell: Tauri commands that forward to the crates above   |
| `src-ui`         | `quark-ui`       | The interface (Leptos → WebAssembly): shell, panels, editor view      |
| `src-ui/crates/kit` | `quark-ui-kit` | The interface's foundation: IPC, commands, state, components, demo backend |
| `xtask`          | `quark-xtask`    | Build automation (`cargo xtask …`)                                   |

`quark-protocol`, `quark-syntax`, `quark-editor` and `quark-theme` compile for
`wasm32-unknown-unknown` and are used by the UI directly; keep them free of
I/O, threads, clocks and native-only dependencies. All logic for a feature
lives in its crate — `src-tauri` only forwards, `src-ui` only presents.

`quark-syntax` runs on the interface's only thread, on every keystroke, on
whatever the user has typed so far. A parser used there
(`quark-syntax/src/parsed.rs`) has to be pure Rust, must not panic on any
input — a panic takes the interface down — and stays behind the limits on
size and nesting set there, with the lexer of the format to fall back on.
After changing a parser or its version, run the soak test, which feeds each
one a quarter of a million damaged documents — in a debug build, where an
arithmetic overflow panics as it would in a debug build of the interface:
`cargo test -p quark-syntax -- --ignored`.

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
  it, so the browser panel hides the pane while such a surface is open. It is
  created when the first address is entered. On Linux, GTK would stack a
  second webview below the first, so `src-tauri/src/browser.rs` moves the
  pane into a `GtkOverlay` and places it with margins; elsewhere Tauri's own
  bounds do the job.
- **The browser has tabs, each a webview of its own** labelled
  `browser-<number>`; no capability names them, and none may. Their addresses
  are saved in `.quark/browser.json`, which comes with a folder like any other
  file: tabs load by themselves only when the copy in Quark's data directory
  says that this Quark wrote them (`Store::load_tabs`). Plugins must not add
  scripts to pages: the opener plugin's is switched off in
  `src-tauri/src/lib.rs`, since it swallows links that open a window.
- **A list of any length is a `VirtualList`.** Providers offer hundreds of
  models: never cut such a list short. In a menu, `open_list_for` adds a
  search field and draws only the rows in view.
- **Icons** are ligatures of the bundled subset font: a name that is not in
  `src-ui/assets/icons.txt` renders as text.
- **Timers belong to the scope that sets them.** Leptos's `set_timeout` and
  `request_animation_frame` are cancelled when the reactive scope they were
  called in is cleaned up — and an effect's scope is cleaned up every time
  the effect runs again. A callback that has to happen regardless (dismiss a
  toast, scroll after a layout, finish what an effect started) uses
  `util::later` or `util::next_frame`, which belong to nobody.
- **Events race with command replies.** The backend emits events from its
  own threads; they can reach the interface before the reply to the command
  that caused them, and a reply can describe a state that events have
  already moved past. So: never drop an event because its id is not known
  yet (see `Tests::receive`), and never overwrite what events have said with
  a list that was requested earlier (see `Diagnostics::seed`).
- **The four document commands are synchronous** (`lang_did_open`,
  `lang_did_change`, `lang_did_save`, `lang_did_close`), so that edits are
  applied in the order they were made and a question asked after an edit is
  answered about the edited text. Keep them free of anything that waits.
- **Commands that act on a view** are registered with
  `App::register_scoped`, which removes them when the view goes: a command
  must never outlive what its closure captured.
- **What a message points at is found in the backend.** `@path` and `$skill`
  are resolved by `quark-ai` from the text that was sent
  (`quark-ai/src/mentions.rs`); the list the message box offers is only a
  convenience, and a mention typed by hand must keep working. `/goal` is
  read there too.
- **What follows a turn is decided in the backend** (`quark-ai/src/turns.rs`):
  the messages that wait, steering, the rounds of a goal. The end of one
  turn and the start of the next happen under one lock, so nothing slips in
  between; the interface sends (`ai_send` also while the assistant works)
  and shows what it is told (`AiEvent::Queue`, `AiEvent::Goal`,
  `TurnFinished { next }`), and never runs a queue of its own.
- **An agent in its own harness is shown like the built-in one.** Claude
  Code, Codex, OpenCode and any other agent that speaks the Agent Client
  Protocol go through `quark-ai/src/acp`, which turns what the agent reports into the
  same `AiEvent`s the built-in loop emits; the interface has one way of
  showing a conversation and does not ask which kind it is, except to offer
  the agent's own models, modes and slash commands. That goes for making a
  conversation shorter too: one `AiPart::Compaction` tells it, whoever does
  it. What an adapter writes
  about the account it is signed in to (in notifications and on its standard
  error) stays in memory, for telling the user why an agent stopped: never
  log it and never send it anywhere.
- **Project instructions are the backend's to read.** `AGENTS.md` is read by
  `quark-ai/src/instructions.rs`: the root file goes into every request, and
  the closest file further down is handed over when a file tool goes below
  it. An agent in its own harness reads the files itself where its harness
  does (`KnownAgent::reads_agents_md`) and is handed them when a session
  opens where it does not.
- **Columns in the editor** are not just characters: tabs, wide characters
  and inlay hints all take cells. Anything that turns a document position
  into a place on screen, or back, goes through `Doc::column`,
  `Doc::col_at` and the `Grid` trait — never through the line's text alone.

## Trying it for real

`trunk serve --features demo` shows the interface with a mock backend, which
is right for looking at it and wrong for trusting it: the mock answers at
once and in order, so it hides exactly the mistakes the real backend
exposes. Before calling a change to the interface done, drive the real
application.

On Linux this needs no desktop: start `broadwayd :7` (GTK's Broadway
backend), show it in a headless browser so that it has a screen, and start
`WebKitWebDriver` with `GDK_BACKEND=broadway`, `BROADWAY_DISPLAY=:7` and
`TAURI_WEBVIEW_AUTOMATION=true`. A WebDriver session whose capabilities name
the debug binary (`webkitgtk:browserOptions.binary`) then gives real key
presses, pointer input, access to the DOM and screenshots of the running
application, with its real backend. Point `XDG_CONFIG_HOME`, `XDG_DATA_HOME`
and `XDG_CACHE_HOME` at scratch directories so that your own settings are
not touched. Whatever drives the session stays outside the repository: no
JavaScript is checked in, test tooling included.

## Continuous integration

The repository lives at <https://git.novora.ai/james/Quark>, and every push
there is mirrored to GitHub. Push to GitLab, not to GitHub: the mirror leaves
a branch that has gone its own way there alone, and so stops updating it.

`.gitlab-ci.yml` runs on every push: formatting, Clippy with warnings as
errors (for the host, for the interface as WebAssembly, and for the
Windows-only code of the crates that need little of a C toolchain to check),
the tests — the interface's own run natively with the rest — a build of the
interface and of the application on Linux, Windows and macOS, and the checks
behind the first rule of this file (`ci/no-javascript.sh`: no JavaScript
sources, no `package.json`, no `snippets/` in the built interface). A `v*` tag
builds the installers and publishes them as a GitLab release; in any other
pipeline of a protected branch the same jobs can be started by hand, as a dry
run. The runners are the project's own. They keep Rust, the other tools and
the build directory between jobs, and what a job needs is set up by
`ci/tools.sh` and `ci/windows-tools.ps1` without an administrator. The Windows
and macOS runners take jobs of protected branches and tags only.

GitHub builds nothing: it has the mirror and no workflows. What the runners
cannot build is not released, for now: the AppImage for 64-bit ARM Linux,
Android and iOS. The versions of Trunk and the Tauri CLI are in `ci/tools.sh`,
`ci/windows-tools.ps1` and `README.md`: change them together.

## Commands

```sh
cargo tauri dev                      # run the app with live reload
cargo tauri build                    # build installers for the host platform
trunk serve --features demo          # UI only, in a browser, with a mock backend
cargo test --workspace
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
