# Changelog

All notable changes to Quark are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Versions below 1.0
are alpha quality.

## Unreleased

### Added

- The assistant's message box completes what a message points at: `@` lists
  the files and folders of the open folder (a file comes along with its text,
  a folder with a listing of what is in it) and `$` lists skills. Mentions
  typed by hand count the same, including `@"a path with spaces"` and
  `@file:12-40`.
- Skills: folders with a `SKILL.md`, in the format Claude Code and Codex use.
  They are found in `.quark/skills` of the open folder, in `skills` of Quark's
  configuration directory, and where other assistants keep theirs
  (`.agents`, `.claude`, `.codex`). `$name` brings a skill's instructions
  along with a message; in Agent mode the assistant also loads one itself when
  its description fits. **Settings → Skills** lists them and starts new ones.
- Model Context Protocol servers, through the protocol's official Rust SDK.
  They are configured in Claude's `mcpServers` JSON: `mcp.json` in Quark's
  configuration directory for every folder, `.quark/mcp.json` (and a
  `.mcp.json` written for Claude Code) for a project, with `${NAME}`,
  `${NAME:-fallback}` and `${QUARK_WORKSPACE}` filled in. A server is a
  program Quark starts or an address it reaches over Streamable HTTP, speaking
  the 2026-07-28 protocol or an older one. **Settings → MCP servers** shows
  each server's state, tools and, when it failed, what it wrote; servers can be
  added (a block from a server's documentation can be pasted), switched off,
  restarted and removed there.
- A server that a folder defines starts only after the user has allowed that
  exact definition, and asks again when the definition changes.
- In Agent mode the assistant can see how the MCP servers are doing and can
  connect or remove one itself (`mcp_servers`, `mcp_add_server`,
  `mcp_remove_server`), asking first under every approval setting but "Never
  ask". A server it connects is usable from its next step.
- YOLO mode: the "Never ask" approval setting has that name too, a chip in the
  message box while it is on, and a command to toggle it. It is live: switching
  it on while the assistant waits for an answer lets the waiting action go
  ahead. `"approval": "yolo"` is accepted in `settings.json`.
- Quick Open supports `file:line` and `file:line:col` suffixes and opens the
  first match when Enter is pressed while results are still loading.
- Markdown preview assigns GitHub-style anchor `id` attributes to headings and
  scrolls smoothly to `#section` links.
- Debug Console keeps command history (`ArrowUp` / `ArrowDown`), and unverified
  breakpoints are marked in both the gutter and the Breakpoints list.
- Terminals support `Shift+PageUp` / `Shift+PageDown` scrollback, a "Jump to
  bottom" button while scrolled up, and live `terminal.cursor_blink` blinking.

### Fixed

- Closing or switching folders now asks what to do with unsaved changes, saves
  the outgoing session, resets stale breakpoints/language state, and drops old
  workspace documents in `quark-lang`.
- `settings_save` now updates assistant instructions live, serialises
  concurrent writes, and triggers live Explorer reloads when file visibility
  filters change; editor indentation, bracket/auto-indent, Git gutter, and
  `git.sign_off` settings now take effect live.
- `insert_final_newline` appends the trailing newline through the editor buffer
  instead of mutating only the saved string, preventing mirror-drift warnings
  and false disk-reload conflicts.
- Saving before running tasks, tests, and debug sessions now awaits completion
  rather than racing on a fixed delay; breakpoint updates and debugger stop
  fetches are serialised/generation-guarded.
- Clicking a call stack frame moves the editor execution highlight; clearing a
  breakpoint condition or log message now accepts empty input.
- Completion acceptance after Backspace no longer overwrites characters to the
  right of the cursor.
- Browser panel state is root-owned so dragging the panel between docks keeps
  its URL and console history without leaking listeners; assistant tool cards
  and thinking blocks keep their expanded state during streaming.
- Right-click "Close other tabs" keeps the clicked tab; Run log "Run again"
  re-runs the displayed task (such as Build) instead of always running the Run
  target; Settings and About close immediately on Escape; Keyboard shortcuts
  display editor shortcuts and search by them; Outline refreshes when language
  servers finish starting and collapses nested symbols recursively; status bar
  cursor info clears on non-text tabs; rapid file-watcher batches are buffered
  instead of overwritten.

## 0.1.0 — 2026-11-25

The first tagged release.

### Added

- The workbench: an activity rail with tooltips, panels that can be dragged
  between the left, right and bottom docks, a command palette, tabs, a status
  bar, and settings with a "Reset panel layout" button.
- Material Design 3 Expressive theming: light and dark following the system,
  six accent "flavours", a colour picker, four colour styles and three
  contrast levels.
- A code editor written in Rust: multiple cursors, find and replace, snippets,
  bracket matching, comment toggling, syntax highlighting for some twenty
  languages, a minimap, indentation guides, Git change markers and
  breakpoints in the gutter. Its editing commands are in the command palette.
- Language intelligence for Rust (rust-analyzer), Python (built on Ruff) and
  JavaScript/TypeScript (built on oxc and Biome), with optional external language
  servers for Python and TypeScript: diagnostics, completion, hover, signature
  help, inlay hints, definitions, type definitions, implementations,
  references, rename, formatting, code actions, outline. Unused code is drawn
  faded; renames and code actions that create, rename or delete files do so;
  problems stay on their text while it is edited.
- JavaScript and TypeScript are formatted in the project's own style, read
  from `.editorconfig`, a Prettier configuration or `biome.json`.
- Build and Run buttons that detect Cargo, Python and `package.json` targets;
  run markers beside `main` functions and tests; `.quark/tasks.toml` for
  custom build, run, test and debug tasks.
- A debugger for Rust and other native programs (gdb, lldb-dap, CodeLLDB),
  Python (debugpy) and JavaScript/TypeScript (Node.js and Bun): breakpoints
  with conditions and log messages, stepping, call stack, variables, watches
  and a debug console. Settings lists the debuggers that are installed.
- A test explorer for `cargo test`, pytest, unittest, `bun test`,
  `node --test`, Vitest and Jest.
- Source control: status, staging, discarding, commits, branches, fetch, pull,
  push, stash, history and a diff view; who last changed the current line,
  beside it.
- Integrated terminals, a run log, a Problems panel and project-wide search
  and replace. A file name in any output opens with Ctrl-click, at the line
  it names.
- Markdown preview and an image viewer.
- An assistant with its own harness: any number of OpenAI-compatible and
  Ollama providers, a catalogue of provider presets imported from opencode,
  "Sign in with ChatGPT", conversations kept per folder, and an agent mode
  with file, search, command, diagnostics and browser tools behind approvals.
  A change is shown as a diff before you allow it; code in answers can be
  copied or put into the editor.
- Closing the window with unsaved changes asks what to do with them.
- An embedded browser pane for the application under test, which the
  assistant can drive.
- Continuous integration for Linux, Windows and macOS, and a release workflow
  that also attempts Android and iOS.

### Known limitations

- Developed and exercised on Linux. Windows and macOS builds come from CI and
  have not been used day to day; Android and iOS builds are experimental.
- The debugger for Bun follows the documented protocol but has not been run
  against Bun itself.
- Programs started by the program being debugged are not debugged themselves.
  On Windows, a native program being debugged cannot read input.
- The installers are not signed.
