<p align="center">
  <img src="docs/assets/logo.png" alt="lazymise logo" width="680" />
</p>

<h1 align="center">lazymise</h1>

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

A Vim-first, lazygit-inspired terminal workbench for [`mise`](https://mise.jdx.dev/) — uniting **Tasks**, **Tools**, **Env**, **Config & Health**, and **Command Log & Jobs** in one non-blocking TUI deeply aligned with `mise`'s official roadmap.

## Screenshots

### Tasks Workbench & Live Command Log

![lazymise Tasks Workbench](docs/assets/screenshot-tasks.png)

### Tools Management, Filtered Metadata & Context-Aware Footer

![lazymise Tools Management](docs/assets/screenshot-tools.png)

## Layout Overview

On wide terminals (`>= 96` columns), `lazymise` renders a 5-panel workbench with a left accordion sidebar (36%), a multi-subview detail pane (64%), and a toggleable bottom Command Log & Jobs drawer. Zoom any focused pane with `+` / `_` (`Normal` ↔ `Half` ↔ `Full`), or work seamlessly on narrow terminals (`< 96` columns) where the sidebar degrades to compact `1-5` header badges.

```text
┌─ lazymise │ ~/workspace/repo │ ENV:[default] │ [⠋ outdated] ─────── [+:zoom ?:help] ─┐
│┌─[1] TASKS (12 • 1 running)────┐┌─[Spec]  Output   Deps   History ─── [ ] switch ───┐│
││ ▾ [root] (4)                  ││ NAME     check                                    ││
││   ● check   [1.2s]            ││ SCOPE    workspace   CACHE: off                   ││
││   ✓ test    [0.8s • 14 runs]  ││ SOURCE   mise.toml                                ││
││   ✓ build   [2.1s]            ││ ───────────────────────────────────────────────── ││
││ ▸ exp (5)                     ││ SCRIPT / COMMAND (cached, zero render I/O)        ││
││ ▸ [global] (3)                ││ ...                                               ││
│└───────────────────────────────┘│                                                   ││
│┌─[2] TOOLS (8 • ↑2 • ⚠1 CVE)───┐│                                                   ││
││ ✓ rust 1.90.0  ↑ node 22→23   ││                                                   ││
│└───────────────────────────────┘│                                                   ││
│┌─[3] ENV (24 • 3 redacted)─────┐│                                                   ││
││ OUT_DIR, RUST_LOG, 🔒TOKEN... ││                                                   ││
│└───────────────────────────────┘│                                                   ││
│┌─[4] CONFIG & HEALTH (3 • 1W)──┐│                                                   ││
││ ✓ mise.toml  ⚠ doctor:1 warn  ││                                                   ││
│└───────────────────────────────┘└───────────────────────────────────────────────────┘│
│┌─[5] COMMAND LOG & JOBS (@:toggle) ─ 1 running ─────────────────────────────────────┐│
││ 13:20:04  ⠋ RUN  [USR] mise run check              [1.2s] (K:kill  Enter:inspect)  ││
││ 13:19:50  ✓ 0    [INT] mise outdated --json        [0.37s]                         ││
│└────────────────────────────────────────────────────────────────────────────────────┘│
│ Enter:run  A:args  f:force  w:watch │ x:menu  /:filter  E:env  ::palette  ?:help  q:quit │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

## Five Panels & Sub-Views

| Panel | Key | Left List / Accordion Card | Right Pane Sub-Views (`[` / `]`) |
| --- | :---: | --- | --- |
| **Tasks** | `1` | Collapsible namespace / monorepo tree with run status, history duration, cache (`⚡`), and `#tag` badges | `Spec` · `Output` (live ANSI) · `Deps` · `History` |
| **Tools** | `2` | Installed & configured tools with 5-scope filter (`All`/`Active`/`Project`/`Missing`/`Prunable`), outdated arrows, and CVE badges | `Details` · `Outdated` · `Audit` (OSV.dev) · `Lock` |
| **Env** | `3` | Environment variables with 6-source filter (`All`/`Project`/`Local`/`Global`/`Tool`/`Redacted`) and secret lock badges | `Value & Source` · `PATH` · `Vars` |
| **Config & Health** | `4` | Active config hierarchy chain with `[TRUSTED]` / `[UNTRUSTED]` / `[OVR]` status and diagnostic counts | `File & Explain` · `Doctor` · `Settings` · `Daemons & Deps` |
| **Command Log & Jobs** | `5` | Live background jobs & transparent `mise` CLI audit log (toggle drawer with `@`) | Full ANSI job output & command details |

## Highlights

- **Zero-Blocking Async Loading**: Renders the first frame immediately without blocking on subprocesses; Tier-1 hot domains (`Tasks`, `Tools`, `Env`, `Config`, `Templates`) fan out in parallel while Tier-2 domains (`Registry`, `Outdated`, `Doctor`, `Audit`, `Lock`, `Settings`, `Daemons`, `Deps`) load in the background or on demand with generation-based stale-response cancellation and blocking event waits when idle.
- **`MISE_ENV` Profile Switching (`E`)**: Auto-discovers workspace `mise.<env>.toml` profiles (or accepts comma-separated profiles like `dev,local`), displays an interactive `ENV:[profile]` header badge, and injects `-E <profile>` consistently across all queries and commands.
- **Instant Registry Search & Install (`2` → `a`)**: Fuzzy-search `mise`'s 1,079+ tool registry in memory, pick a version from asynchronous `mise ls-remote`, choose project or global scope, and confirm the exact `mise use` command before running.
- **Supply-Chain Security & Lockfiles**: Run OSV.dev CVE audits (`mise audit --json`), upgrade vulnerable tools (`mise upgrade --vulnerable`), inspect `mise lock --dry-run` diffs, and update `mise.lock` with explicit confirmation.
- **Task Workflows & Monorepo Support**: Non-blocking background execution by default on `Enter` (with live top-right header status badges and streaming ANSI output), optional foreground interactive TTY handoff (`T`, with RAII terminal restoration and `$EDITOR` shell-word parsing), interactive `#USAGE` (`usage_spec`) forms (`A`, with boolean toggles, choice pickers, and recent args recall), `--force` runs (`f`), background `mise watch` (`w` with `watchexec` detection), `mise tasks validate` (`v`), hidden tasks (`H`), and monorepo `--all` discovery (`M`).
- **Environment Governance**: Combines `mise env --redacted --json` with heuristic secret detection; masks sensitive values by default, reveals with `S` (auto-re-masks after 30s), warns when copying secrets, and edits via `mise set` / `mise unset` (with source-file auto-detection and automatic `mise.local.toml` routing for sensitive keys).
- **Config Governance & Scaffolding**: Inline `mise config explain` diagnostics, structured `mise doctor` dashboard, searchable `mise settings`, experimental `[daemons]` & `[deps]` management, plus a visual **Template Scaffold** modal (auto-opened on global `new` task or via `g` Generate & Scaffold) with a live template file tree, simultaneous `↑/↓` template switching while typing, and instant target-directory validation alongside all 7 official `mise generate` targets.
- **Multi-Job Process Management & ANSI Rendering**: Unique `JobId` isolation, Unix process-group termination (`SIGTERM` → `SIGKILL` with cleanup on exit and quit-confirmation guard), `\r` progress overwrite, and zero-dependency 16/256/TrueColor ANSI SGR rendering.
- **Safe Version-Level Uninstall vs. Config Removal (`d`)**: In `[2] TOOLS`, pressing `d` on an inactive, unreferenced, or prunable version runs `mise uninstall <tool>@<version>` without touching `mise.toml`; pressing `d` on an active configured tool runs `mise unuse <tool>` with an explicit config-path confirmation prompt.
- **Zero-Memory-Burden Discovery & Context-Aware 80/20 Footer**: Single-source-of-truth keymap powering a dynamic footer bar that adapts to the active panel, sub-view, and highlighted item (separating context actions and global shortcuts with `│` while preserving `x:menu ?:help q:quit` on narrow terminals), plus searchable/executable `?` Help, contextual `x` Action Menu, `:` / `Ctrl-p` Command Palette, and full mouse support (click panels/sub-tabs/profile badge, double-click primary actions, hover wheel scroll, [wheel navigation in task forms](docs/design.md#unified-keymap--overlays)).
- **Accessible Terminal Aesthetics**: Transparent canvas, `NO_COLOR` / `CLICOLOR=0` / `TERM=dumb` and 256/16-color degradation, non-color redundant status glyphs, compact filtered tool `OPTIONS` metadata, and `unicode-width`-safe CJK/Emoji truncation.

## Installation & Quick Start

Building from source requires Rust `1.88+`. Start lazymise directly in an interactive terminal with `mise` on `PATH`. Tasks launched from lazymise inherit `LAZYMISE_NESTED=1`, which prevents them from opening another lazymise session.

```bash
# Install from source via mise
mise run install

# Or directly with Cargo
cargo install --path . --locked
```

### CLI Usage

```bash
lazymise                          # Launch in current directory on the Tasks panel
lazymise -C /path/to/repo         # Inspect a specific directory (long flag: --dir)
lazymise -E dev                   # Start with MISE_ENV=dev (long flag: --env)
lazymise -E dev,local -t tools    # Start with combined profile on the Tools panel
lazymise --tab config             # Start on Config & Health (legacy alias: --tab templates)
lazymise --tab jobs               # Start focused on Command Log & Jobs
lazymise stats                    # View global & per-project usage frequency report (--cwd, --project <DIR>, --json, --reset)
```

| Flag | Values / Default | Description |
| --- | --- | --- |
| `-C`, `--dir <DIR>` | Current directory | Working directory to inspect |
| `-E`, `--env <ENV>` | None (`default`) | Initial `MISE_ENV` profile (e.g. `dev`, `prod`, or `dev,local`) |
| `-t`, `--tab <TAB>` | `tasks` \| `tools` \| `env` \| `config` \| `jobs` (default: `tasks`) | Initial panel to focus (`templates` accepted as an alias for `config`) |
| `-h`, `--help` | — | Print CLI help |
| `-V`, `--version` | — | Print version |

## Keybindings

Normal-mode keybindings and aliases are defined in a single typed registry ([`src/app/keymap.rs`](src/app/keymap.rs)) that drives dispatch, footer hints, `?` Help, `x` Context Menu, and `:` Command Palette.

### Global

| Key | Action |
| --- | --- |
| `1` / `2` / `3` / `4` / `5` | Switch active panel (`Tasks` / `Tools` / `Env` / `Config & Health` / `Jobs & Log`) <!-- key:FocusPanel(Tasks),FocusPanel(Tools),FocusPanel(Env),FocusPanel(Config),FocusPanel(Jobs) --> |
| `j` (`↓`) / `k` (`↑`) | Move cursor or scroll detail down / up <!-- key:MoveDown,MoveUp --> |
| `gg` (`Home`) / `G` (`End`) | Jump to top / bottom (`g` opens Generate on Config; `Home` works everywhere) <!-- key:MoveTop,MoveBottom --> |
| `Ctrl-d` (`PgDn`) / `Ctrl-u` (`PgUp`) | Scroll half-page down / up <!-- key:HalfPageDown,HalfPageUp --> |
| `h` (`←`) / `l` (`→`) / `Tab` / `Shift-Tab` | Switch focus between Sidebar, Main detail, and Log drawer (`h`/`l` also fold/unfold Tasks groups) <!-- key:FocusLeft,FocusRight,CycleFocusNext,CycleFocusPrev --> |
| `[` / `]` | Switch right pane sub-view <!-- key:PrevSubView,NextSubView --> |
| `+` (`=`) / `_` (`-`) | Zoom screen in / out (`Normal` ↔ `Half` ↔ `Full`) <!-- key:ZoomIn,ZoomOut --> |
| `@` | Cycle Command Log & Jobs drawer (`Hidden` → `Compact` → `Expanded`) <!-- key:ToggleLogPanel --> |
| `/` | Fuzzy filter current panel (`Enter` apply, `Esc` clear) <!-- key:OpenFilter --> |
| `Esc` | Clear active filter or close overlay <!-- key:ClearFilter --> |
| `x` | Open context action menu for current selection <!-- key:OpenContextMenu --> |
| `:` or `Ctrl-p` | Open global Command Palette <!-- key:OpenCommandPalette --> |
| `E` | Switch active `MISE_ENV` (`-E`) profile <!-- key:OpenProfileSwitcher --> |
| `R` | Reload `mise` state asynchronously <!-- key:ReloadAll --> |
| `r` | Re-run last executed task (or selected command in Jobs & Log) <!-- key:RerunLastTask --> |
| `?` | Open searchable keybindings help (`Enter` executes highlighted action) <!-- key:OpenHelp --> |
| `q` / `Ctrl-c` | Quit (`q` prompts if jobs are running; double `Ctrl-c` within 3s force-quits) <!-- key:Quit,ForceQuit --> |
| `;` | Avy-style jump hints (`a` / `s` / `d` / `f` sub-views, `1`–`5` panels, `e` env profile, one- or two-letter labels for visible rows) <!-- key:OpenJumpHints --> |

### Panel `[1]` Tasks

In Tasks, `r` repeats the last task run in this session. In Jobs, it repeats the selected run. Ordinary tasks reuse their arguments and `--force` setting. They keep the original execution mode unless the task now requires a foreground TTY. Switching `MISE_ENV` profiles disables replay of earlier task runs.

- If any argument was masked or is now sensitive, `r` stops before launching the task. Select the task in Tasks and press `A` to re-enter the arguments.
- If the global `new` task now uses templates, choose a template, enter a project name and confirm, even if the original run used plain arguments. If no templates remain after a template run, use `A` in Tasks.
- If prompted to wait for task, Env or template data, press `r` again after loading finishes. If Env fails to load, press `R` to reload or use `A` in Tasks.

| Key | Action |
| --- | --- |
| `Enter`, `b` | Run task in background with live ANSI output & top-right status; interactive/raw tasks run in foreground TTY (or fold group; auto-opens args form if required) <!-- key:TaskRunBackground --> |
| `T` | Run task in foreground interactive TTY <!-- key:TaskRunForeground --> |
| `A` | Run task with arguments / `#USAGE` flags form <!-- key:TaskRunWithArgs --> |
| `f` | Run task with `--force` (bypass `sources`/`outputs` cache) <!-- key:TaskRunForce --> |
| `w` | Watch task via `mise watch -t <task>` <!-- key:TaskWatch --> |
| `Space` or `za` | Fold / unfold task namespace group <!-- key:TaskToggleFold --> |
| `H` | Toggle hidden tasks (`--hidden`) <!-- key:TaskToggleHidden --> |
| `M` | Toggle monorepo all subpackage tasks (`--all`) <!-- key:TaskToggleMonorepoAll --> |
| `v` | Validate tasks (`mise tasks validate`) <!-- key:TaskValidate --> |
| `e` | Edit task source file in `$EDITOR` (fallback `$VISUAL`, default `nvim`) <!-- key:TaskEditSource --> |
| `y` | Copy `mise run <task>` command to clipboard <!-- key:TaskCopyCommand --> |
| `F` | Toggle auto-follow tailing in `Output` view <!-- key:TaskToggleAutoFollow --> |
| `K` | Terminate the process group of the selected task’s latest job if it is running. No fallback to another job <!-- key:JobKillSelected --> |

### Panel `[2]` Tools

| Key | Action |
| --- | --- |
| `a` | Search `mise` registry and add tool (`mise use`) <!-- key:ToolOpenRegistry --> |
| `i` | Install configured tools (`mise install`) <!-- key:ToolInstallAll --> |
| `u` | Upgrade selected tool (`mise upgrade <tool>`) <!-- key:ToolUpgradeSelected --> |
| `U` | Upgrade all outdated tools (`mise upgrade`) <!-- key:ToolUpgradeAll --> |
| `V` | Upgrade vulnerable tools (`mise upgrade --vulnerable`) <!-- key:ToolUpgradeVulnerable --> |
| `d` | Uninstall selected inactive/old version (`mise uninstall <tool>@<ver>`) or remove active tool from config (`mise unuse <tool>`) <!-- key:ToolRemoveSelected --> |
| `p` | Prune unused tool versions (`mise prune`) <!-- key:ToolPrune --> |
| `L` | Preview `mise lock --dry-run` (apply `mise lock` via `x` menu) <!-- key:ToolLockPreview --> |
| `A` | Run OSV.dev security audit (`mise audit --json`) <!-- key:ToolRunAudit --> |
| `O` | Refresh outdated tools check (`mise outdated --json`) <!-- key:ToolRefreshOutdated --> |
| `f` | Cycle tool scope (`All` / `Active` / `Project` / `Missing` / `Prunable`) <!-- key:ToolCycleScope --> |
| `o` | Open tool homepage or release URL in browser <!-- key:ToolOpenUrl --> |
| `e` | Edit source `mise.toml` for selected tool <!-- key:ToolEditSource --> |

### Panel `[3]` Env

| Key | Action |
| --- | --- |
| `a` | Add new environment variable (`mise set`) <!-- key:EnvAddNew --> |
| `e` | Edit selected environment variable (`mise set`) <!-- key:EnvAddOrEdit --> |
| `d` | Unset selected environment variable (`mise unset`) <!-- key:EnvUnset --> |
| `S` | Toggle reveal secret value (auto-re-masks in 30s) <!-- key:EnvToggleReveal --> |
| `y` | Copy environment variable value to clipboard <!-- key:EnvCopyValue --> |
| `Y` | Copy `KEY=VALUE` pair to clipboard <!-- key:EnvCopyPair --> |
| `f` | Cycle env source filter (`All` / `Project` / `Local` / `Global` / `Tool` / `Redacted`) <!-- key:EnvCycleFilter --> |

### Panel `[4]` Config & Health

| Key | Action |
| --- | --- |
| `Enter`, `e` | Edit selected config file in `$EDITOR` <!-- key:ConfigEditSelected --> |
| `t` | Trust / untrust selected config (`mise trust` / `--untrust`) <!-- key:ConfigToggleTrust --> |
| `F` | Format `mise.toml` (`mise fmt`) <!-- key:ConfigFormat --> |
| `D` | Refresh `mise doctor --json` diagnostics <!-- key:ConfigRefreshDoctor --> |
| `g` | Open Generate & Scaffold menu (`mise generate` + custom templates) <!-- key:ConfigOpenGenerate --> |
| `s` | Start / stop selected daemon (in `Daemons & Deps` sub-view) <!-- key:DaemonToggleSelected --> |
| `S` | Sync project dependencies (`mise deps`) <!-- key:DepsSync --> |

*(Additional doctor & service actions such as `mise reshim`, `mise doctor project`, and daemon restart are available in the `x` Context Menu.)*

### Panel `[5]` Jobs & Command Log

| Key | Action |
| --- | --- |
| `Enter` | Inspect selected job output in main pane <!-- key:JobInspect --> |
| `K` | Terminate the process group of the job linked to the selected log entry if it is running. No fallback to another job <!-- key:JobKillSelected --> |
| `r` | Re-run the selected command <!-- key:JobRerunSelected --> |
| `y` | Copy exact CLI command to clipboard <!-- key:JobCopyCommand --> |
| `c` | Clear completed entries from Command Log <!-- key:JobClearFinished --> |
| `i` | Toggle showing internal read/refresh `mise` commands <!-- key:ToggleInternalCommands --> |
| `F` | Toggle auto-follow tailing in job output <!-- key:JobToggleAutoFollow --> |

## Development

All repeatable workflows are exposed via [`mise.toml`](mise.toml). Development checks use the pinned Rust toolchain and Python 3 (standard library only):

```bash
mise tasks        # List all project tasks
mise run dev      # Run lazymise in debug mode (cargo run --locked)
mise run check    # Full local/CI gate: tidy, formatting, tests, clippy, release build, size and PTY smoke
mise run install  # Build release binary and install to ~/.cargo/bin
```

CI runs the same gate on macOS arm64 and Linux x86_64. Release size budgets live in [`.mise/release-budgets.json`](.mise/release-budgets.json); an uncalibrated target prints its measured bytes and fails closed. Configure the two required merge checks on `main`: `check (aarch64-apple-darwin)` and `check (x86_64-unknown-linux-gnu)`.

For interface conventions, color degradation, layout rules, guardrails, and concurrency architecture, see [`docs/design.md`](docs/design.md).
