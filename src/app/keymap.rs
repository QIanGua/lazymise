use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::action::{Action, ConfigSubView, FocusArea, Panel, TaskSubView, ToolScope, ToolSubView};
use crate::app::state::{AppState, MenuItem};
use crate::model::fuzzy::fuzzy_match;

#[derive(Debug, Clone)]
struct PaletteEntry {
    order: usize,
    label: &'static str,
    description: &'static str,
    command_preview: Option<&'static str>,
}

/// A normal-mode action with its key sequences and display metadata.
#[derive(Debug, Clone)]
pub struct KeyBinding {
    pub key_display: String,
    pub keys: Vec<KeySequence>,
    primary_display: String,
    palette: Option<PaletteEntry>,
    pub label: &'static str,
    pub description: &'static str,
    pub scope: KeyScope,
    pub action: Action,
    pub show_in_footer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyScope {
    Global,
    Panel(Panel),
}

impl KeyScope {
    pub fn section_title(self) -> &'static str {
        match self {
            KeyScope::Global => "GLOBAL",
            KeyScope::Panel(Panel::Tasks) => "TASKS [1]",
            KeyScope::Panel(Panel::Tools) => "TOOLS [2]",
            KeyScope::Panel(Panel::Env) => "ENV [3]",
            KeyScope::Panel(Panel::Config) => "CONFIG & HEALTH [4]",
            KeyScope::Panel(Panel::Jobs) => "JOBS & LOG [5]",
        }
    }
}

/// Context used when resolving a key event or querying visible footer hints.
#[derive(Debug, Clone, Copy)]
pub struct KeyContext {
    pub panel: Panel,
    pub focus: FocusArea,
}

