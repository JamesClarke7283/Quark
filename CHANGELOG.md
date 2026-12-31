# Changelog

All notable changes to Quark are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Versions below 1.0
are alpha quality.

## 0.6.0 — 2026-12-31

Rust, Go and JavaScript projects get what Python projects have: a place to
add and remove packages. Lists of models have no end any more.

### Added

- **Dependencies** of Rust, Go, JavaScript and TypeScript projects: click the
  language at the right of the status bar, or choose **Dependencies…** in the
  menu of a `Cargo.toml`, `go.mod` or `package.json`. Packages are added,
  removed and updated with the project's own tool: Cargo, Go, Bun, npm, pnpm,
  Yarn or Deno.
- **A choice of search engine** for the browser panel, in **Settings →
  Browser**: DuckDuckGo, Google, Brave, or your own by its address. It applies
  to every folder.
- **Search in the list of models**, by name, identifier or provider.
- **The conversation shows when it is compacted**: a line where an agent in its
  own harness sums it up, while it does and after, with the summary when the
  agent tells it. The built-in assistant says when a conversation has outgrown
  the model and its oldest parts are left out.

### Fixed

- The list of models stopped at 40 for each provider. It shows them all,
  however many there are, and so does the list of known providers.
- The list of earlier conversations showed when each was last used, but not its
  title, and only the latest 15. It shows both, for all of them, and can be
  searched when it is long.

## 0.5.0 — 2026-12-30

Python projects get an environment of their own from inside Quark, and the
browser panel becomes a browser.

### Added

- **Python environments.** Click **Python** at the right of the status bar to
  create a `.venv` with uv, from an installed version of Python or one that uv
  downloads, or to stay with the system's. The same dialog installs what the
  project lists, adds and removes packages, and makes the environment again
  from another version. Once there is one, the status bar says
  **Python (venv)**.
- **The environment is active** in new terminals, in the tasks of
  `.quark/tasks.toml`, in commands the assistant runs and for agents in their
  own harness, when it was made on this computer. A `.venv` that appears while
  Quark is open, from a terminal for example, is picked up within seconds.
- **Browser tabs**, remembered for each folder in `.quark/browser.json`.
- **Browsing by hand**: search from the address field, links that open in a new
  tab, downloads, a button to stop loading, zoom, and the usual keys.

### Fixed

- Links that ask for a new window did nothing in the browser panel.
- The address field did not follow the page after an address had been entered.
- Debugging a Python project managed by uv used the system's Python.

## 0.4.0 — 2026-12-30

Tagged without packages: those with these changes start at 0.5.0.

Three more coding agents work in Quark in their own harness, and models on
Ollama servers can be told how hard to think.

### Added

- **OpenCode, Pi and Oh My Pi, in their own harness.** Quark looks for
  `opencode`, `pi` and `omp` when it starts and adds each one it finds to the
  assistant's providers, like Claude Code and Codex.
  - OpenCode and Oh My Pi speak the Agent Client Protocol themselves. Left to
    themselves they edit files without a word; Quark starts them so that they
    ask, and your setting for what the assistant may do answers.
  - Pi is reached through the adapter `pi-acp`. It has no way of asking before
    it acts, so Quark sets it to work only in Agent mode with "Never ask".
- **Reasoning effort for Ollama.** The effort menu offers the levels an Ollama
  server lists for a model, by the names the model gives them. That goes for
  Ollama on your machine, by its own or its OpenAI-compatible address, and for
  Ollama Cloud. The lists are fetched when Quark starts.

### Changed

- The reasoning effort can be seen and set for every model. On "Model default"
  nothing is said about it in requests to Ollama servers, where thinking used
  to be switched on.
- Quark is built and released on its own GitLab, <https://git.novora.ai/james/Quark>;
  GitHub keeps a copy of the source. Android and iOS packages are no longer
  part of a release.

### Fixed

- An agent without a mode of its own for editing freely or for never asking
  stayed in its planning mode after Ask mode was left.
- An agent without a level called "default" kept the last effort chosen when
  the choice was given back to the model.
- What an Ollama server says when it fails in the middle of an answer is shown.

