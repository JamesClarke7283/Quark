<p align="center">
  <img src="src-ui/assets/quark.svg" width="96" height="96" alt="The Quark logo: a letter Q holding three quarks">
</p>

<h1 align="center">Quark</h1>

<p align="center">
  A batteries-included IDE written in Rust.<br>
  Everything you need to write, run and debug code, in one small package.
</p>

![Quark editing a Rust project, with the assistant open](assets/screenshots/editor.png)

> **Alpha software.** This is version 0.6.0. It is usable, and it is young:
> expect rough edges, keep your work under version control, and please report
> what breaks. See [What has been tested](#what-has-been-tested).

Quark is a desktop IDE for **Rust**, **Go**, **Python** and
**JavaScript/TypeScript** (on Node.js and Bun). It is built with [Tauri], [Leptos] and
[Tailwind CSS]: the backend is Rust, and the interface is Rust compiled to
WebAssembly. **No JavaScript runs in the IDE's interface** — not a framework,
not an editor component, not a single npm package.

## What is in the box

- **A code editor written from scratch in Rust**: multiple cursors, find and
  replace with regular expressions, bracket matching, auto-indent, comment
  toggling, snippets, undo history, code folding, word wrap, a minimap,
  indentation guides, syntax highlighting for some twenty languages. TOML,
  YAML and JSON are highlighted by real parsers, so a key looks like a key
  and a mistake is marked where it is. Two editors fit side by side: move a
  tab across with Ctrl+\ or by dragging it, or open a file to the side from
  the Explorer.
- **A file tree you rearrange by dragging**: onto a folder to move something
  into it, or onto the empty part of the tree — or the strip that appears at
  its foot while you drag — to move it to the top level.
- **Language intelligence** for all four languages: diagnostics as you type
  (unused code is drawn faded), completion, hover documentation, signature
  help, inlay hints, go to definition, type definition and implementations,
  find references, rename (across files, moving files where needed),
  formatting in your project's own style, code actions, an outline, and
  symbol search. **Go back** (Alt+Left, or the mouse's back button) returns
  to where you were before a jump.
- **Cargo dependency hovers** show the requirement in `Cargo.toml`, matching
  versions in `Cargo.lock`, requested features, the latest stable release
  and the newest release that matches. Open docs.rs or the version history
  from the card. For plain numeric requirements, **Set requirement** edits
  only the version in the buffer. Review the edit before saving, especially
  when the release falls outside the current requirement. Hovering sends
  the crate name to `index.crates.io` by default. Turn off **Check crate
  versions online** in the Rust settings to use Cargo’s local cache only.
  Path, Git and alternate-registry entries stay local.
- **Automatic Rust checks** start when you open a Rust file or `Cargo.toml`.
  On save, rust-analyzer checks the workspace, including tests and examples.
  Look in Problems for results. Where Clippy is installed
  (`rustup component add clippy`), its lints are listed too, as suggestions
  below the compiler's errors and warnings; turn off **Lint with Clippy** in
  the Rust settings to run only `cargo check`.
- **Python linting for the whole folder.** Ruff's rules are checked in every
  Python file, open or not. Likely mistakes are errors and warnings; simpler,
  faster or more usual ways to write something are suggestions. A project's
  own Ruff configuration decides which rules apply. The Problems panel
  filters by errors, warnings and suggestions.
- **Libraries are known too.** Quark reads the packages of the project's
  Python environment (the interpreter from the settings, or the nearest
  virtual environment) and works out what their functions return, also where
  they carry no type annotations. rust-analyzer and gopls do the same for
  crates and modules. When the language server for the open file is missing,
  the status bar and the settings offer to install it: for TypeScript and Go
  it is what knows the libraries.
- **Made for typing.** Completion finds a name by any of its letters (`gtd`
  finds `go_to_definition`), prefers what you used last, shows documentation
  beside the list, completes calls with their parentheses, and in Python adds
  the missing `import`, also for names from installed packages. F8 and
  Shift+F8 go from problem to problem, Shift+Alt+Right and Shift+Alt+Left grow
  and shrink the selection by syntax, the problem of the current line is
  written after its text, and other occurrences of the name at the cursor are
  marked.
- **Search documentation** (Shift+F1) starts with the selection or word at
  the cursor. Switch between Rust, Python, Bun and Go, then press Enter to
  open a result in the Browser panel. Quark loads official indexes online
  and filters them locally. Choose a web search result to send the query
  to the site shown beside it.
- **Run and build buttons that work out what to do.** Quark detects Cargo
  packages, Go modules and their programs, Python scripts and projects, and
  `package.json` scripts, puts a **Run** marker next to every `main` function,
  test and benchmark, and lets you describe your own tasks in
  `.quark/tasks.toml`.
- **A debugger**: breakpoints (conditional and log points too), stepping, the
  call stack, variables, watch expressions and a debug console.
- **A test explorer** for `cargo test`, `go test`, pytest and unittest,
  `bun test`, `node --test`, Vitest and Jest.
- **Source control** like you know it: stage, unstage, discard, commit, amend,
  branches, fetch, pull, push, stash, history, and a diff view. Changed lines
  are marked in the editor's gutter, and Quark can show who last changed the
  line you are on. The assistant's model writes the commit message for you
  when you ask it to.
- **Integrated terminals**, a run log, a Problems panel and project-wide
  search and replace. A terminal keeps what scrolled away (5000 lines unless
  you change it), and what you select stays selected while you scroll, also
  beyond what the window shows: Ctrl+Shift+C copies it, and so does Ctrl+C
  while something is selected. Ctrl-click a file name in any output —
  `src/main.rs:41:9`, a Python traceback — and Quark opens it there.
- **Markdown preview** (side by side or alone) and an **image viewer**.
- **An AI assistant** with its own harness: add as many OpenAI-compatible and
  Ollama servers as you like, pick from a catalogue of some three hundred
  known providers (OpenAI, OpenRouter, Moonshot AI / Kimi, DeepSeek, Mistral, Groq …),
  or sign in with your ChatGPT plan. In Agent mode it can read, search and edit
  files, run commands and check diagnostics — asking you first, if you want.
  Type `@` in a message to hand it a file or a folder and `$` to call a
  **skill**; connect **MCP servers** for more tools, or let it connect one
  itself. Give it a **goal** with `/goal` and it works until the goal is met,
  keeping a list of subtasks you can follow and handing work that stands on
  its own to **subagents**; send it messages while it works, and **steer** it
  with one when it is going the wrong way. It follows the project's
  [`AGENTS.md`][AGENTS.md convention].
- **Claude Code, Codex, OpenCode, Pi and Oh My Pi in their own harness.** If
  you use one of these coding agents, Quark finds it and adds it to the
  assistant: the agent runs as it does in your terminal, with its own tools, sign-in and
  settings, and Quark shows what it does, asks you what it asks, and lets you
  undo its edits. They are spoken to through the [Agent Client Protocol].
- **Python environments.** A project's `.venv` is found and used without
  asking for it: for imports, running, tests, debugging, the assistant and new
  terminals. Click **Python** at the right of the status bar to make one with
  uv, from a Python you have or one it downloads, and to add and remove
  packages.
- **Dependencies.** Click the language at the right of the status bar to see
  what a Rust, Go or JavaScript project depends on, and to add, remove and
  update packages with Cargo, Go, or Bun, npm, pnpm, Yarn or Deno.
- **An embedded browser** with tabs, for the web application you are working on
  and for everything else. The assistant can drive it too: open a page, click,
  type, read the console. Pin notes to what you see on the page and hand them
  to the assistant.
- **Material Design 3 Expressive**, light and dark (following your system),
  with an accent colour of your choice: six "flavours" or any colour from the
  picker. Every panel can be dragged to another side; Settings has a button to
  put them back.

![The debugger paused on a breakpoint](assets/screenshots/debug.png)

## Languages

| Language                 | Diagnostics, completion, navigation               | Formatting          | Run and test                         | Debugging             |
| ------------------------ | ------------------------------------------------- | ------------------- | ------------------------------------ | --------------------- |
| Rust                     | [rust-analyzer]                                   | rustfmt (through rust-analyzer) | Cargo                    | gdb, lldb-dap, CodeLLDB |
| Go                       | [gopls], with the checks of `go vet` and [staticcheck] as its linter | gofmt (through gopls) | `go build`, `go vet`, `go run` for every program of a module, `go test`, benchmarks | [Delve] |
| Python                   | Built in ([Ruff]'s parser, linter and type model); optionally ty, basedpyright, Pyright or python-lsp-server | Built in (Ruff's formatter) | The interpreter of your virtual environment, uv, pytest, unittest | debugpy |
| JavaScript and TypeScript | Built in ([oxc]'s parser and semantic analysis); optionally typescript-language-server, vtsls or tsgo | Built in ([Biome]'s formatter, following `.editorconfig`, Prettier or Biome settings) | Node.js and Bun, `package.json` scripts, Vitest, Jest | Built in (the runtimes' inspector protocol) |
| JSON, TOML, YAML         | Built in: highlighting by a parser of each format, and mistakes marked as you type | Built in (JSON and TOML) |                               |                       |

Wherever a Rust library does the job, Quark uses it in-process instead of
starting a program: parsing, linting, formatting, searching (ripgrep's
libraries), fuzzy matching, file watching, Git reads (gitoxide), terminal
emulation and Markdown rendering.

## Installing

Installers for Linux (AppImage, DEB, RPM), Windows (MSI) and macOS (DMG) are
attached to each [release]; those of 0.2.0 and earlier are [on
GitHub][old releases]. Quark is not signed yet, so Windows and macOS will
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
| `go`, `gopls`                | Go intelligence, linting, formatting, building, running, tests | [go.dev/dl], then `go install golang.org/x/tools/gopls@latest`. Quark also looks where `go install` puts programs (`GOBIN`, `GOPATH/bin`, `~/go/bin`) |
| `dlv` ([Delve]) 1.7.3 or newer | Debugging Go                            | `go install github.com/go-delve/delve/cmd/dlv@latest`   |
| `python3`                    | Running and testing Python                | Your package manager, or [uv]                           |
| `uv`                         | Creating Python environments, downloading versions of Python, adding packages | [uv]; your package manager may have it |
| `debugpy`                    | Debugging Python                          | `pip install debugpy` in the project's environment      |
| `node` and/or `bun`          | Running, testing and debugging JavaScript and TypeScript. Node.js runs TypeScript from version 22.18; `.jsx` and `.tsx` files are debugged with Bun | [nodejs.org], [bun.sh] |
| `pgrep` (Linux, macOS)       | Ending everything a debugged program started when a debug session stops | Part of procps, which most systems have |
| A Python language server     | Type-aware Python features beyond the built-in analysis | `uv tool install ty`, or `npm install -g pyright` |
| A TypeScript language server | Type-aware TypeScript features beyond the built-in analysis | `npm install -g typescript-language-server typescript` |
| [Ollama]                     | Running models for the assistant on your machine | [ollama.com]                                     |
| `claude` ([Claude Code]), `codex` ([Codex]), `opencode` ([OpenCode]), `pi` ([Pi]), `omp` ([Oh My Pi]) | The agents that work in their own harness, each optional. OpenCode and Oh My Pi are started directly; the others are spoken to through a small adapter, which Quark starts when it is installed and otherwise has `npx` or `bunx` fetch and run | Install and sign in to the agent as its documentation says. For the adapters, [nodejs.org] is enough; `npm install -g @agentclientprotocol/claude-agent-acp @agentclientprotocol/codex-acp pi-acp` installs them for good |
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

The debugger is chosen by what `program` is; `adapter` names one when the
choice is yours to make (`gdb`, `lldb-dap`, `codelldb`, `debugpy`, `delve`,
`node`, `bun`). For Go, `program` is the directory of a package or a `.go`
file — Delve builds it, outside your project — or an executable that is
built already, and `tests = true` debugs the package's tests instead of its
program:

```toml
[debug]
adapter = "delve"
program = "./cmd/server"
args = ["--port", "8080"]
```

## Python environments

Quark uses the environment nearest to the file you are in: a folder called
`.venv`, `venv` or `env` beside it or further up, as far as the folder that is
open. The status bar then says **Python (venv)**. An interpreter named in
**Settings → Languages** goes before any environment.

Click **Python** in the status bar, or run **Python environment** from the
command palette, to

- create `.venv` with [uv], from any version of Python that is installed or
  that uv can download, and install what `pyproject.toml` or
  `requirements.txt` lists;
- keep using the system's Python: just close the dialog;
- add and remove packages. In a project with a `pyproject.toml` they are
  written to it as well, unless you say otherwise or Poetry, PDM or Pipenv
  looks after it. A `requirements.txt` is left as it is;
- make the environment again from another version of Python.

Each of these is a `uv` command that runs in the Run log, where you can read
what it says and stop it.

New terminals, your own tasks in `.quark/tasks.toml`, the commands the
assistant runs and agents in their own harness start with the environment
active. That puts its programs before all others, so it is done only for an
environment that was made where it is now, never for one that came with a
repository. **Settings → Terminal** switches it off for terminals.

## Dependencies

Click **Rust**, **Go**, **JavaScript** or **TypeScript** in the status bar,
choose **Dependencies…** in the menu of a `Cargo.toml`, `go.mod` or
`package.json` in the Explorer, or run **Dependencies: add, remove, update**
from the command palette. The dialog lists what the project asks for with the
version in use. In a folder with several projects you choose between them; the
one of the file in view comes first.

| Project                   | Add                        | Remove                          | Update all        | Download          |
| ------------------------- | -------------------------- | ------------------------------- | ----------------- | ----------------- |
| Rust                      | `cargo add`                | `cargo remove`                  | `cargo update`    | `cargo fetch`     |
| Go                        | `go get`                   | `go get …@none`                 | `go get -u ./...` | `go mod download` |
| JavaScript and TypeScript | `bun add`, `npm install` … | `bun remove`, `npm uninstall` … | `bun update` …    | `bun install` …   |

- Several packages can be added at once, with versions as the tool writes them
  (`serde@1`, `react@19`, `golang.org/x/text@latest`), and the command from a
  package's page can be pasted whole. For Rust there is a field for features;
  the address of a Git repository or a path adds a crate from there.
- Packages can go among the development, build, optional or peer dependencies,
  where the tool knows these.
- A JavaScript project is changed with the tool its `packageManager` field or
  its lock file names; without either, with the one of the runtime in use.
- Go marks a module as indirect until something imports it. **Tidy** runs
  `go mod tidy`, which also takes out what nothing imports yet.

Each of these is a command in the Run log, where you see what it did and can
stop it. Python projects have their own dialog, described above.

## The browser

The browser panel works like any browser: click links, go back and forward,
and type an address or something to search for. Links that ask for a new window
open in a tab; a click with the middle button or with Ctrl does that for any
link. Downloads go to your downloads folder. With the keyboard in the panel,
Ctrl+T opens a tab, Ctrl+W closes it, Ctrl+Tab goes to the next, Ctrl+L goes to
the address and Ctrl+R loads the page again. (While the page itself has the
keyboard, these work on Linux; Windows and macOS keep their own.)

The addresses of the open tabs are kept in `.quark/browser.json` and come back
with the folder. The file is yours: Quark lists it in `.quark/.gitignore`. When
it was not written by Quark on your computer, its tabs are shown but their
pages load only when you ask for them.

Searches go to DuckDuckGo. **Settings → Browser** changes that, for every
folder, to Google, Brave or an engine of your own: give the address of its
results page with `%s` where the words go, such as
`https://example.org/search?q=%s`. (`bing`, `startpage` and `off` can be set
in `settings.json`, as `"browser": {"search": "bing"}`.)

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

Whatever the setting, what the assistant's file tools changed can be taken
back: a bar above the message box says how many files the last turn changed,
and **Undo** puts them back as they were before it (**Redo** brings the
changes back). Turns are undone newest first. This covers the files the
assistant edited, created, moved or deleted itself, not what a command it ran
did to others; version control is still the net under everything.

"Sign in with ChatGPT" registers Quark as your own client with OpenAI's
accounts service and uses the access your plan includes.

### How hard a model thinks

The button with the head below the message box sets the reasoning effort. It
offers the levels the chosen model has and nothing else; on **Model default**
Quark leaves the matter out of the request, and the model does as it does by
itself. The levels of a model on an Ollama server, [Ollama] on your machine
as well as Ollama Cloud, are the ones the server lists for it: named levels
such as `low`, `high` or `max`, or `none` and `on` for thinking that can only
be switched. Quark asks for them when it starts and when you test the
connection. A server that lists none, as older versions of Ollama do, leaves
you with the model's default.

### Claude Code, Codex, OpenCode, Pi and Oh My Pi, in their own harness

Quark's assistant has a harness of its own: its tools, its prompts, its way of
asking. [Claude Code], [Codex], [OpenCode], [Pi] and [Oh My Pi] come with
theirs, and if you use one of them you may want exactly that — the agent as
it behaves in your terminal, with the plan you already pay for. Quark looks
for `claude`, `codex`, `opencode`, `pi` and `omp` when it starts and adds each
one it finds to the assistant's providers; **Settings → Providers** shows what was found, in which version, and
how it is started. An agent you remove stays removed.

Such an agent is not sent requests the way a model is. Quark starts the
agent's program and speaks the [Agent Client Protocol] with it. OpenCode and
Oh My Pi speak it themselves (`opencode acp`, `omp acp`). The others have an
adapter that does: `@agentclientprotocol/claude-agent-acp` and
`@agentclientprotocol/codex-acp`, published by the protocol's project, and
[`pi-acp`][pi-acp], by an independent author. An adapter that is installed is
started directly, otherwise `npx` or `bunx` fetches and runs it, which takes a
moment the first time. Any other agent that speaks the protocol can be added
with the command that starts it.

- **Sign-in and settings are the agent's own.** Quark never sees a key: sign
  in as the agent's documentation says (`/login` in `claude`, `pi` and `omp`, `codex login`, `opencode auth login`).
  The models, the effort levels and the slash commands the message box offers
  are the ones the agent reports.
- **What it may do without asking follows your setting.** In Ask mode the
  agent is put into its planning or read-only mode; in Agent mode "Ask every
  time", "Edit files freely, ask for commands" and "Never ask" select the
  agent's matching mode (for Claude Code `default`, `acceptEdits` and
  `bypassPermissions`). What the agent still asks is answered by the same
  setting where that says yes, and put to you otherwise, with the answers
  the agent offers. OpenCode and Oh My Pi would edit files unasked by
  default; Quark starts them so that they ask.
- **Pi never asks.** It has no permissions by design, so nothing could hold it
  back in Ask mode or put its commands to you. Quark therefore sets it to work
  only in Agent mode with "Never ask", stops it when you leave that setting,
  and does not have it write commit messages.
- **Files go through Quark** where the agent supports it: it reads what is in
  your editor, unsaved changes included, and the files it writes can be
  undone with the turn, like the built-in assistant's.
- **A conversation is a session of the agent's**, taken up again after a
  restart where the agent can do that. An agent that joins a conversation
  begun with another model is told what was said in it so far.
- **You see when it compacts the conversation**: a line in the chat while the
  agent sums it up and once it has, which opens to the summary where the agent
  tells it (Claude Code, Codex and OpenCode do). Of an agent that says nothing,
  as Oh My Pi, Quark notices afterwards that its context has suddenly become
  much shorter, and says so then.
- **What goes where.** Your messages and what the agent reads go to the
  agent's own service, under its terms, not through Quark's providers.

### Project instructions: `AGENTS.md`

Quark follows the [AGENTS.md convention]: a Markdown file at the root of a
project that tells coding agents how to work there — how to build, what to
run before finishing, what never to do. The built-in assistant is given the
root file with every request (`CLAUDE.md` when there is no `AGENTS.md`) and
is told which directories have an `AGENTS.md` of their own; the moment it
touches a file below one of those, it is handed that file, because for any
file the closest `AGENTS.md` counts. What you say in the conversation
outranks all of them, and subagents get the same instructions.

Agents in their own harness read the files themselves where their harness
does (Codex, OpenCode, Pi, Oh My Pi). Claude Code reads `CLAUDE.md`; when a project has an `AGENTS.md`
that its `CLAUDE.md` does not already bring along, Quark hands it over when
the session opens. Files that Git ignores are nobody's instructions, and at
most 32 KiB of one file is passed on.

### Long conversations

When a conversation outgrows the context window of the model, the built-in
assistant leaves its oldest parts out of what it sends: first what tools
returned long ago, then the oldest exchanges. The first message and the latest
ones always stay. It does not write a summary in their place. A line in the
chat says when this begins and when a good deal more is left out; you still see
the whole conversation. An agent in its own harness has its own way of
compacting, and that is shown in the same place.

### Subagents and task lists

For work of more than a few steps the built-in assistant writes its subtasks
down: the list shows in the conversation as a checklist, and again whenever
a subtask is begun or done, while the lists it replaces fold down to their
headings. The plan of an agent in its own harness is shown the same way. A
subtask that stands on its own — a question to look into
across many files, a change that needs nothing from the others — can be
handed to a **subagent**: a second assistant with a fresh context and the
same model and tools, of which several can work at once. Only its report
comes back into the conversation; its card shows the task it was given, the
steps it took and the report. A
subagent is bound by what you allow the assistant, and since it has nobody to
ask, whatever would need your consent is refused to it.

### While it works: waiting messages and steering

You do not have to wait for the assistant to finish before you write the next
message. What you send while it works waits its turn, listed above the message
box, and is sent when the turn in progress has ended well; a waiting message
can be taken back into the box or dropped. Pressing **Steer** on one interrupts
the assistant instead: it stops what it is doing — a running command included —
and reads your message at once, told that it was interrupted, so that it
carries on with the task in the light of what you said. After a turn that
failed or that you stopped, what waits stays where it is until you send it.

### Goals: `/goal`

`/goal` followed by what has to be true keeps the assistant at work until it
is:

```text
/goal the tests pass and `cargo clippy` is clean
```

Whenever the assistant ends a turn without having said that the goal is met —
with what shows it — or that it cannot be met, Quark sends it back to work.
The bar above the message box shows the goal, the round, and how it ended.
`/goal clear` or **End goal** stops it; stopping the assistant pauses the
goal, and your next message takes it up again. Work on a goal pauses by itself
after 30 rounds, and it needs Agent mode: an assistant that cannot act cannot
get anywhere.

Working on a goal, the assistant begins by breaking it into subtasks, keeps
that list current so that you see where the work stands, hands subtasks that
stand on their own to subagents, and asks you — with [questions](#questions)
— when a decision on the way is yours to make, instead of guessing.

With an agent in its own harness the round-keeping is not Quark's: what begins with
a slash goes to the agent as it is, and an agent that has a `/goal` of its
own follows it in its own way.

### Questions

When a decision is yours to make and the assistant cannot settle it from your
request or the code, it can ask: up to four questions in one go, each with a
few options and, always, a field in which you write an answer of your own.
The turn waits for you; **Skip** leaves the decision to the assistant.

### After closing Quark

The conversation that was open comes back with its folder. If Quark was closed
while the assistant was working, the work is taken up again where it stopped:
the model is told that what was under way was cut off and to check before
relying on it, and what it may do without asking stays as you set it.
**Settings → Assistant → Take up interrupted work** switches this off.

### Notes on a page

In the browser panel, the comment button lets you click anything on the page
and pin a note to it: "make this blue", "this label is wrong". The notes are
listed in the panel, numbered like their marks on the page, and **Send to the
assistant** hands them over with your next message, each with the element it
is pinned to and a CSS selector that finds it. While notes are being taken,
clicks on the page pin notes instead of doing what clicks do; Escape ends it.

### Commit messages

The sparkle in the commit message box of the Source Control panel asks the
model chosen in the Assistant panel to write the message. It is sent what the
commit would record — the staged changes, or every change to a tracked file
when nothing is staged — as a diff of at most some fifty thousand characters
(lock files and other generated files are named without their lines), and the
subjects of the repository's latest commits, whose style it is asked to keep.
Nothing is committed: the message appears in the box for you to read and
change, and pressing the button again while it writes stops it.

Quark does not sign the model's name under your commits unless you ask it
to. **Settings → Source control → Credit the model** ends the messages the
assistant writes — these, and those of commits it makes itself in Agent mode
— with a line such as `Co-Authored-By: GPT-5`. The line is yours to change;
`{model}` stands for the model's name, and hosting sites show a co-author
only when an address follows it:

```text
Co-Authored-By: {model} <noreply@example.com>
```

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
| `quark-syntax`   | Incremental syntax highlighting; TOML, YAML and JSON through parsers |
| `quark-editor`   | The editing model: rope buffer, cursors, undo, find, snippets        |
| `quark-theme`    | Material Design 3 colour schemes from an accent colour               |
| `quark-proc`     | Finding tools and starting processes                                 |
| `quark-core`     | Files, project detection, file watching, search, settings            |
| `quark-term`     | Pseudo-terminals                                                     |
| `quark-run`      | Build and run detection, `.quark/tasks.toml`, the test explorer      |
| `quark-git`      | Source control                                                       |
| `quark-analysis` | Native Python and JavaScript/TypeScript analysis; JSON, TOML and YAML checks |
| `quark-lang`     | Documents, the language server client, the facade over native analysis |
| `quark-debug`    | Debug Adapter Protocol client (gdb, LLDB, debugpy, Delve); inspector bridge for Node.js and Bun |
| `quark-ai`       | The assistant's harness: providers, sessions, tools, subagents, skills, MCP servers, the agent loop; the Agent Client Protocol client for agents with a harness of their own |
| `src-tauri`      | The desktop shell: commands that forward to the crates above         |
| `src-ui`         | The interface (Leptos, compiled to WebAssembly)                      |

The rules of the project — above all, no JavaScript in the interface — are in
[`AGENTS.md`](AGENTS.md).

## What has been tested

Quark is developed on Linux, and that is where it has been exercised: the
crates have more than a thousand tests, among them end-to-end tests against
the real rust-analyzer, gopls, gdb, Delve, Node.js and debugpy, and `go test`
itself. The parsers behind the highlighting of TOML, YAML and JSON were fed
750,000 damaged documents without one of them failing. The application itself has
been driven on Linux through WebDriver, with real input against the real
backend: editing with rust-analyzer, building and running, the test explorer,
a debugging session with gdb, a Go module with gopls, `go test` and a
debugging session with Delve, committing, the terminal, the assistant against
an OpenAI-compatible server — its subagents, task lists, goals and questions
included — and the browser pane. The assistant's `@` and `$`
completion, its skills and its MCP servers were driven the same way, against
MCP servers started as programs; servers reached over HTTP are covered by the
crate's tests, for the current protocol (2026-07-28) and the ones before it.
The Agent Client Protocol client is tested against a scripted agent, and it
was tried in the application with Claude Code, Codex, OpenCode, Pi and Oh My
Pi, on Linux — the last three against a scripted model; other agents that
speak the protocol have not been tried.

The tests run on Linux, macOS and Windows on every change, and have to pass
on all three. On the Windows machines that includes the end-to-end tests with
rust-analyzer, Node.js and debugpy; GDB is left out there, because it
cannot read the debug information the MSVC toolchain writes (LLDB can, and is
what Quark prefers on Windows).

**Windows and macOS** builds are produced and tested by CI, but have not been
used day to day. **Android and iOS** are not part of a release and are built
by hand: an IDE that starts compilers, debuggers and language servers has little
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
and never commit it.

## Bundled work and thanks

- The typeface is [Recursive] (SIL Open Font License 1.1), and the icons are a
  subset of Google's [Material Symbols] (Apache License 2.0). Both are in
  `src-ui/assets/fonts/` with their licences.
- The provider catalogue in `quark-ai/presets/` is generated from
  [opencode]'s snapshot of [models.dev] (MIT License); see the README there.
- The "official" Rust libraries for the model APIs are the community's:
  [async-openai] and [ollama-rs]. Neither OpenAI nor Ollama publishes a Rust
  SDK of its own. MCP servers are spoken to through the protocol's official
  Rust SDK, [rmcp] (Apache License 2.0), and agents through the Agent Client
  Protocol's, [agent-client-protocol] (Apache License 2.0).
- The marks shown beside Claude Code, Codex, OpenCode and Pi are from
  [Simple Icons] (CC0 1.0). The names and logos are their owners' trademarks; they are shown to
  say which agent an entry starts, and Quark is not affiliated with or
  endorsed by Anthropic, OpenAI or the makers of the other agents.
- TOML, YAML and JSON are read by [toml_parser] (the parser of the `toml`
  crate), [saphyr-parser] and [jsonc-parser] (MIT License; the first two
  alternatively under the Apache License 2.0).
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
[gopls]: https://go.dev/gopls/
[staticcheck]: https://staticcheck.dev/
[Delve]: https://github.com/go-delve/delve
[go.dev/dl]: https://go.dev/dl/
[Ruff]: https://docs.astral.sh/ruff/
[oxc]: https://oxc.rs/
[Biome]: https://biomejs.dev/
[gitoxide]: https://github.com/GitoxideLabs/gitoxide
[uv]: https://docs.astral.sh/uv/
[Model Context Protocol]: https://modelcontextprotocol.io/
[rmcp]: https://github.com/modelcontextprotocol/rust-sdk
[Agent Client Protocol]: https://agentclientprotocol.com/
[agent-client-protocol]: https://crates.io/crates/agent-client-protocol
[AGENTS.md convention]: https://agents.md/
[Claude Code]: https://claude.com/claude-code
[Codex]: https://developers.openai.com/codex
[OpenCode]: https://opencode.ai/
[Pi]: https://pi.dev/
[Oh My Pi]: https://github.com/can1357/oh-my-pi
[pi-acp]: https://github.com/svkozak/pi-acp
[Simple Icons]: https://simpleicons.org/
[toml_parser]: https://crates.io/crates/toml_parser
[saphyr-parser]: https://crates.io/crates/saphyr-parser
[jsonc-parser]: https://crates.io/crates/jsonc-parser
[Ollama]: https://ollama.com/
[ollama.com]: https://ollama.com/
[git-scm.com]: https://git-scm.com/
[nodejs.org]: https://nodejs.org/
[bun.sh]: https://bun.sh/
[release]: https://git.novora.ai/james/Quark/-/releases
[old releases]: https://github.com/JamesClarke7283/Quark/releases
[Tauri prerequisites]: https://v2.tauri.app/start/prerequisites/
[Recursive]: https://www.recursive.design/
[Material Symbols]: https://fonts.google.com/icons
[opencode]: https://github.com/anomalyco/opencode
[models.dev]: https://models.dev/
[async-openai]: https://crates.io/crates/async-openai
[ollama-rs]: https://crates.io/crates/ollama-rs