impl KeyContext {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            panel: state.active_panel,
            focus: state.focus,
        }
    }

    pub fn effective_panel(self) -> Panel {
        if self.focus == FocusArea::Log {
            Panel::Jobs
        } else {
            self.panel
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyStroke {
    code: KeyCode,
    control: bool,
}

impl KeyStroke {
    fn from_event(key: KeyEvent) -> Option<Self> {
        // Terminal backends may report SHIFT alongside already-shifted characters/BackTab.
        let modifiers = key.modifiers - KeyModifiers::SHIFT;
        if modifiers != KeyModifiers::NONE && modifiers != KeyModifiers::CONTROL {
            return None;
        }
        Some(Self {
            code: key.code,
            control: modifiers == KeyModifiers::CONTROL,
        })
    }

    fn display(self) -> String {
        let label = match self.code {
            KeyCode::Char(' ') => "Space".into(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::BackTab => "Shift-Tab".into(),
            KeyCode::Enter => "Enter".into(),
            KeyCode::PageUp => "PgUp".into(),
            KeyCode::PageDown => "PgDn".into(),
            KeyCode::Up => "↑".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right => "→".into(),
            other => other.to_string(),
        };
        if self.control {
            format!("Ctrl-{label}")
        } else {
            label
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySequence {
    first: KeyStroke,
    second: Option<KeyStroke>,
    except_panel: Option<Panel>,
}

impl KeySequence {
    pub fn display(self) -> String {
        let first = self.first.display();
        self.second.map_or(first.clone(), |second| {
            format!("{first}{}", second.display())
        })
    }

    fn available(self, panel: Panel) -> bool {
        self.except_panel != Some(panel)
    }

    fn menu_stroke(self, panel: Panel) -> Option<KeyStroke> {
        let KeyCode::Char(c) = self.first.code else {
            return None;
        };
        (self.available(panel)
            && self.second.is_none()
            && !self.first.control
            && !matches!(c, 'j' | 'k' | 'q' | 'x'))
        .then_some(self.first)
    }
}

fn stroke(code: KeyCode) -> KeyStroke {
    KeyStroke {
        code,
        control: false,
    }
}
fn key(code: KeyCode) -> KeySequence {
    KeySequence {
        first: stroke(code),
        second: None,
        except_panel: None,
    }
}
fn ch(c: char) -> KeySequence {
    key(KeyCode::Char(c))
}
fn ctrl(c: char) -> KeySequence {
    KeySequence {
        first: KeyStroke {
            code: KeyCode::Char(c),
            control: true,
        },
        second: None,
        except_panel: None,
    }
}
fn chord(a: char, b: char) -> KeySequence {
    KeySequence {
        first: stroke(KeyCode::Char(a)),
        second: Some(stroke(KeyCode::Char(b))),
        except_panel: None,
    }
}
fn except(mut sequence: KeySequence, panel: Panel) -> KeySequence {
    sequence.except_panel = Some(panel);
    sequence
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PendingChord {
    #[default]
    None,
    Prefix(KeyStroke),
}

fn binding(
    scope: KeyScope,
    action: Action,
    keys: Vec<KeySequence>,
    label: &'static str,
    description: &'static str,
    show_in_footer: bool,
) -> KeyBinding {
    // The complete alias list shown by Help is derived from dispatchable sequences.
    let key_display = keys
        .iter()
        .map(|k| k.display())
        .collect::<Vec<_>>()
        .join("/");
    let primary_display = keys.first().map(|k| k.display()).unwrap_or_default();
    KeyBinding {
        key_display,
        keys,
        primary_display,
        palette: None,
        label,
        description,
        scope,
        action,
        show_in_footer,
    }
}

impl KeyBinding {
    fn in_palette(
        mut self,
        order: usize,
        label: &'static str,
        description: &'static str,
        command_preview: Option<&'static str>,
    ) -> Self {
        self.palette = Some(PaletteEntry {
            order,
            label,
            description,
            command_preview,
        });
        self
    }

    fn applies(&self, panel: Panel) -> bool {
        self.scope == KeyScope::Global || self.scope == KeyScope::Panel(panel)
    }
    fn primary_hint(&self) -> &str {
        &self.primary_display
    }
}

struct KeyRegistry {
    normal: Vec<KeyBinding>,
    menu_only: [(Panel, KeyStroke, Action); 2],
}

fn key_registry() -> &'static KeyRegistry {
    static REGISTRY: std::sync::LazyLock<KeyRegistry> = std::sync::LazyLock::new(|| {
        use KeyCode::*;
        use KeyScope::{Global, Panel as Scoped};
        let normal = vec![
            binding(
                Global,
                Action::OpenJumpHints,
                vec![ch(';')],
                "jump",
                "Avy-style jump hints for sub-views, panels, and visible rows",
                true,
            ),
            binding(
                Global,
                Action::FocusPanel(Panel::Tasks),
                vec![ch('1')],
                "panel",
                "Switch to Tasks",
                false,
            )
            .in_palette(0, "Panel: Tasks", "Focus Tasks tree & DAG inspector", None),
            binding(
                Global,
                Action::FocusPanel(Panel::Tools),
                vec![ch('2')],
                "panel",
                "Switch to Tools",
                false,
            )
            .in_palette(
                1,
                "Panel: Tools",
                "Focus Tools manager, Outdated, Audit & Lock",
                None,
            ),
            binding(
                Global,
                Action::FocusPanel(Panel::Env),
                vec![ch('3')],
                "panel",
                "Switch to Env",
                false,
            )
            .in_palette(
                2,
                "Panel: Env",
                "Focus Environment variables, PATH & Vars",
                None,
            ),
            binding(
                Global,
                Action::FocusPanel(Panel::Config),
                vec![ch('4')],
                "panel",
                "Switch to Config & Health",
                false,
            )
            .in_palette(
                3,
                "Panel: Config & Health",
                "Focus Config hierarchy, Doctor, Settings & Services",
                None,
            ),
            binding(
                Global,
                Action::FocusPanel(Panel::Jobs),
                vec![ch('5')],
                "panel",
                "Switch to Jobs & Log",
                false,
            )
            .in_palette(
                4,
                "Panel: Jobs & Command Log",
                "Focus live background jobs & command audit log",
                None,
            ),
            binding(
                Global,
                Action::MoveDown,
                vec![ch('j'), key(Down)],
                "down",
                "Move cursor or scroll down",
                false,
            ),
            binding(
                Global,
                Action::MoveUp,
                vec![ch('k'), key(Up)],
                "up",
                "Move cursor or scroll up",
                false,
            ),
            binding(
                Global,
                Action::MoveTop,
                vec![except(chord('g', 'g'), Panel::Config), key(Home)],
                "top",
                "Jump to top (gg outside Config; Home everywhere)",
                false,
            ),
            binding(
                Global,
                Action::MoveBottom,
                vec![ch('G'), key(End)],
                "bottom",
                "Jump to bottom",
                false,
            ),
            binding(
                Global,
                Action::HalfPageDown,
                vec![ctrl('d'), key(PageDown)],
                "page down",
                "Scroll half-page down",
                false,
            ),
            binding(
                Global,
                Action::HalfPageUp,
                vec![ctrl('u'), key(PageUp)],
                "page up",
                "Scroll half-page up",
                false,
            ),
            binding(
                Global,
                Action::FocusLeft,
                vec![ch('h'), key(Left)],
                "left",
                "Focus left sidebar / fold group",
                false,
            ),
            binding(
                Global,
                Action::FocusRight,
                vec![ch('l'), key(Right)],
                "right",
                "Focus right detail / unfold group",
                false,
            ),
            binding(
                Global,
                Action::CycleFocusNext,
                vec![key(Tab)],
                "next pane",
                "Cycle focus forward",
                false,
            ),
            binding(
                Global,
                Action::CycleFocusPrev,
                vec![key(BackTab)],
                "prev pane",
                "Cycle focus backward",
                false,
            ),
            binding(
                Global,
                Action::PrevSubView,
                vec![ch('[')],
                "prev view",
                "Switch to previous sub-view",
                false,
            ),
            binding(
                Global,
                Action::NextSubView,
                vec![ch(']')],
                "next view",
                "Switch to next sub-view",
                false,
            ),
            binding(
                Global,
                Action::ZoomIn,
                vec![ch('+'), ch('=')],
                "zoom in",
                "Cycle screen zoom in",
                false,
            )
            .in_palette(16, "Zoom screen in", "Normal -> Half -> Full screen", None),
            binding(
                Global,
                Action::ZoomOut,
                vec![ch('_'), ch('-')],
                "zoom out",
                "Cycle screen zoom out",
                false,
            )
            .in_palette(17, "Zoom screen out", "Full -> Half -> Normal screen", None),
            binding(
                Global,
                Action::ToggleLogPanel,
                vec![ch('@')],
                "log",
                "Toggle Command Log & Jobs drawer (Hidden / Compact / Expanded)",
                false,
            )
            .in_palette(
                15,
                "Toggle Command Log drawer",
                "Cycle Hidden / Compact / Expanded",
                None,
            ),
            binding(
                Global,
                Action::ReloadAll,
                vec![ch('R')],
                "reload",
                "Reload mise state asynchronously",
                false,
            )
            .in_palette(
                14,
                "Reload all mise state",
                "Async refresh Tasks, Tools, Env, Config",
                None,
            ),
            binding(
                Global,
                Action::RerunLastTask,
                vec![except(ch('r'), Panel::Jobs)],
                "rerun",
                "Re-run last executed task",
                false,
            ),
            binding(
                Global,
                Action::OpenContextMenu,
                vec![ch('x')],
                "menu",
                "Open context action menu for current selection",
                true,
            ),
            binding(
                Global,
                Action::OpenFilter,
                vec![ch('/')],
                "filter",
                "Fuzzy filter current panel",
                true,
            ),
            binding(
                Global,
                Action::ClearFilter,
                vec![key(Esc)],
                "clear",
                "Clear active filter",
                false,
            ),
            binding(
                Global,
                Action::OpenProfileSwitcher,
                vec![ch('E')],
                "env",
                "Switch active MISE_ENV (-E) profile",
                true,
            )
            .in_palette(
                5,
                "Switch MISE_ENV profile",
                "Select or enter active -E environment profile",
                None,
            ),
            binding(
                Global,
                Action::OpenCommandPalette,
                vec![ch(':'), ctrl('p')],
                "palette",
                "Open global Command Palette",
                true,
            ),
            binding(
                Global,
                Action::OpenHelp,
                vec![ch('?')],
                "help",
                "Open searchable keybindings help",
                true,
            ),
            binding(
                Global,
                Action::Quit,
                vec![ch('q')],
                "quit",
                "Quit lazymise (guards running background jobs)",
                true,
            ),
            binding(
                Global,
                Action::ForceQuit,
                vec![ctrl('c')],
                "quit",
                "Quit (double Ctrl-c force-quits)",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskRunBackground,
                vec![key(Enter), ch('b')],
                "run",
                "Run task in background with live ANSI output (or fold group)",
                true,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskRunForeground,
                vec![ch('T')],
                "tty",
                "Run task in foreground interactive TTY",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskRunWithArgs,
                vec![ch('A')],
                "args",
                "Run task with arguments / #USAGE flags form",
                true,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskRunForce,
                vec![ch('f')],
                "force",
                "Run task with --force (bypass sources/outputs cache)",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskWatch,
                vec![ch('w')],
                "watch",
                "Watch task via `mise watch -t <task>`",
                true,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskToggleFold,
                vec![ch(' '), chord('z', 'a')],
                "fold",
                "Fold / unfold task namespace group (also za)",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskToggleHidden,
                vec![ch('H')],
                "hidden",
                "Toggle hidden tasks (--hidden)",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskToggleMonorepoAll,
                vec![ch('M')],
                "monorepo",
                "Toggle monorepo all subpackage tasks (--all)",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskValidate,
                vec![ch('v')],
                "validate",
                "Validate tasks (`mise tasks validate`)",
                false,
            )
            .in_palette(
                13,
                "Tasks: Validate",
                "Run `mise tasks validate`",
                Some("mise tasks validate"),
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskEditSource,
                vec![ch('e')],
                "edit",
                "Edit task source file in $EDITOR",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskCopyCommand,
                vec![ch('y')],
                "copy",
                "Copy `mise run <task>` command to clipboard",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::TaskToggleAutoFollow,
                vec![ch('F')],
                "follow",
                "Toggle auto-follow tailing in Output view",
                false,
            ),
            binding(
                Scoped(Panel::Tasks),
                Action::JobKillSelected,
                vec![ch('K')],
                "kill",
                "Kill running background task process group",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolOpenRegistry,
                vec![ch('a')],
                "add",
                "Search mise registry and add tool (`mise use`)",
                true,
            )
            .in_palette(
                6,
                "Tools: Search Registry & Install",
                "Fuzzy search official mise registry and run `mise use`",
                Some("mise use <tool>@<version>"),
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolInstallAll,
                vec![ch('i')],
                "install",
                "Install configured tools (`mise install`)",
                true,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolUpgradeSelected,
                vec![ch('u')],
                "upgrade",
                "Upgrade selected tool (`mise upgrade <tool>`)",
                true,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolUpgradeAll,
                vec![ch('U')],
                "upg-all",
                "Upgrade all outdated tools (`mise upgrade`)",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolUpgradeVulnerable,
                vec![ch('V')],
                "fix-cve",
                "Upgrade vulnerable tools (`mise upgrade --vulnerable`)",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolRemoveSelected,
                vec![ch('d')],
                "unuse/uninstall",
                "Uninstall inactive/old version (`mise uninstall <tool>@<ver>`) or remove active tool from config (`mise unuse`)",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolPrune,
                vec![ch('p')],
                "prune",
                "Prune unused tool versions (`mise prune`)",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolLockPreview,
                vec![ch('L')],
                "lock",
                "Preview `mise lock --dry-run` / update mise.lock",
                false,
            )
            .in_palette(
                9,
                "Tools: Lockfile Dry-Run Preview",
                "Preview `mise lock --dry-run` changes",
                Some("mise lock --dry-run"),
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolRunAudit,
                vec![ch('A')],
                "audit",
                "Run OSV.dev security audit (`mise audit --json`)",
                false,
            )
            .in_palette(
                7,
                "Tools: Security Audit (OSV.dev)",
                "Scan installed tools for known CVEs",
                Some("mise audit --json"),
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolRefreshOutdated,
                vec![ch('O')],
                "outdated",
                "Refresh outdated tools check (`mise outdated --json`)",
                false,
            )
            .in_palette(
                8,
                "Tools: Refresh Outdated",
                "Check upstream versions for installed tools",
                Some("mise outdated --json"),
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolCycleScope,
                vec![ch('f')],
                "scope",
                "Cycle tool scope (All / Active / Project / Missing / Prunable)",
                true,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolOpenUrl,
                vec![ch('o')],
                "open",
                "Open tool homepage or release URL in browser",
                false,
            ),
            binding(
                Scoped(Panel::Tools),
                Action::ToolEditSource,
                vec![ch('e')],
                "edit",
                "Edit source mise.toml for selected tool",
                false,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvAddNew,
                vec![ch('a')],
                "add",
                "Add new environment variable (`mise set`)",
                true,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvAddOrEdit,
                vec![ch('e')],
                "edit",
                "Edit selected environment variable (`mise set`)",
                true,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvUnset,
                vec![ch('d')],
                "unset",
                "Unset selected environment variable (`mise unset`)",
                false,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvToggleReveal,
                vec![ch('S')],
                "reveal",
                "Toggle reveal secret value (auto-remasks in 30s)",
                true,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvCopyValue,
                vec![ch('y')],
                "copy",
                "Copy env variable value to clipboard",
                false,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvCopyPair,
                vec![ch('Y')],
                "copy-kv",
                "Copy `KEY=VALUE` pair to clipboard",
                false,
            ),
            binding(
                Scoped(Panel::Env),
                Action::EnvCycleFilter,
                vec![ch('f')],
                "filter",
                "Cycle env source filter (All / Project / Local / Global / Tool / Redacted)",
                true,
            ),
            binding(
                Scoped(Panel::Config),
                Action::ConfigEditSelected,
                vec![key(Enter), ch('e')],
                "edit",
                "Edit selected config file in $EDITOR",
                true,
            ),
            binding(
                Scoped(Panel::Config),
                Action::ConfigToggleTrust,
                vec![ch('t')],
                "trust",
                "Trust / untrust selected config (`mise trust`)",
                true,
            ),
            binding(
                Scoped(Panel::Config),
                Action::ConfigFormat,
                vec![ch('F')],
                "fmt",
                "Format mise.toml (`mise fmt`)",
                false,
            )
            .in_palette(
                11,
                "Config: Format mise.toml",
                "Run `mise fmt` on project configuration",
                Some("mise fmt"),
            ),
            binding(
                Scoped(Panel::Config),
                Action::ConfigRefreshDoctor,
                vec![ch('D')],
                "doctor",
                "Refresh `mise doctor --json` diagnostics",
                true,
            )
            .in_palette(
                10,
                "Config: Run Mise Doctor",
                "Refresh `mise doctor --json` diagnostics",
                Some("mise doctor --json"),
            ),
            binding(
                Scoped(Panel::Config),
                Action::ConfigOpenGenerate,
                vec![ch('g')],
                "gen",
                "Open Generate & Scaffold menu (`mise generate` + templates)",
                true,
            )
            .in_palette(
                12,
                "Generate & Scaffold",
                "Run `mise generate` or scaffold from template",
                Some("mise generate ..."),
            ),
            binding(
                Scoped(Panel::Config),
                Action::DaemonToggleSelected,
                vec![ch('s')],
                "daemon",
                "Start / stop selected daemon (in Services sub-view)",
                false,
            ),
            binding(
                Scoped(Panel::Config),
                Action::DepsSync,
                vec![ch('S')],
                "deps",
                "Sync project dependencies (`mise deps`)",
                false,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobInspect,
                vec![key(Enter)],
                "inspect",
                "Inspect selected job output in main pane",
                true,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobKillSelected,
                vec![ch('K')],
                "kill",
                "Kill running background job process group",
                true,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobCopyCommand,
                vec![ch('y')],
                "copy",
                "Copy exact CLI command to clipboard",
                true,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobClearFinished,
                vec![ch('c')],
                "clear",
                "Clear completed entries from Command Log",
                false,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::ToggleInternalCommands,
                vec![ch('i')],
                "internal",
                "Toggle showing internal read/refresh mise commands",
                true,
            )
            .in_palette(
                18,
                "Jobs: Toggle internal commands",
                "Show/hide read-only mise queries in Command Log",
                None,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobToggleAutoFollow,
                vec![ch('F')],
                "follow",
                "Toggle auto-follow tailing in job output",
                false,
            ),
            binding(
                Scoped(Panel::Jobs),
                Action::JobRerunSelected,
                vec![ch('r')],
                "rerun",
                "Re-run selected command",
                false,
            ),
        ];
        KeyRegistry {
            normal,
            menu_only: [
                (Panel::Tools, stroke(Char(' ')), Action::ToolLockApply),
                (Panel::Config, stroke(Char(' ')), Action::ConfigDoctorReshim),
            ],
        }
    });
    &REGISTRY
}

pub fn all_bindings() -> &'static [KeyBinding] {
    &key_registry().normal
}

fn menu_shortcuts(panel: Panel) -> impl Iterator<Item = (KeyStroke, &'static Action)> {
    let registry = key_registry();
    let inherited = registry
        .normal
        .iter()
        .filter(move |b| b.applies(panel))
        .flat_map(move |binding| {
            binding
                .keys
                .iter()
                .filter_map(move |seq| seq.menu_stroke(panel).map(|key| (key, &binding.action)))
        });
    registry
        .menu_only
        .iter()
        .filter(move |(scope, _, _)| *scope == panel)
        .map(|(_, key, action)| (*key, action))
        .chain(inherited)
}

pub(super) fn resolve_menu_key(key: KeyEvent, ctx: KeyContext) -> Option<Action> {
    let pressed = KeyStroke::from_event(key)?;
    menu_shortcuts(ctx.effective_panel())
        .find(|(key, _)| *key == pressed)
        .map(|(_, action)| action.clone())
}

/// Footer key hints dynamically derived from `all_bindings()` for the active panel/focus.
pub fn footer_hints(ctx: KeyContext) -> Vec<(&'static str, &'static str)> {
    let eff = ctx.effective_panel();
    let mut panel_hints = Vec::new();
    let mut global_hints = Vec::new();
    for b in all_bindings() {
        if !b.show_in_footer {
            continue;
        }
        if b.scope == KeyScope::Panel(eff) {
            panel_hints.push((b.primary_hint(), b.label));
        } else if b.scope == KeyScope::Global {
            global_hints.push((b.primary_hint(), b.label));
        }
    }
    panel_hints.extend(global_hints);
    panel_hints
}

pub type FooterHint = (&'static str, &'static str);

/// Context-aware footer hint groups `(panel_hints, global_hints)` derived from `all_bindings()`.
/// Follows the 80/20 rule: surfaces the most frequent actions for the active panel, sub-view,
/// and currently highlighted item first, followed by essential global shortcuts.
pub fn footer_hint_groups_for_state(state: &AppState) -> (Vec<FooterHint>, Vec<FooterHint>) {
    let ctx = KeyContext::from_state(state);
    let eff = ctx.effective_panel();
    let bindings = all_bindings();

    let lookup = |action: Action| -> Option<(&'static str, &'static str)> {
        bindings
            .iter()
            .find(|b| {
                b.action == action && (b.applies(eff) && b.keys.iter().any(|k| k.available(eff)))
            })
            .map(|b| (b.primary_hint(), b.label))
    };

    let mut panel_actions: Vec<Action> = Vec::new();
    match eff {
        Panel::Tasks => {
            let is_group = state
                .list_states
                .tasks
                .selected()
                .and_then(|idx| state.task_rows.get(idx))
                .is_some_and(|row| row.as_task().is_none());
            if is_group {
                panel_actions.extend([
                    Action::TaskToggleFold,
                    Action::TaskToggleHidden,
                    Action::TaskToggleMonorepoAll,
                    Action::TaskValidate,
                ]);
            } else {
                let is_running = state
                    .selected_task_job()
                    .is_some_and(|j| j.status.is_running());
                if is_running {
                    panel_actions.push(Action::JobKillSelected);
                    panel_actions.push(Action::TaskToggleAutoFollow);
                    panel_actions.push(Action::TaskRunForeground);
                } else {
                    panel_actions.push(Action::TaskRunBackground);
                    if state.task_subview == TaskSubView::Output {
                        panel_actions.push(Action::TaskToggleAutoFollow);
                    }
                    panel_actions.push(Action::TaskRunForeground);
                }
                panel_actions.extend([
                    Action::TaskRunWithArgs,
                    Action::TaskRunForce,
                    Action::TaskWatch,
                    Action::TaskEditSource,
                    Action::TaskCopyCommand,
                ]);
            }
        }
        Panel::Tools => {
            let has_prunable = state.tools_vm.prunable_count() > 0;
            let has_vulns = state
                .tools_vm
                .audit
                .as_ref()
                .is_some_and(|a| !a.vulnerabilities.is_empty());

            match state.tool_subview {
                ToolSubView::Outdated => {
                    panel_actions.extend([
                        Action::ToolUpgradeSelected,
                        Action::ToolUpgradeAll,
                        Action::ToolRefreshOutdated,
                        Action::ToolRemoveSelected,
                        Action::ToolOpenRegistry,
                        Action::ToolCycleScope,
                    ]);
                }
                ToolSubView::Audit => {
                    panel_actions.push(Action::ToolRunAudit);
                    if has_vulns {
                        panel_actions.push(Action::ToolUpgradeVulnerable);
                    }
                    panel_actions.extend([
                        Action::ToolUpgradeSelected,
                        Action::ToolRemoveSelected,
                        Action::ToolCycleScope,
                    ]);
                }
                ToolSubView::Lock => {
                    panel_actions.extend([
                        Action::ToolLockPreview,
                        Action::ToolInstallAll,
                        Action::ToolUpgradeSelected,
                        Action::ToolRemoveSelected,
                        Action::ToolCycleScope,
                    ]);
                }
                ToolSubView::Details => {
                    if let Some(row) = state.selected_tool() {
                        if !row.vulnerabilities.is_empty() {
                            panel_actions.push(Action::ToolUpgradeVulnerable);
                        }
                        if !row.entry.installed {
                            panel_actions.extend([
                                Action::ToolInstallAll,
                                Action::ToolRemoveSelected,
                                Action::ToolOpenRegistry,
                                Action::ToolEditSource,
                                Action::ToolCycleScope,
                            ]);
                        } else if row.entry.scheduled_for_pruning
                            || !row.entry.active
                            || state.tool_scope == ToolScope::Prunable
                        {
                            panel_actions.extend([
                                Action::ToolPrune,
                                Action::ToolRemoveSelected,
                                Action::ToolOpenRegistry,
                                Action::ToolInstallAll,
                                Action::ToolUpgradeSelected,
                            ]);
                            if row.entry.source.is_some() {
                                panel_actions.push(Action::ToolEditSource);
                            }
                            panel_actions.push(Action::ToolCycleScope);
                        } else {
                            panel_actions.extend([
                                Action::ToolUpgradeSelected,
                                Action::ToolRemoveSelected,
                                Action::ToolOpenRegistry,
                                Action::ToolInstallAll,
                                Action::ToolEditSource,
                            ]);
                            if has_prunable {
                                panel_actions.push(Action::ToolPrune);
                            }
                            panel_actions.push(Action::ToolRunAudit);
                            panel_actions.push(Action::ToolCycleScope);
                        }
                    } else {
                        if has_prunable || state.tool_scope == ToolScope::Prunable {
                            panel_actions.push(Action::ToolPrune);
                        }
                        panel_actions.extend([
                            Action::ToolOpenRegistry,
                            Action::ToolInstallAll,
                            Action::ToolUpgradeSelected,
                            Action::ToolCycleScope,
                        ]);
                    }
                }
            }
        }
        Panel::Env => {
            if let Some(row) = state.selected_env() {
                if row.sensitive {
                    panel_actions.extend([
                        Action::EnvToggleReveal,
                        Action::EnvAddOrEdit,
                        Action::EnvUnset,
                        Action::EnvAddNew,
                        Action::EnvCopyValue,
                        Action::EnvCycleFilter,
                    ]);
                } else {
                    panel_actions.extend([
                        Action::EnvAddOrEdit,
                        Action::EnvUnset,
                        Action::EnvAddNew,
                        Action::EnvCopyValue,
                        Action::EnvCopyPair,
                        Action::EnvCycleFilter,
                    ]);
                }
            } else {
                panel_actions.extend([
                    Action::EnvAddNew,
                    Action::EnvToggleReveal,
                    Action::EnvCycleFilter,
                ]);
            }
        }
        Panel::Config => match state.config_subview {
            ConfigSubView::Services => {
                panel_actions.extend([
                    Action::DaemonToggleSelected,
                    Action::DepsSync,
                    Action::ConfigEditSelected,
                    Action::ConfigRefreshDoctor,
                    Action::ConfigOpenGenerate,
                ]);
            }
            ConfigSubView::Doctor => {
                panel_actions.extend([
                    Action::ConfigRefreshDoctor,
                    Action::ConfigEditSelected,
                    Action::ConfigToggleTrust,
                    Action::ConfigFormat,
                    Action::ConfigOpenGenerate,
                ]);
            }
            ConfigSubView::File | ConfigSubView::Settings => {
                panel_actions.extend([
                    Action::ConfigEditSelected,
                    Action::ConfigToggleTrust,
                    Action::ConfigFormat,
                    Action::ConfigRefreshDoctor,
                    Action::ConfigOpenGenerate,
                ]);
            }
        },
        Panel::Jobs => {
            let is_running = state
                .selected_job_record()
                .is_some_and(|j| j.status.is_running());
            if is_running {
                panel_actions.extend([
                    Action::JobKillSelected,
                    Action::JobInspect,
                    Action::JobToggleAutoFollow,
                    Action::JobCopyCommand,
                    Action::ToggleInternalCommands,
                ]);
            } else {
                panel_actions.extend([
                    Action::JobInspect,
                    Action::JobRerunSelected,
                    Action::JobCopyCommand,
                    Action::JobClearFinished,
                    Action::ToggleInternalCommands,
                    Action::JobToggleAutoFollow,
                ]);
            }
        }
    }

    let mut panel_hints: Vec<(&'static str, &'static str)> = Vec::new();
    for action in panel_actions {
        let is_tool_remove = action == Action::ToolRemoveSelected;
        if let Some(mut hint) = lookup(action) {
            if is_tool_remove {
                hint.1 = if state
                    .selected_tool()
                    .is_some_and(|t| t.should_uninstall_version_only())
                {
                    "uninstall"
                } else {
                    "unuse"
                };
            }
            if !panel_hints.contains(&hint) {
                panel_hints.push(hint);
            }
        }
    }

    let mut global_hints: Vec<(&'static str, &'static str)> = Vec::new();
    for b in bindings {
        if b.show_in_footer && b.scope == KeyScope::Global {
            let hint = (b.primary_hint(), b.label);
            if !panel_hints.contains(&hint) && !global_hints.contains(&hint) {
                global_hints.push(hint);
            }
        }
    }

    (panel_hints, global_hints)
}

pub fn footer_hints_for_state(state: &AppState) -> Vec<(&'static str, &'static str)> {
    let (mut panel_hints, global_hints) = footer_hint_groups_for_state(state);
    panel_hints.extend(global_hints);
    panel_hints
}

/// Return keybindings ordered with the current panel first, then global, then other panels,
/// optionally filtered by fuzzy query (used by searchable `?` Help modal).
pub fn help_entries(state: &AppState, query: &str) -> Vec<KeyBinding> {
    let eff = KeyContext::from_state(state).effective_panel();
    let mut all = all_bindings().to_vec();
    // Global aliases that are shadowed in the effective panel must not be advertised there.
    for binding in &mut all {
        if binding.scope == KeyScope::Global {
            binding.keys.retain(|sequence| sequence.available(eff));
            binding.key_display = binding
                .keys
                .iter()
                .map(|key| key.display())
                .collect::<Vec<_>>()
                .join("/");
        }
    }
    all.sort_by_key(|b| match b.scope {
        KeyScope::Panel(p) if p == eff => 0u8,
        KeyScope::Global => 1u8,
        KeyScope::Panel(_) => 2u8,
    });
    let q = query.trim();
    if q.is_empty() {
        return all;
    }
    let mut scored: Vec<(KeyBinding, i32)> = all
        .into_iter()
        .filter_map(|b| {
            let hay = format!(
                "{} {} {} {}",
                b.key_display,
                b.label,
                b.description,
                b.scope.section_title()
            );
            fuzzy_match(q, &hay).map(|m| (b, m.score))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.1));
    scored.into_iter().map(|(b, _)| b).collect()
}

/// Contextual action menu items for the `x` modal based on the currently focused panel & selection.
pub fn context_menu_items(state: &AppState) -> Vec<MenuItem> {
    let panel = KeyContext::from_state(state).effective_panel();
    let mut items = panel_items(state, panel);
    for item in &mut items {
        if let Some((key, _)) = menu_shortcuts(panel).find(|(_, action)| **action == item.action) {
            item.key_hint = key.display();
        }
    }
    items
}

fn panel_items(state: &AppState, panel: Panel) -> Vec<MenuItem> {
    match panel {
        Panel::Tasks => {
            let task_name = state
                .selected_task()
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "<task>".to_string());
            vec![
                MenuItem {
                    key_hint: String::new(),
                    label: "Run task (background)".into(),
                    description: "Run in background with live ANSI output & top-right status"
                        .into(),
                    action: Action::TaskRunBackground,
                    command_preview: Some(
                        state.format_mise_command(&["run".into(), task_name.clone()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Run in foreground TTY".into(),
                    description: "Suspend TUI and run interactively in terminal".into(),
                    action: Action::TaskRunForeground,
                    command_preview: Some(
                        state.format_mise_command(&["run".into(), task_name.clone()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Run with arguments / flags".into(),
                    description: "Open interactive usage_spec / args form".into(),
                    action: Action::TaskRunWithArgs,
                    command_preview: Some(state.format_mise_command(&[
                        "run".into(),
                        task_name.clone(),
                        "--".into(),
                        "<args>".into(),
                    ])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Run with --force".into(),
                    description: "Ignore sources/outputs freshness cache".into(),
                    action: Action::TaskRunForce,
                    command_preview: Some(state.format_mise_command(&[
                        "run".into(),
                        "--force".into(),
                        task_name.clone(),
                    ])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Watch task".into(),
                    description: "Re-run on file changes (requires watchexec)".into(),
                    action: Action::TaskWatch,
                    command_preview: Some(state.format_mise_command(&[
                        "watch".into(),
                        "-t".into(),
                        task_name.clone(),
                    ])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Validate tasks".into(),
                    description: "Check dependency cycles & task definitions".into(),
                    action: Action::TaskValidate,
                    command_preview: Some(
                        state.format_mise_command(&["tasks".into(), "validate".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Edit task source".into(),
                    description: "Open task file or mise.toml in $EDITOR".into(),
                    action: Action::TaskEditSource,
                    command_preview: state
                        .selected_task()
                        .and_then(|t| t.editable_path().map(|p| format!("$EDITOR {p}"))),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Copy run command".into(),
                    description: "Copy exact `mise run` CLI command".into(),
                    action: Action::TaskCopyCommand,
                    command_preview: Some(state.format_mise_command(&["run".into(), task_name])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: if state.show_hidden_tasks {
                        "Hide hidden tasks".into()
                    } else {
                        "Show hidden tasks".into()
                    },
                    description: "Toggle `hide = true` tasks visibility".into(),
                    action: Action::TaskToggleHidden,
                    command_preview: None,
                },
                MenuItem {
                    key_hint: String::new(),
                    label: if state.monorepo_all_tasks {
                        "Show local tasks only".into()
                    } else {
                        "Show all monorepo tasks (--all)".into()
                    },
                    description: "Toggle cross-package //pkg:task discovery".into(),
                    action: Action::TaskToggleMonorepoAll,
                    command_preview: None,
                },
            ]
        }
        Panel::Tools => {
            let tool_name = state
                .selected_tool()
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "<tool>".to_string());
            vec![
                MenuItem {
                    key_hint: String::new(),
                    label: "Add tool from Registry".into(),
                    description: "Fuzzy search 1,079+ mise registry tools".into(),
                    action: Action::ToolOpenRegistry,
                    command_preview: Some("mise use <tool>@<version>".into()),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Install all configured tools".into(),
                    description: "Install missing versions from mise.toml".into(),
                    action: Action::ToolInstallAll,
                    command_preview: Some(state.format_mise_command(&["install".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: format!("Upgrade `{tool_name}`"),
                    description: "Upgrade selected tool to latest matching version".into(),
                    action: Action::ToolUpgradeSelected,
                    command_preview: Some(
                        state.format_mise_command(&["upgrade".into(), tool_name.clone()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Upgrade all outdated tools".into(),
                    description: "Upgrade all tools in current config".into(),
                    action: Action::ToolUpgradeAll,
                    command_preview: Some(state.format_mise_command(&["upgrade".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Upgrade vulnerable tools (CVE)".into(),
                    description: "Fix reported OSV.dev vulnerabilities".into(),
                    action: Action::ToolUpgradeVulnerable,
                    command_preview: Some(
                        state.format_mise_command(&["upgrade".into(), "--vulnerable".into()]),
                    ),
                },
                if let Some(sel) = state.selected_tool()
                    && sel.should_uninstall_version_only()
                {
                    let spec = format!("{}@{}", sel.name, sel.entry.version);
                    MenuItem {
                        key_hint: String::new(),
                        label: format!("Uninstall `{spec}` (version only)"),
                        description: "Uninstall this version without editing mise.toml".into(),
                        action: Action::ToolRemoveSelected,
                        command_preview: Some(
                            state.format_mise_command(&["uninstall".into(), spec]),
                        ),
                    }
                } else {
                    MenuItem {
                        key_hint: String::new(),
                        label: format!("Unuse `{tool_name}` from config"),
                        description: "Remove tool from mise.toml and uninstall it".into(),
                        action: Action::ToolRemoveSelected,
                        command_preview: Some(
                            state.format_mise_command(&["unuse".into(), tool_name]),
                        ),
                    }
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Prune unused versions".into(),
                    description: "Remove unreferenced tool installations".into(),
                    action: Action::ToolPrune,
                    command_preview: Some(state.format_mise_command(&["prune".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Lockfile preview (`mise lock --dry-run`)".into(),
                    description: "Inspect lockfile updates before writing".into(),
                    action: Action::ToolLockPreview,
                    command_preview: Some(
                        state.format_mise_command(&["lock".into(), "--dry-run".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Apply lockfile (`mise lock`)".into(),
                    description: "Update mise.lock checksums & URLs".into(),
                    action: Action::ToolLockApply,
                    command_preview: Some(state.format_mise_command(&["lock".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Run security audit".into(),
                    description: "Query OSV.dev for known CVEs".into(),
                    action: Action::ToolRunAudit,
                    command_preview: Some(
                        state.format_mise_command(&["audit".into(), "--json".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Check outdated tools".into(),
                    description: "Refresh available upstream versions".into(),
                    action: Action::ToolRefreshOutdated,
                    command_preview: Some(
                        state.format_mise_command(&["outdated".into(), "--json".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Open homepage / release URL".into(),
                    description: "Launch URL in default browser".into(),
                    action: Action::ToolOpenUrl,
                    command_preview: None,
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Edit source config".into(),
                    description: "Open config defining this tool in $EDITOR".into(),
                    action: Action::ToolEditSource,
                    command_preview: None,
                },
            ]
        }
        Panel::Env => {
            let key = state
                .selected_env()
                .map(|r| r.key.clone())
                .unwrap_or_else(|| "<KEY>".to_string());
            vec![
                MenuItem {
                    key_hint: String::new(),
                    label: "Add env variable".into(),
                    description: "Set a new key=value in mise config".into(),
                    action: Action::EnvAddNew,
                    command_preview: Some(
                        state.format_mise_command(&["set".into(), "KEY=VAL".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: format!("Edit `{key}`"),
                    description: "Update selected variable via `mise set`".into(),
                    action: Action::EnvAddOrEdit,
                    command_preview: Some(
                        state.format_mise_command(&["set".into(), format!("{key}=<value>")]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: format!("Unset `{key}`"),
                    description: "Remove variable from mise config".into(),
                    action: Action::EnvUnset,
                    command_preview: Some(state.format_mise_command(&["unset".into(), key])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Toggle reveal secret".into(),
                    description: "Show masked value (auto-hides after 30s)".into(),
                    action: Action::EnvToggleReveal,
                    command_preview: None,
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Copy value".into(),
                    description: "Copy value to clipboard (warns on secrets)".into(),
                    action: Action::EnvCopyValue,
                    command_preview: None,
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Copy KEY=VALUE".into(),
                    description: "Copy assignment pair to clipboard".into(),
                    action: Action::EnvCopyPair,
                    command_preview: None,
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Switch MISE_ENV profile".into(),
                    description: "Switch active environment profile".into(),
                    action: Action::OpenProfileSwitcher,
                    command_preview: None,
                },
            ]
        }
        Panel::Config => {
            let cfg_path = state
                .selected_config()
                .map(|c| c.entry.path.clone())
                .unwrap_or_else(|| "mise.toml".to_string());
            let mut items = vec![
                MenuItem {
                    key_hint: String::new(),
                    label: "Edit config file".into(),
                    description: "Open selected config in $EDITOR".into(),
                    action: Action::ConfigEditSelected,
                    command_preview: Some(format!("$EDITOR {cfg_path}")),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Toggle trust".into(),
                    description: "Trust or untrust selected config".into(),
                    action: Action::ConfigToggleTrust,
                    command_preview: Some(state.format_mise_command(&["trust".into(), cfg_path])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Format config (`mise fmt`)".into(),
                    description: "Format mise.toml according to mise rules".into(),
                    action: Action::ConfigFormat,
                    command_preview: Some(state.format_mise_command(&["fmt".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Refresh Doctor diagnostics".into(),
                    description: "Re-run `mise doctor --json`".into(),
                    action: Action::ConfigRefreshDoctor,
                    command_preview: Some(
                        state.format_mise_command(&["doctor".into(), "--json".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Fix shims (`mise reshim`)".into(),
                    description: "Rebuild mise shims directory".into(),
                    action: Action::ConfigDoctorReshim,
                    command_preview: Some(state.format_mise_command(&["reshim".into()])),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Run project checks (`mise doctor project`)".into(),
                    description: "Execute custom [doctor.checks]".into(),
                    action: Action::ConfigDoctorProject,
                    command_preview: Some(
                        state.format_mise_command(&["doctor".into(), "project".into()]),
                    ),
                },
                MenuItem {
                    key_hint: String::new(),
                    label: "Generate & Scaffold".into(),
                    description: "Official `mise generate` + workspace templates".into(),
                    action: Action::ConfigOpenGenerate,
                    command_preview: Some("mise generate ...".into()),
                },
            ];
            if state.config_subview == ConfigSubView::Services || state.config_vm.has_services() {
                items.push(MenuItem {
                    key_hint: String::new(),
                    label: "Start / stop daemon".into(),
                    description: "Toggle selected daemon in [daemons]".into(),
                    action: Action::DaemonToggleSelected,
                    command_preview: Some("mise daemons start|stop <name>".into()),
                });
                items.push(MenuItem {
                    key_hint: String::new(),
                    label: "Restart daemon".into(),
                    description: "Restart selected daemon".into(),
                    action: Action::DaemonRestartSelected,
                    command_preview: Some("mise daemons restart <name>".into()),
                });
                items.push(MenuItem {
                    key_hint: String::new(),
                    label: "Sync project deps (`mise deps`)".into(),
                    description: "Synchronize configured project dependencies".into(),
                    action: Action::DepsSync,
                    command_preview: Some(state.format_mise_command(&["deps".into()])),
                });
            }
            items
        }
        Panel::Jobs => vec![
            MenuItem {
                key_hint: String::new(),
                label: "Inspect job output".into(),
                description: "View full ANSI output in main pane".into(),
                action: Action::JobInspect,
                command_preview: None,
            },
            MenuItem {
                key_hint: String::new(),
                label: "Kill running job".into(),
                description: "Send SIGTERM (then SIGKILL) to job process group".into(),
                action: Action::JobKillSelected,
                command_preview: None,
            },
            MenuItem {
                key_hint: String::new(),
                label: "Re-run selected command".into(),
                description: "Repeat selected task invocation or confirm a command rerun".into(),
                action: Action::JobRerunSelected,
                command_preview: state
                    .selected_command_log_entry()
                    .map(|e| e.command.clone()),
            },
            MenuItem {
                key_hint: String::new(),
                label: "Copy CLI command".into(),
                description: "Copy exact command string to clipboard".into(),
                action: Action::JobCopyCommand,
                command_preview: None,
            },
            MenuItem {
                key_hint: String::new(),
                label: if state.show_internal_commands {
                    "Hide internal refresh queries".into()
                } else {
                    "Show internal refresh queries".into()
                },
                description: "Toggle visibility of read-only mise --json calls".into(),
                action: Action::ToggleInternalCommands,
                command_preview: None,
            },
            MenuItem {
                key_hint: String::new(),
                label: "Clear finished entries".into(),
                description: "Keep only currently running jobs".into(),
                action: Action::JobClearFinished,
                command_preview: None,
            },
        ],
    }
}

/// Return command palette entries ranked by the search query.
pub fn palette_items(state: &AppState, query: &str) -> Vec<MenuItem> {
    let panel = KeyContext::from_state(state).effective_panel();
    let mut curated: Vec<_> = all_bindings()
        .iter()
        .filter_map(|binding| {
            let entry = binding.palette.as_ref()?;
            Some((
                entry.order,
                MenuItem {
                    key_hint: String::new(),
                    label: entry.label.into(),
                    description: entry.description.into(),
                    action: binding.action.clone(),
                    command_preview: entry.command_preview.map(str::to_owned),
                },
            ))
        })
        .collect();
    curated.sort_by_key(|(order, _)| *order);
    let mut items: Vec<MenuItem> = curated.into_iter().map(|(_, item)| item).collect();
    items.push(MenuItem {
        key_hint: String::new(),
        label: "Usage Stats (Frequency)".into(),
        description: "View most-used mise features, tasks & UI workflows (Global / Project)".into(),
        action: Action::OpenUsageStats,
        command_preview: Some("lazymise stats".into()),
    });

    // Append current panel's contextual items that aren't duplicated by action
    for item in panel_items(state, panel) {
        if !items.iter().any(|existing| existing.action == item.action) {
            items.push(item);
        }
    }

    for item in &mut items {
        if let Some(seq) = all_bindings()
            .iter()
            .find(|b| b.applies(panel) && b.action == item.action)
            .and_then(|b| b.keys.iter().find(|seq| seq.available(panel)))
        {
            item.key_hint = seq.display();
        }
    }

    // Append quick-jump entries for all loaded mise tasks
    for task in &state.tasks {
        items.push(MenuItem {
            key_hint: String::new(),
            label: format!("Task: {}", task.name),
            description: if task.description.is_empty() {
                format!("Jump to task `{}`", task.name)
            } else {
                task.description.clone()
            },
            action: Action::FocusPanel(Panel::Tasks),
            command_preview: Some(state.format_mise_command(&["run".into(), task.name.clone()])),
        });
    }

    let q = query.trim();
    if q.is_empty() {
        return items;
    }
    let mut scored: Vec<(MenuItem, i32)> = items
        .into_iter()
        .filter_map(|item| {
            let mut best: Option<i32> = None;
            if let Some(m) = fuzzy_match(q, &item.label) {
                best = Some(m.score + 120);
            }
            if let Some(cmd) = item.command_preview.as_deref()
                && let Some(m) = fuzzy_match(q, cmd)
            {
                let s = m.score + 60;
                if best.is_none_or(|cur| s > cur) {
                    best = Some(s);
                }
            }
            if let Some(m) = fuzzy_match(q, &item.description)
                && best.is_none_or(|cur| m.score > cur)
            {
                best = Some(m.score);
            }
            best.map(|s| (item, s))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.1));
    scored.into_iter().map(|(item, _)| item).collect()
}

/// Resolve a pressed key in the current `AppState` into a semantic `Action`.
pub fn resolve(key: KeyEvent, state: &AppState, chord: &mut PendingChord) -> Option<Action> {
    resolve_key(key, KeyContext::from_state(state), chord)
}

/// Resolve a pressed key into a semantic `Action` for a given `KeyContext`.
pub fn resolve_key(key: KeyEvent, ctx: KeyContext, chord: &mut PendingChord) -> Option<Action> {
    resolve_from(all_bindings(), key, ctx, chord)
}

fn resolve_from(
    bindings: &[KeyBinding],
    key: KeyEvent,
    ctx: KeyContext,
    chord: &mut PendingChord,
) -> Option<Action> {
    let prev = std::mem::take(chord);
    let pressed = KeyStroke::from_event(key)?;
    let panel = ctx.effective_panel();
    for binding in bindings.iter().filter(|b| b.applies(panel)) {
        for sequence in binding.keys.iter().filter(|s| s.available(panel)) {
            if let PendingChord::Prefix(first) = prev
                && !pressed.control
            {
                if first == sequence.first && sequence.second == Some(pressed) {
                    return Some(binding.action.clone());
                }
            } else if sequence.first == pressed {
                if sequence.second.is_some() {
                    *chord = PendingChord::Prefix(pressed);
                    return None;
                }
                return Some(binding.action.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pretty_assertions::assert_eq;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn validate_registry(bindings: &[KeyBinding]) -> Result<(), String> {
        for binding in bindings {
            for sequence in &binding.keys {
                if !Panel::ALL
                    .into_iter()
                    .any(|panel| binding.applies(panel) && sequence.available(panel))
                {
                    return Err(format!(
                        "shortcut {} is unavailable in every panel",
                        sequence.display()
                    ));
                }
            }
        }
        for panel in Panel::ALL {
            for focus in [FocusArea::Sidebar, FocusArea::Main, FocusArea::Log] {
                let ctx = KeyContext { panel, focus };
                let eff = ctx.effective_panel();
                let mut seen: Vec<KeySequence> = Vec::new();
                for b in bindings.iter().filter(|b| b.applies(eff)) {
                    for seq in b.keys.iter().filter(|s| s.available(eff)) {
                        if seen.iter().any(|other| {
                            other.first == seq.first
                                && (other.second == seq.second
                                    || other.second.is_none()
                                    || seq.second.is_none())
                        }) {
                            return Err(format!(
                                "conflicting shortcut {} in {eff:?}",
                                seq.display()
                            ));
                        }
                        seen.push(*seq);
                        let event = |s: KeyStroke| {
                            KeyEvent::new(
                                s.code,
                                if s.control {
                                    KeyModifiers::CONTROL
                                } else {
                                    KeyModifiers::NONE
                                },
                            )
                        };
                        let mut pending = PendingChord::None;
                        let mut result =
                            resolve_from(bindings, event(seq.first), ctx, &mut pending);
                        if let Some(second) = seq.second {
                            if result.is_some() || pending == PendingChord::None {
                                return Err(format!("unreachable chord {}", seq.display()));
                            }
                            result = resolve_from(bindings, event(second), ctx, &mut pending);
                        }
                        if result.as_ref() != Some(&b.action) || pending != PendingChord::None {
                            return Err(format!(
                                "unreachable shortcut {} for {:?} in {eff:?}",
                                seq.display(),
                                b.action
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn all_registered_sequences_are_conflict_free_and_reachable() {
        assert_eq!(validate_registry(all_bindings()), Ok(()));
        let mut duplicate = all_bindings().to_vec();
        duplicate.push(duplicate[0].clone());
        assert!(
            validate_registry(&duplicate)
                .unwrap_err()
                .contains("conflicting shortcut")
        );
        let mut prefix_conflict = all_bindings().to_vec();
        prefix_conflict.push(binding(
            KeyScope::Panel(Panel::Tasks),
            Action::Quit,
            vec![ch('g')],
            "test",
            "test",
            false,
        ));
        assert!(validate_registry(&prefix_conflict).is_err());
        let mut unreachable = all_bindings().to_vec();
        unreachable.push(binding(
            KeyScope::Panel(Panel::Config),
            Action::Quit,
            vec![except(ch('!'), Panel::Config)],
            "test",
            "test",
            false,
        ));
        assert!(
            validate_registry(&unreachable)
                .unwrap_err()
                .contains("unavailable in every panel")
        );
    }

    #[test]
    fn menu_palette_and_footer_hints_are_reachable() {
        for panel in Panel::ALL {
            let mut state = AppState::new(PathBuf::from("/tmp/repo"), None, panel);
            for focus in [FocusArea::Sidebar, FocusArea::Main, FocusArea::Log] {
                state.focus = focus;
                let ctx = KeyContext::from_state(&state);
                let hint_key = |hint: &str| {
                    key(match hint {
                        "Enter" => KeyCode::Enter,
                        "Space" => KeyCode::Char(' '),
                        _ => KeyCode::Char(hint.parse::<char>().expect("single-key hint")),
                    })
                };
                let dispatch =
                    |hint: &str| resolve_key(hint_key(hint), ctx, &mut PendingChord::None);
                let palette = palette_items(&state, "");
                for item in &palette {
                    if !item.key_hint.is_empty() {
                        assert_eq!(dispatch(&item.key_hint), Some(item.action.clone()));
                    }
                }
                for item in context_menu_items(&state) {
                    if !item.key_hint.is_empty() {
                        assert_eq!(
                            resolve_menu_key(hint_key(&item.key_hint), ctx),
                            Some(item.action)
                        );
                    }
                }
                let audit = palette
                    .iter()
                    .find(|item| item.action == Action::ToolRunAudit)
                    .unwrap();
                assert_eq!(
                    audit.key_hint.as_str(),
                    if ctx.effective_panel() == Panel::Tools {
                        "A"
                    } else {
                        ""
                    }
                );
                if ctx.effective_panel() == Panel::Jobs {
                    assert_eq!(
                        palette
                            .iter()
                            .find(|item| item.action == Action::JobInspect)
                            .unwrap()
                            .key_hint,
                        "Enter"
                    );
                }
                let (local, global) = footer_hint_groups_for_state(&state);
                for (scope, hints) in [
                    (KeyScope::Panel(ctx.effective_panel()), local),
                    (KeyScope::Global, global),
                ] {
                    for (hint, label) in hints {
                        let binding = all_bindings()
                            .iter()
                            .find(|b| {
                                b.scope == scope
                                    && if scope == KeyScope::Global {
                                        b.show_in_footer && b.label == label
                                    } else if matches!(label, "unuse" | "uninstall") {
                                        b.action == Action::ToolRemoveSelected
                                    } else {
                                        b.label == label
                                    }
                            })
                            .unwrap();
                        assert_eq!(dispatch(hint), Some(binding.action.clone()));
                    }
                }
                for binding in help_entries(&state, "") {
                    if binding.scope == KeyScope::Global {
                        assert!(
                            binding
                                .keys
                                .iter()
                                .all(|s| s.available(ctx.effective_panel()))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn resolves_chords_and_panel_specific_keys_without_conflict() {
        let mut chord = PendingChord::None;
        let ctx_tasks = KeyContext {
            panel: Panel::Tasks,
            focus: FocusArea::Sidebar,
        };
        // `gg` chord -> MoveTop
        assert_eq!(
            resolve_key(key(KeyCode::Char('g')), ctx_tasks, &mut chord),
            None
        );
        assert_eq!(chord, PendingChord::Prefix(stroke(KeyCode::Char('g'))));
        assert_eq!(
            resolve_key(key(KeyCode::Char('g')), ctx_tasks, &mut chord),
            Some(Action::MoveTop)
        );
        assert_eq!(chord, PendingChord::None);

        // `za` chord -> TaskToggleFold
        assert_eq!(
            resolve_key(key(KeyCode::Char('z')), ctx_tasks, &mut chord),
            None
        );
        assert_eq!(
            resolve_key(key(KeyCode::Char('a')), ctx_tasks, &mut chord),
            Some(Action::TaskToggleFold)
        );

        // `g` on Config immediately opens Generate menu
        let ctx_config = KeyContext {
            panel: Panel::Config,
            focus: FocusArea::Sidebar,
        };
        assert_eq!(
            resolve_key(key(KeyCode::Char('g')), ctx_config, &mut chord),
            Some(Action::ConfigOpenGenerate)
        );

        // `FocusArea::Log` routes to Jobs bindings (`K` -> JobKillSelected, `r` -> JobRerunSelected)
        let ctx_log = KeyContext {
            panel: Panel::Tasks,
            focus: FocusArea::Log,
        };
        assert_eq!(
            resolve_key(key(KeyCode::Char('K')), ctx_log, &mut chord),
            Some(Action::JobKillSelected)
        );
        assert_eq!(
            resolve_key(key(KeyCode::Char('r')), ctx_log, &mut chord),
            Some(Action::JobRerunSelected)
        );
    }

    #[test]
    fn footer_hints_and_help_search_derive_from_registry() {
        let state = AppState::new(PathBuf::from("/tmp/repo"), None, Panel::Tools);
        let hints = footer_hints_for_state(&state);
        assert!(hints.iter().any(|(k, _)| *k == "a"));
        assert!(hints.iter().any(|(k, _)| *k == "x"));
        assert!(hints.iter().any(|(k, _)| *k == "?"));

        let filtered = help_entries(&state, "audit");
        assert!(filtered.iter().any(|b| b.action == Action::ToolRunAudit));

        let palette = palette_items(&state, "doctor");
        assert!(
            palette
                .iter()
                .any(|m| m.action == Action::ConfigRefreshDoctor)
        );
    }

    #[test]
    fn footer_hints_adapt_to_selected_tool_state_and_subview() {
        use crate::mise::schema::{MiseToolEntry, MiseToolSource};
        use crate::model::tools::ToolRow;

        let mut state = AppState::new(PathBuf::from("/tmp/repo"), None, Panel::Tools);
        state.tools_vm.rows = vec![
            ToolRow {
                name: "julia".into(),
                entry: MiseToolEntry {
                    version: "1.11.9".into(),
                    requested_version: None,
                    install_path: None,
                    source: None,
                    installed: true,
                    active: false,
                    scheduled_for_pruning: true,
                    prune_after: None,
                },
                outdated: None,
                vulnerabilities: Vec::new(),
                is_project_local: false,
                match_indices: Vec::new(),
            },
            ToolRow {
                name: "rust".into(),
                entry: MiseToolEntry {
                    version: "1.96.0".into(),
                    requested_version: Some("stable".into()),
                    install_path: None,
                    source: Some(MiseToolSource {
                        kind: Some("mise.toml".into()),
                        path: Some("/tmp/repo/mise.toml".into()),
                    }),
                    installed: true,
                    active: true,
                    scheduled_for_pruning: false,
                    prune_after: None,
                },
                outdated: None,
                vulnerabilities: Vec::new(),
                is_project_local: true,
                match_indices: Vec::new(),
            },
        ];

        // Selecting prunable/inactive tool surfaces `p:prune` first, followed by `d:uninstall`
        state.list_states.tools.select(Some(0));
        let hints_prunable = footer_hints_for_state(&state);
        assert_eq!(hints_prunable.first(), Some(&("p", "prune")));
        assert_eq!(hints_prunable.get(1), Some(&("d", "uninstall")));

        // Moving to active configured tool surfaces `u:upgrade` first, then `d:unuse` and `e:edit`
        state.list_states.tools.select(Some(1));
        let hints_active = footer_hints_for_state(&state);
        assert_eq!(hints_active.first(), Some(&("u", "upgrade")));
        assert_eq!(hints_active.get(1), Some(&("d", "unuse")));
        assert!(hints_active.iter().any(|(k, _)| *k == "e"));

        // Switching to Audit sub-view surfaces `A:audit`
        state.tool_subview = ToolSubView::Audit;
        let hints_audit = footer_hints_for_state(&state);
        assert_eq!(hints_audit.first(), Some(&("A", "audit")));

        // Switching to Lock sub-view surfaces `L:lock`
        state.tool_subview = ToolSubView::Lock;
        let hints_lock = footer_hints_for_state(&state);
        assert_eq!(hints_lock.first(), Some(&("L", "lock")));
    }
}