## 0.3.0 — 2026-12-30

Quark gets better at what one does by hand: completion that knows the
libraries in use, and lints that are listed without getting in the way.

### Added

- **Lints as suggestions.** What Clippy advises about Rust, and what Ruff's
  rules on style, naming, simplification and performance say about Python, is
  listed in Problems with the lowest severity, apart from errors and warnings.
  The panel filters by errors, warnings and suggestions, and the status bar
  counts all three.
- **Python problems of the whole folder**, not only of open files.
- **Python auto-import**: names of the project's modules, the standard library
  and installed packages are completed with the `import` they need, and an
  undefined name offers the same as a quick fix.
- **Better knowledge of Python libraries.** Functions without annotations are
  understood from their body and docstring, overloads are chosen by the
  arguments (`pd.read_csv(…)` is a `DataFrame`), type variables follow them,
  and stubs show the documentation of the module they describe. The
  interpreter from the settings is respected, and in a folder with several
  projects each file uses the nearest environment.
- **Install a missing language server** with one click, from the status bar or
  the settings. The command is shown first and runs in the run log.
- **Completion** matches any letters of a name in order and shows which ones,
  prefers what was accepted lately, loads documentation for the selected
  entry, adds the parentheses of a call, works at several cursors at once,
  and offers the words of the file for languages without a language server.
- **F8 / Shift+F8** go to the next and the previous problem of the file and
  say what it is; the card has a button that lists the fixes.
- **Expand and shrink selection** (Shift+Alt+Right, Shift+Alt+Left).
- The problem of the current line is written after its text, and other
  occurrences of the name at the cursor are marked. Both have a setting.
- **Dependencies in `Cargo.toml`** show their requirement, the locked and the
  available versions on hover, and offer safe version edits.
- **Search documentation** (Shift+F1) in the official indexes of Rust, Python,
  Go and Bun.

### Changed

- Rust is checked with Clippy by default where it is installed. The setting
  is now **Lint with Clippy**; an earlier choice for **Check with Clippy** is
  not carried over.
- No completions are offered while a comment is typed.

### Fixed

- The application icon was blank on Linux desktops that picked the SVG.
- Release builds failed with Rust 1.101 when the interface was optimised.
- The built-in suggestions are listed in their intended order, and the card
  with a call's parameters goes when the cursor leaves the call.

## 0.2.0 — 2026-12-01

Go joins Rust, Python and JavaScript/TypeScript; Claude Code and Codex work in
Quark in their own harness; and the assistant learns to split work up, hand
parts of it on, and follow a project's `AGENTS.md`.

### Added

- **Claude Code and Codex, in their own harness.** A provider can now be an
  agent: a program with tools, a sign-in and settings of its own, which Quark
  starts and speaks to through the Agent Client Protocol, using the protocol's
  official Rust SDK. Claude Code and Codex are known by name and reached
  through the adapters the protocol's project publishes
  (`@agentclientprotocol/claude-agent-acp`, `@agentclientprotocol/codex-acp`):
  an installed adapter is started directly, otherwise `npx` or `bunx` fetches
  it. Any other agent that speaks the protocol can be added with its command.
  - Quark looks for `claude` and `codex` when it starts and adds a provider
    for each one it finds, shown with its logo; **Settings → Providers** says
    what was found, in which version and how it is started, and **Look
    again** repeats the search. An agent that was removed stays removed.
  - What an agent does shows in the conversation like the built-in
    assistant's work: its text and thinking, its tool calls with their
    output and diffs, its plan as a checklist. Its models, effort levels and
    slash commands are offered where Quark's own are.
  - The approval setting selects the agent's matching mode (Ask mode: its
    planning or read-only mode; "Ask every time", "Edit files freely" and
    "Never ask": the modes of the same meaning), and is live while a turn
    runs. What the agent still asks is answered by the setting where that
    says yes and put to the user otherwise, with the answers the agent offers.
  - Agents read and write files through Quark where they support it: they see
    what is in the editor, unsaved changes included, editors follow what they
    write, and a turn's edits can be undone and redone.
  - A conversation is a session of the agent's and is taken up again after a
    restart where the agent can do that; an agent that joins a conversation
    begun with another model is told what was said. Stopping a turn stops the
    agent, and an agent that wants a sign-in says how to sign in.
  - Commit messages can be written by an agent too: it is asked the one
    question in a session of its own and allowed nothing.
- **`AGENTS.md`.** The assistant follows the convention of <https://agents.md>:
  the file at the root of the open folder (`CLAUDE.md` when there is none) is
  part of every request, the directories that have an `AGENTS.md` of their own
  are named, and the closest one is handed over the moment the assistant
  reads or changes a file below it. Subagents get the same. Agents in their
  own harness read the files themselves where their harness does; Claude
  Code, which reads `CLAUDE.md`, is handed a project's `AGENTS.md` when its
  `CLAUDE.md` does not bring it along already.
- **Subagents.** In Agent mode the assistant can hand a piece of work that
  stands on its own to a subagent (`subagent`): a second assistant with a
  fresh context, the same model and the same tools, of which several can run
  at once. Only its report comes back into the conversation; its card shows
  the task it was given, the steps it took and the report. A subagent may do
  unasked what the assistant may, and is refused whatever would need the
  user's consent.
- **Task lists.** For work of three steps or more the assistant keeps a list
  of subtasks (`update_tasks`), shown in the conversation as a checklist with
  what is done, what is under way and what is still to do. A list that a
  later one replaced folds down to its heading.
- Goals are worked on by subtasks: with a `/goal` set, the assistant begins
  by breaking it down, keeps the list current, hands subtasks that stand on
  their own to subagents, and asks — with the questions tool, which always
  has a field for an answer of your own — when a decision on the way is the
  user's. With an agent in its own harness, what begins with a slash is the
  agent's to read, `/goal` included.
- **Go.**
  - Language intelligence through gopls, as a fourth language server slot:
    diagnostics as you type, completion, hover, signature help, inlay hints,
    navigation, references, rename, formatting (gofmt), code actions, the
    outline and symbol search. The checks of `go vet` are on, and
    staticcheck's with them (**Settings → Languages → Go**). gopls is also
    found where `go install` puts it (`GOBIN`, `GOPATH/bin`, `~/go/bin`).
  - Build and run: Go modules are detected at the root of the folder and one
    level below, with **Build** (`go build ./...`), **Vet**, **Test**
    (`go test ./...`) and a **Run** task for every program (`package main`)
    of a module. The focused file offers its own program and its package's
    tests; a Go file outside a module runs with `go run file.go`.
  - **Run** and **Debug** markers beside `func main`, tests, fuzz tests and
    benchmarks.
  - The test explorer lists the tests of every package without running
    anything, runs them with `go test -json`, and shows each test's own
    output, with that of its subtests.
  - Debugging with Delve: programs, the tests of a package (`tests = true`
    in `.quark/tasks.toml`) and executables that are built already.
    Breakpoints, stepping, variables, the debug console and input to the
    program work as for the other languages; a panic stops the program where
    it happens, and **stop on entry** stops in `main.main`. Delve builds
    outside the project, so no `__debug_bin` is left behind.
  - Go modules are recognised as projects, named by the last part of their
    module path, and the assistant is told that a folder holds one.
- **TOML, YAML and JSON are highlighted by parsers** instead of by patterns:
  `toml_parser`, `saphyr-parser` and `jsonc-parser`, all Rust and compiled
  into the interface's WebAssembly. Keys and values are told apart also where
  a pattern cannot (a quoted key, a key of a flow mapping, a multi-line
  string, a block scalar), anchors, aliases and tags have colours of their
  own, and what the parser rejects is marked. Documents larger than 256 KiB
  or nested deeper than 48 levels keep the old, lexical colouring.
- YAML files are checked as you type: the first mistake of a document is
  reported in the Problems panel and underlined, as for JSON and TOML.
- In the file tree, a file or folder can be dragged to the top level: onto
  the empty part of the tree, or onto the strip that appears at its foot
  while something is dragged.
- Terminals: what is selected stays selected while the view scrolls and can
  reach beyond what the view shows — dragging past an edge scrolls on. A
  double click selects a word, a triple click a line. Ctrl+Shift+C (⌘C on
  macOS) copies, Ctrl+C does while something is selected, Ctrl+Shift+A
  selects everything, and the context menu offers both.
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
- Undo for what the assistant changed: the files its tools edit, create, move
  or delete in a turn are kept as they were, and a bar above the message box
  says how many files a turn changed and takes the changes back with one
  click, however many edits it made. **Redo** brings them back, and several
  turns are undone newest first. When the conversation goes on after an undo,
  the model is told which files are back as they were. What a command changed
  that the assistant ran is not covered.
- **Try again** under an answer that failed (a refused key, a network error, a
  rate limit that did not clear) makes the failed request again: the tools the
  assistant had already run and what they returned stay, and no message has to
  be typed twice.
- A conversation the server finds too long for the model is cut down (old tool
  results first, then old exchanges) and sent again, also for models whose
  context window is not known.
- Go back and Go forward: jumping to a definition, a search result, a symbol,
  another file or far within a file remembers where you were. Alt+Left and
  Alt+Right (Ctrl+- and Ctrl+Shift+- on macOS), the arrows in the top bar and
  the back and forward buttons of a mouse walk through those places.
- Code folding: a mark in the gutter beside every line that heads a block
  folds the block away, and the "…" left in its place brings it back. *Fold
  the block at the cursor* (Ctrl+Shift+[), *Unfold* (Ctrl+Shift+]), *Fold all
  blocks* and *Unfold all blocks* do the same from the keyboard. The cursor
  steps over a folded block, and whatever it enters or an edit reaches into
  unfolds. Blocks are found by indentation, in every language.
- Word wrap: lines wider than the editor continue on the next row, broken
  between words and indented like the line itself. On by default for Markdown
  and plain text; **Settings → Editor → Wrap long lines** chooses between
  off, prose and every file, and Alt+Z switches it for the file you are in.
  The arrow keys, Home and End move by the rows on screen.
- Two editors side by side. The button at the end of the tabs (Ctrl+\) moves
  the tab you are in to a second group beside the first, and from one group to
  the other once there are two; *Open to the side* in the Explorer's menu
  (Alt+Click, or Ctrl+Enter) opens a file there. Each group has its own tabs,
  the divider between them can be dragged, Ctrl+Alt+\ goes from one to the
  other, and a group goes away with its last tab. A file shows in one group at
  a time: opening it while it is open on the other side goes there. The
  groups, what each shows and how wide they are come back with the folder.
- Tabs can be dragged: along the strip to reorder them, onto the other group,
  or — with one group — onto the right half of the editor to make a second.
- *Reopen closed tab* (Ctrl+Shift+T) opens the file whose tab was closed last,
  where the cursor was in it.
- Commit messages written for you: the sparkle in the commit message box of
  the Source Control panel has the assistant's model write a message from what
  the commit would record — the staged changes, or every change to a tracked
  file when nothing is staged — in the style of the repository's latest
  messages. Nothing is committed: the message lands in the box, yours to
  change. Pressing the button again while it writes stops it; lock files and
  other generated files are named to the model without their lines.
- **Settings → Source control → Credit the model** (off unless you switch it
  on) ends the commit messages the assistant writes with a `Co-Authored-By`
  line naming the model, both the ones written in the Source Control panel and
  those of commits the assistant makes itself in Agent mode. The line can be
  changed, for example to add an address: `{model}` stands for the model's
  name.
- Messages can be sent while the assistant works. They wait their turn,
  listed above the message box, and are sent when the turn in progress has
  ended well; each can be taken back into the box or dropped. **Steer** on a
  waiting message interrupts the assistant instead: it stops what it is doing
  and reads the message at once, told that it was interrupted. After a turn
  that failed or was stopped, what waits stays put until you send it.
- Goals: `/goal` followed by what has to be true ("/goal the tests pass")
  keeps the assistant at work on it, turn after turn, until it says the goal
  is met, and with what, or that it cannot be. A bar above the message box
  shows the goal, the round and how it ended; `/goal clear` or **End goal**
  stops it, stopping the assistant pauses it, and the next message takes it
  up again. Work on a goal pauses by itself after 30 rounds.
- Questions: in Agent mode the assistant can put up to four multiple-choice
  questions when a decision is yours to make (`ask_user`). Each offers its
  options and, always, a field for an answer of your own; **Skip** leaves it
  to the assistant's judgement.
- The conversation that was open comes back with its folder, and work that
  closing Quark cut off is taken up again where it stopped (**Settings →
  Assistant → Take up interrupted work**, on unless switched off): what was
  under way when Quark closed is told to the model as cut off, and what it
  may do without asking stays as you set it.
- Notes on pages: the comment button of the browser panel lets you click
  anything on the page under test and pin a note to it. The notes are listed
  in the panel, numbered like their marks on the page, and **Send to the
  assistant** hands them over with your next message, each with the element
  it is pinned to and a selector that finds it.
- A loading screen: the Quark mark, its three quarks changing places, shows
  from the first moment until the settings are read and the folder is back,
  instead of an empty window.
- Quick Open supports `file:line` and `file:line:col` suffixes and opens the
  first match when Enter is pressed while results are still loading.
- Markdown preview assigns GitHub-style anchor `id` attributes to headings and
  scrolls smoothly to `#section` links.
- Debug Console keeps command history (`ArrowUp` / `ArrowDown`), and unverified
  breakpoints are marked in both the gutter and the Breakpoints list.
- Terminals support `Shift+PageUp` / `Shift+PageDown` scrollback, a "Jump to
  bottom" button while scrolled up, and live `terminal.cursor_blink` blinking.

### Fixed

- Scrolling a terminal no longer glitches: the small movements a touchpad
  reports add up to whole lines, nothing behind the terminal scrolls with
  it, a scrollbar shows where the view is, and the wheel reaches programs
  that fill the screen — one that asked for the mouse (`less`, a
  multiplexer) is told, an editor or a pager that did not gets arrow keys.
- Selecting in a terminal survives scrolling: the selection used to be the
  browser's and was lost whenever the view was drawn anew.
- Copying from a terminal works: the selected text is taken from the buffer
  — lines that wrapped are one line, blanks at the end of a line are left
  out — and put on the clipboard.
- *Open folder*, *Save as*, the window title and full screen work again after
  the browser pane has been used. With the pane's page in the window, they
  failed with "current webview is not a WebviewWindow".
- Opening a file that is open already (from the Explorer, Quick Open, a
  search result without a line) no longer moves its cursor to the top: the
  file comes forward as it was left.
- Closing a tab hands the keyboard to the editor that shows next, instead of
  leaving it nowhere.
- The message box of the assistant, the commit message box and the other
  fields that grow with what is written in them now grow with long lines that
  wrap, not only with line breaks: a paragraph typed in one go no longer
  hides behind two rows, and a commit message written for you shows whole.
- The tab that shows stays in view when its strip gets narrower, as when a
  panel opens beside the editor.
- A Python debugging session could end with a traceback from debugpy itself
  in the Debug Console, after the program's exit: what a debugger prints
  about its own shutdown, once Quark has told it to disconnect, is no longer
  shown (it is still kept to explain a debugger that crashed).
- A JavaScript file that Node cannot compile stops in the debugger with the
  error named (`SyntaxError: Unexpected token '='`) on Node 20 and 22 too.
  Those versions put the file and the line in front of the error, and that
  was what Quark showed.
- On Windows, creating a file where a folder of that name is says that the
  name is taken, as everywhere else, instead of "access is denied".
- On Windows, breakpoints in a TypeScript file that Node runs are hit. Node
  names such a file by its plain path there, not by a URL, and Quark only
  looked for the URL.
- On Windows, a Node or Bun program that was stopped from the debugger ends
  with "The program ended." instead of "The program exited with code 1.":
  that number is the one Windows gives a process that was killed.
- Quark compiles for Android and iOS again: the dialogs no longer name a
  window to belong to there, and full screen and *Open folder*, which those
  systems do not have, do nothing.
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
