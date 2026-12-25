use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::widgets::ListState;

use crate::action::{
    Action, ConfigSubView, Domain, EnvFilter, EnvSubView, FocusArea, LogPanelMode, Panel,
    ProfileSpec, ScreenMode, TaskSubView, ToastLevel, ToolScope, ToolSubView,
};
use crate::events::{
    CommandLogEntry, CommandSource, JobId, JobOutputLine, JobRecord, JobStatus, TaskReplay,
};
use crate::mise::MiseClient;
use crate::mise::schema::{MiseTask, RegistryEntry, TaskHistoryEntry};
use crate::model::config::ConfigViewModel;
use crate::model::env::EnvViewModel;
use crate::model::fuzzy::fuzzy_match;
use crate::model::task_tree::{ScriptCache, TaskRow, TaskTree};
use crate::model::template::{ScaffoldKind, WorkspaceTemplate, build_scaffold_catalog};
use crate::model::tools::{RegistryMatch, ToolViewModel, filter_registry_entries};
use crate::runner::CommandLog;
use crate::stats::UsageTracker;

/// Default auto-re-mask duration for revealed secrets in the Env panel.
pub const SECRET_REVEAL_TTL: Duration = Duration::from_secs(30);

/// Double-click detection threshold for mouse interactions.
pub const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Double Ctrl-C force-quit window when background jobs are still running.
pub const FORCE_QUIT_WINDOW: Duration = Duration::from_secs(3);

/// Transient notification shown in the footer / toast banner.
#[derive(Debug, Clone)]
pub struct Toast {
    pub level: ToastLevel,
    pub message: String,
    pub expires_at: Instant,
}

impl Toast {
    pub fn new(level: ToastLevel, message: impl Into<String>, ttl: Duration) -> Self {
        Self {
            level,
            message: message.into(),
            expires_at: Instant::now() + ttl,
        }
    }
}

/// Bounded viewport scroll state for the right detail pane.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScrollState {
    pub offset: u16,
    pub content_len: u16,
    pub viewport_height: u16,
}

impl ScrollState {
    pub fn max_offset(&self) -> u16 {
        self.content_len.saturating_sub(self.viewport_height)
    }

    pub fn clamp(&mut self) {
        let max = self.max_offset();
        if self.offset > max {
            self.offset = max;
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        if delta > 0 {
            self.offset = self
                .offset
                .saturating_add(delta as u16)
                .min(self.max_offset());
        } else {
            self.offset = self.offset.saturating_sub((-delta) as u16);
        }
    }

    pub fn scroll_top(&mut self) {
        self.offset = 0;
    }

    pub fn scroll_bottom(&mut self) {
        self.offset = self.max_offset();
    }

    pub fn half_page(&self) -> isize {
        (self.viewport_height / 2).max(1) as isize
    }
}

/// Editable text input buffer with cursor index (Unicode char offset).
#[derive(Debug, Default, Clone)]
pub struct TextInput {
    pub value: String,
    pub cursor: usize,
}

impl TextInput {
    pub fn new(initial: impl Into<String>) -> Self {
        let value = initial.into();
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    pub fn insert_char(&mut self, c: char) {
        let byte_idx = self.byte_index_at(self.cursor);
        self.value.insert(byte_idx, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            let start = self.byte_index_at(self.cursor - 1);
            let end = self.byte_index_at(self.cursor);
            self.value.replace_range(start..end, "");
            self.cursor -= 1;
        }
    }

    pub fn delete_char(&mut self) {
        let len = self.value.chars().count();
        if self.cursor < len {
            let start = self.byte_index_at(self.cursor);
            let end = self.byte_index_at(self.cursor + 1);
            self.value.replace_range(start..end, "");
        }
    }

    pub fn delete_word_back(&mut self) {
        while self.cursor > 0 {
            let ch = self.value.chars().nth(self.cursor - 1);
            if ch.is_some_and(char::is_whitespace) {
                self.backspace();
            } else {
                break;
            }
        }
        while self.cursor > 0 {
            let ch = self.value.chars().nth(self.cursor - 1);
            if ch.is_some_and(char::is_whitespace) {
                break;
            }
            self.backspace();
        }
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.value.chars().count();
        self.cursor = (self.cursor + 1).min(len);
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.value.chars().count();
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn byte_index_at(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.value.len())
    }
}

/// Item displayed inside a Context Menu (`x`) or Command Palette (`:` / `Ctrl-p`).
#[derive(Debug, Clone)]
pub struct MenuItem {
    pub key_hint: String,
    pub label: String,
    pub description: String,
    pub action: Action,
    pub command_preview: Option<String>,
}

/// Pending high-impact / mutating action awaiting explicit confirmation.
#[derive(Debug, Clone)]
pub enum ConfirmAction {
    MiseCommand {
        args: Vec<String>,
        foreground: bool,
        reload_after: bool,
        label: String,
    },
    SetEnv(Box<Overlay>),
    QuitWithRunningJobs,
    ResetStats(StatsScope),
    ScaffoldTemplate {
        template: String,
        name: String,
        background: bool,
        force: bool,
    },
}

/// Target installation scope in the Registry Picker wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstallScope {
    #[default]
    Project,
    Global,
}

impl InstallScope {
    pub fn toggle(self) -> Self {
        match self {
            InstallScope::Project => InstallScope::Global,
            InstallScope::Global => InstallScope::Project,
        }
    }
}

/// Step-scoped state machine inside the Registry fuzzy search & install modal.
/// Each variant owns only the fields meaningful in that step.
#[derive(Debug, Clone)]
pub enum RegistryStep {
    SearchTool {
        query: TextInput,
        selected: usize,
    },
    PickVersion {
        tool: String,
        query: TextInput,
        selected: usize,
        versions: Vec<String>,
    },
    PickScope {
        tool: String,
        version: String,
        versions: Vec<String>,
        scope: InstallScope,
    },
}

/// Explicit focus target inside `Overlay::TaskArgsForm`.
/// Replaces `focused_field: usize` sentinel arithmetic and protects against async focus drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgsFocus {
    Field(usize),
    ExtraArgs,
    History(Option<usize>),
}

/// Explicit focus target inside `Overlay::EnvSetForm` (replaces raw `0 | 1 | 2` indices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvFormFocus {
    Key,
    Value,
    TargetFile,
}

/// Explicit create vs edit mode inside `Overlay::EnvSetForm`.
#[derive(Debug, Clone)]
pub enum EnvFormMode {
    Create { key: TextInput },
    Edit { fixed_key: String, masked: bool },
}

impl EnvFormMode {
    pub fn key_str(&self) -> &str {
        match self {
            EnvFormMode::Create { key } => &key.value,
            EnvFormMode::Edit { fixed_key, .. } => fixed_key,
        }
    }

    pub fn set_args(&self, target: &str, value: &str) -> Vec<String> {
        vec![
            "set".into(),
            "--file".into(),
            target.into(),
            format!("{}={value}", self.key_str().trim()),
        ]
    }

    pub fn needs_value(&self) -> bool {
        matches!(self, Self::Edit { masked: true, .. })
    }

    pub fn is_edit(&self) -> bool {
        matches!(self, EnvFormMode::Edit { .. })
    }

    pub fn next_focus(&self, current: EnvFormFocus) -> EnvFormFocus {
        match (self, current) {
            (EnvFormMode::Create { .. }, EnvFormFocus::Key) => EnvFormFocus::Value,
            (EnvFormMode::Create { .. }, EnvFormFocus::Value) => EnvFormFocus::TargetFile,
            (EnvFormMode::Create { .. }, EnvFormFocus::TargetFile) => EnvFormFocus::Key,
            (EnvFormMode::Edit { .. }, EnvFormFocus::Value) => EnvFormFocus::TargetFile,
            (EnvFormMode::Edit { .. }, EnvFormFocus::TargetFile | EnvFormFocus::Key) => {
                EnvFormFocus::Value
            }
        }
    }

    pub fn prev_focus(&self, current: EnvFormFocus) -> EnvFormFocus {
        match (self, current) {
            (EnvFormMode::Create { .. }, EnvFormFocus::Key) => EnvFormFocus::TargetFile,
            (EnvFormMode::Create { .. }, EnvFormFocus::Value) => EnvFormFocus::Key,
            (EnvFormMode::Create { .. }, EnvFormFocus::TargetFile) => EnvFormFocus::Value,
            (EnvFormMode::Edit { .. }, EnvFormFocus::Value) => EnvFormFocus::TargetFile,
            (EnvFormMode::Edit { .. }, EnvFormFocus::TargetFile | EnvFormFocus::Key) => {
                EnvFormFocus::Value
            }
        }
    }
}

/// Whether the `EnvSetForm` target file is still auto-routed or explicitly pinned by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetFilePolicy {
    #[default]
    AutoRouted,
    UserPinned,
}

/// Interactive input control kind for a `TaskArgsForm` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgFieldKind {
    Text,
    Bool {
        enabled: bool,
        default_on: bool,
        negate: Option<String>,
    },
    Choice {
        choices: Vec<String>,
        selected: Option<usize>,
    },
}

/// Structured input field for `mise tasks info` `usage_spec` arguments/flags.
#[derive(Debug, Clone)]
pub struct ArgField {
    pub name: String,
    pub flag: Option<String>,
    pub help: String,
    pub required: bool,
    pub kind: ArgFieldKind,
    pub edited: bool,
    pub input: TextInput,
}

impl ArgsFocus {
    pub fn detach_history(&mut self) {
        if let Self::History(index) = self {
            *index = None;
        }
    }

    pub fn leave_history(&mut self, fields: &[ArgField], extra: &mut TextInput) {
        if matches!(self, Self::History(_)) {
            *extra = TextInput::default();
            *self = if fields.is_empty() {
                Self::ExtraArgs
            } else {
                Self::Field(0)
            };
        }
    }

    pub fn active_fields<'a>(self, fields: &'a [ArgField], extra: &str) -> &'a [ArgField] {
        if matches!(self, Self::History(_)) && !extra.trim().is_empty() {
            &[]
        } else {
            fields
        }
    }

    pub fn build_args(
        self,
        fields: &[ArgField],
        extra: &str,
        state: &AppState,
        name: &str,
    ) -> Result<Vec<String>, (Self, String)> {
        let definition = state.domain_states.get_target(Domain::TaskInfo, Some(name));
        let mut args = Vec::new();
        if definition.is_loading() {
            return Err((self, "Loading task definition…".into()));
        }
        if let Some(error) = definition.error() {
            return Err((self, format!("Task info failed: {error}")));
        }
        if state
            .current_task(name)
            .is_some_and(|task| state.task_definition_unresolved(task))
        {
            return Err((self, "Task definition unavailable. Reopen the form.".into()));
        }
        if matches!(self, Self::History(_)) && !state.argument_metadata_ready(name) {
            return Err((
                self,
                "Cannot verify argument privacy. Wait for task and Env data.".into(),
            ));
        }
        let mut gap = None;
        for (i, field) in self.active_fields(fields, extra).iter().enumerate() {
            let before = args.len();
            field.append_cli_args(&mut args);
            if args.len() == before {
                if field.required {
                    return Err((
                        Self::Field(i),
                        format!("Required argument '{}' cannot be empty", field.name),
                    ));
                }
                if field.flag.is_none() {
                    gap.get_or_insert(i);
                }
            } else if field.flag.is_none()
                && let Some(first) = gap
            {
                return Err((
                    Self::Field(first),
                    format!("Fill '{}' before '{}'", fields[first].name, field.name),
                ));
            }
        }
        let on_error = if matches!(self, Self::History(_)) {
            self
        } else {
            Self::ExtraArgs
        };
        args.extend(
            crate::runner::split_shell_words(extra)
                .map_err(|_| (on_error, "Unterminated quote in arguments".into()))?,
        );
        if args.iter().any(|arg| arg.contains("••••")) {
            return Err((on_error, "Re-enter sensitive arguments".into()));
        }
        Ok(args)
    }
}

impl ArgField {
    pub(super) fn preserve_input(&mut self, old: &Self) -> bool {
        if !old.edited {
            return true;
        }
        match (&mut self.kind, &old.kind) {
            (ArgFieldKind::Text, ArgFieldKind::Text) => self.input = old.input.clone(),
            (
                ArgFieldKind::Bool {
                    enabled,
                    default_on,
                    negate,
                },
                ArgFieldKind::Bool { enabled: was, .. },
            ) if *was || !*default_on || negate.is_some() => *enabled = *was,
            (
                ArgFieldKind::Choice { choices, selected },
                ArgFieldKind::Choice {
                    choices: prior,
                    selected: old_idx,
                },
            ) => {
                *selected = old_idx
                    .and_then(|i| prior.get(i))
                    .and_then(|v| choices.iter().position(|c| c == v));
                if selected.is_none() && (old_idx.is_some() || self.required) {
                    return false;
                }
            }
            _ => return false,
        }
        self.edited = true;
        true
    }

    fn append_cli_args(&self, out: &mut Vec<String>) {
        match &self.kind {
            ArgFieldKind::Bool {
                enabled,
                default_on,
                negate,
            } => {
                if *enabled && let Some(flag) = &self.flag {
                    out.push(flag.clone());
                } else if !enabled
                    && *default_on
                    && let Some(flag) = negate
                {
                    out.push(flag.clone());
                }
            }
            ArgFieldKind::Choice { choices, selected } => {
                if let Some(val) = selected.and_then(|i| choices.get(i)) {
                    if let Some(flag) = &self.flag {
                        out.push(flag.clone());
                    }
                    out.push(val.clone());
                }
            }
            ArgFieldKind::Text => {
                let val = self.input.value.trim();
                if !val.is_empty() {
                    if let Some(flag) = &self.flag {
                        out.push(flag.clone());
                    }
                    out.push(val.to_string());
                }
            }
        }
    }
}

/// Target reachable via Avy/Ace-Window-style Jump Hints (`;`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpTarget {
    Panel(Panel),
    SubView(usize),
    ProfileSwitcher,
    ListRow {
        panel: Panel,
        focus: FocusArea,
        row_index: usize,
    },
}

/// On-screen jump hint label (1-char or prefix-free 2-char Avy code) and anchor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JumpHint {
    pub first: char,
    pub second: Option<char>,
    pub col: u16,
    pub row: u16,
    pub target: JumpTarget,
    pub visible: bool,
}

impl JumpHint {
    pub fn matches_prefix(self, prefix: Option<char>) -> bool {
        match prefix {
            None => true,
            Some(p) => self.first == p && self.second.is_some(),
        }
    }
}

/// Scope tab inside the TUI Usage Stats modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatsScope {
    #[default]
    Global,
    CurrentProject,
    Projects,
}

impl StatsScope {
    pub fn next(self) -> Self {
        match self {
            StatsScope::Global => StatsScope::CurrentProject,
            StatsScope::CurrentProject => StatsScope::Projects,
            StatsScope::Projects => StatsScope::Global,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            StatsScope::Global => StatsScope::Projects,
            StatsScope::CurrentProject => StatsScope::Global,
            StatsScope::Projects => StatsScope::CurrentProject,
        }
    }
}

/// Active modal overlay state.
#[derive(Debug, Clone, Default)]
pub enum Overlay {
    #[default]
    None,
    Invalidated(&'static str),
    InvalidatedEnv(Box<Overlay>),
    JumpHints {
        prefix: Option<char>,
    },
    UsageStats {
        scope: StatsScope,
        scroll: u16,
    },
    Help {
        query: TextInput,
        selected: usize,
    },
    Filter {
        panel: Panel,
        input: TextInput,
    },
    ContextMenu {
        title: String,
        items: Vec<MenuItem>,
        selected: usize,
    },
    CommandPalette {
        query: TextInput,
        selected: usize,
    },
    ProfileSwitcher {
        candidates: Vec<String>,
        input: TextInput,
        selected: usize,
    },
    Confirm {
        title: String,
        detail: String,
        command_preview: String,
        action: ConfirmAction,
    },
    TaskArgsForm {
        task_name: String,
        background: bool,
        force: bool,
        fields: Vec<ArgField>,
        extra_args: TextInput,
        recent_args: Vec<String>,
        focus: ArgsFocus,
    },
    RegistryPicker {
        step: RegistryStep,
    },
    EnvSetForm {
        mode: EnvFormMode,
        value: TextInput,
        sensitive_value: bool,
        target_files: Vec<String>,
        target_idx: Option<usize>,
        target_policy: TargetFilePolicy,
        focus: EnvFormFocus,
    },
    GenerateMenu {
        items: Vec<GenerateItem>,
        selected: usize,
    },
    TemplateScaffold {
        selected_template: usize,
        project_name: TextInput,
        validation: Result<PathBuf, &'static str>,
        background: bool,
        force: bool,
        return_to_generate: bool,
    },
}

#[derive(Debug, Clone)]
pub struct GenerateItem {
    pub label: String,
    pub description: String,
    pub command_preview: String,
    pub kind: GenerateKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenerateKind {
    MiseGenerate {
        args: Vec<String>,
        output_hint: &'static str,
    },
    WorkspaceTemplate {
        template_name: String,
    },
}

/// Foreground terminal handoff request executed by `main.rs` via `TerminalGuard`.
#[derive(Debug, Clone)]
pub enum ForegroundRequest {
    RunTask {
        name: String,
        args: Vec<String>,
        force: bool,
        scaffold: bool,
    },
    WatchTask {
        name: String,
    },
    EditFile {
        path: PathBuf,
        argv: Vec<String>,
        display_argv: Vec<String>,
    },
    RunMiseCommand {
        args: Vec<String>,
        wait_for_enter: bool,
        reload_after: bool,
        label: String,
    },
}

/// Persistent per-panel list scroll state (fixes list viewport jumping on every frame!).
#[derive(Debug, Default)]
pub struct PanelListStates {
    pub tasks: ListState,
    pub tools: ListState,
    pub env: ListState,
    pub config: ListState,
    pub jobs: ListState,
}

impl PanelListStates {
    pub fn get_mut(&mut self, panel: Panel) -> &mut ListState {
        match panel {
            Panel::Tasks => &mut self.tasks,
            Panel::Tools => &mut self.tools,
            Panel::Env => &mut self.env,
            Panel::Config => &mut self.config,
            Panel::Jobs => &mut self.jobs,
        }
    }

    pub fn get(&self, panel: Panel) -> &ListState {
        match panel {
            Panel::Tasks => &self.tasks,
            Panel::Tools => &self.tools,
            Panel::Env => &self.env,
            Panel::Config => &self.config,
            Panel::Jobs => &self.jobs,
        }
    }
}

/// Per-panel independent filter strings.
#[derive(Debug, Default, Clone)]
pub struct PanelFilters {
    pub tasks: String,
    pub tools: String,
    pub env: String,
    pub config: String,
    pub jobs: String,
}

impl PanelFilters {
    pub fn get(&self, panel: Panel) -> &str {
        match panel {
            Panel::Tasks => &self.tasks,
            Panel::Tools => &self.tools,
            Panel::Env => &self.env,
            Panel::Config => &self.config,
            Panel::Jobs => &self.jobs,
        }
    }

    pub fn get_mut(&mut self, panel: Panel) -> &mut String {
        match panel {
            Panel::Tasks => &mut self.tasks,
            Panel::Tools => &mut self.tools,
            Panel::Env => &mut self.env,
            Panel::Config => &mut self.config,
            Panel::Jobs => &mut self.jobs,
        }
    }
}

/// Explicit lifecycle state for an asynchronous `mise` domain fetch.
///
/// Replaces the uncoordinated `(loading_domains, requested_domains)` sets so that:
/// - Failed domains never silently lock out future retries
/// - Superseded in-flight requests revert to `Idle` on generation bump
/// - UI panels can distinguish `Idle` vs `Loading` (SWR) vs `Ready` vs `Failed`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DomainLoadState {
    #[default]
    Idle,
    Loading {
        generation: u64,
        request_id: Option<u64>,
        stale_summaries: BTreeSet<String>,
        has_stale_data: bool,
    },
    Ready {
        generation: u64,
    },
    Failed {
        generation: u64,
        error: String,
        has_stale_data: bool,
    },
}

impl DomainLoadState {
    pub fn is_loading(&self) -> bool {
        matches!(self, DomainLoadState::Loading { .. })
    }

    pub fn has_data(&self) -> bool {
        matches!(
            self,
            DomainLoadState::Ready { .. }
                | DomainLoadState::Loading {
                    has_stale_data: true,
                    ..
                }
                | DomainLoadState::Failed {
                    has_stale_data: true,
                    ..
                }
        )
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            DomainLoadState::Failed { error, .. } => Some(error.as_str()),
            _ => None,
        }
    }
}

/// Per-domain explicit async loading state machine table.
#[derive(Debug, Default, Clone)]
pub struct DomainStates {
    inner: BTreeMap<(Domain, Option<String>), DomainLoadState>,
}

impl DomainStates {
    pub fn get(&self, domain: Domain) -> &DomainLoadState {
        self.get_target(domain, None)
    }

    pub fn get_target(&self, domain: Domain, target: Option<&str>) -> &DomainLoadState {
        self.inner
            .get(&(domain, target.map(str::to_owned)))
            .unwrap_or(&DomainLoadState::Idle)
    }

    pub fn is_loading(&self, domain: Domain) -> bool {
        self.get(domain).is_loading()
    }

    pub fn any_loading(&self) -> bool {
        self.inner.values().any(DomainLoadState::is_loading)
    }

    pub fn loading_count(&self) -> usize {
        self.inner.values().filter(|s| s.is_loading()).count()
    }

    pub fn loading_domains(&self) -> impl Iterator<Item = Domain> + '_ {
        self.inner
            .iter()
            .filter(|(_, st)| st.is_loading())
            .map(|((d, _), _)| *d)
    }

    pub fn invalidate(&mut self, domain: Domain, target: Option<&str>) {
        self.inner.remove(&(domain, target.map(str::to_owned)));
    }

    pub fn needs_fetch(&self, domain: Domain, current_gen: u64) -> bool {
        match self.get(domain) {
            DomainLoadState::Idle | DomainLoadState::Failed { .. } => true,
            DomainLoadState::Loading { generation, .. } | DomainLoadState::Ready { generation } => {
                *generation < current_gen
            }
        }
    }

    pub fn mark_loading(&mut self, domain: Domain, generation: u64) {
        self.start(domain, None, generation, None);
    }

    pub fn start(
        &mut self,
        domain: Domain,
        target: Option<&str>,
        generation: u64,
        request_id: Option<u64>,
    ) {
        let has_stale_data = self.get_target(domain, target).has_data();
        self.inner.insert(
            (domain, target.map(str::to_owned)),
            DomainLoadState::Loading {
                generation,
                request_id,
                stale_summaries: BTreeSet::new(),
                has_stale_data,
            },
        );
    }

    pub(super) fn invalidate_task_summary(&mut self, name: &str) {
        for key in [
            (Domain::Tasks, None),
            (Domain::TaskInfo, Some(name.to_owned())),
        ] {
            if let Some(DomainLoadState::Loading {
                stale_summaries, ..
            }) = self.inner.get_mut(&key)
            {
                stale_summaries.insert(name.to_owned());
            }
        }
    }

    pub fn finish(
        &mut self,
        domain: Domain,
        target: Option<&str>,
        generation: u64,
        error: Option<String>,
    ) -> DomainLoadState {
        let next = match error {
            Some(error) => DomainLoadState::Failed {
                generation,
                error,
                has_stale_data: self.get_target(domain, target).has_data(),
            },
            None => DomainLoadState::Ready { generation },
        };
        self.inner
            .insert((domain, target.map(str::to_owned)), next)
            .unwrap_or_default()
    }

    pub fn clear_loading(&mut self) {
        for st in self.inner.values_mut() {
            if st.is_loading() {
                *st = DomainLoadState::Idle;
            }
        }
    }

    pub fn reset_all(&mut self) {
        self.inner.clear();
    }
}

/// Explicit double-Ctrl-C force-quit arming state when background jobs are running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuitGuard {
    #[default]
    Idle,
    Armed {
        expires_at: Instant,
    },
}

/// Top-level session lifecycle phase.
/// Makes `Active`, `ForegroundHandoff`, and `Exiting` strictly mutually exclusive.
#[derive(Debug, Clone, Default)]
pub enum SessionPhase {
    #[default]
    Active,
    ForegroundHandoff(ForegroundRequest),
    Exiting,
}

/// Event-loop wakeup strategy separating 10Hz spinner animation from exact timer deadlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeupSchedule {
    /// Active spinners or running background jobs require 10Hz ticks.
    Animate,
    /// Only timed expirations (toasts, secret reveal TTL, Ctrl-C guard) are pending:
    /// sleep until the exact earliest deadline instead of polling at 10Hz.
    Deadline(Instant),
    /// Truly idle: block with 0% CPU until an input, resize, or async event arrives.
    Idle,
}

#[derive(Debug, Clone)]
pub struct LastTask {
    pub name: String,
    pub replay: Option<TaskReplay>,
}

/// Central read/write state of lazymise 2.0.
/// `ui::render` reads fields and mutates ONLY `list_states` and `detail_scroll.viewport_height/content_len`.
pub struct AppState {
    pub workdir: PathBuf,
    pub profile: ProfileSpec,
    pub generation: u64,
    pub session: SessionPhase,
    pub quit_guard: QuitGuard,
    pub dirty: bool,
    pub tick_count: u64,

    // Layout & navigation
    pub active_panel: Panel,
    pub focus: FocusArea,
    pub screen_mode: ScreenMode,
    pub log_mode: LogPanelMode,
    pub task_subview: TaskSubView,
    pub tool_subview: ToolSubView,
    pub env_subview: EnvSubView,
    pub config_subview: ConfigSubView,
    pub overlay: Overlay,
    pub filters: PanelFilters,
    pub list_states: PanelListStates,
    pub detail_scroll: ScrollState,
    pub auto_follow: bool,

    // Async loading status & feedback
    pub domain_states: DomainStates,
    pub toasts: Vec<Toast>,
    pub(super) last_click: Option<super::mouse::ListClick>,

    // Panel 1: Tasks
    pub tasks: Vec<MiseTask>,
    pub show_hidden_tasks: bool,
    pub monorepo_all_tasks: bool,
    pub collapsed_groups: BTreeSet<String>,
    pub task_rows: Vec<TaskRow>,
    pub script_cache: ScriptCache,
    pub task_info_cache: HashMap<String, MiseTask>,
    pub task_deps_cache: HashMap<String, Vec<String>>,
    pub task_history_cache: HashMap<String, Vec<TaskHistoryEntry>>,
    pub last_task: Option<LastTask>,

    // Panel 2: Tools
    pub tools_vm: ToolViewModel,
    pub tool_scope: ToolScope,
    pub registry: Vec<RegistryEntry>,

    // Panel 3: Env
    pub env_vm: EnvViewModel,
    pub env_filter: EnvFilter,
    pub revealed_env_keys: HashMap<String, Instant>,

    // Panel 4: Config & Health (+ legacy workspace templates)
    pub config_vm: ConfigViewModel,
    pub templates: Vec<WorkspaceTemplate>,
    pub selected_daemon_idx: usize,

    // Panel 5: Jobs & Command Log
    pub jobs: BTreeMap<JobId, JobRecord>,
    pub latest_task_job: HashMap<String, JobId>,
    pub command_log: CommandLog,
    pub show_internal_commands: bool,
    pub selected_job_id: Option<JobId>,

    // Local usage frequency analytics (in-memory delta + optional disk persistence)
    pub stats: UsageTracker,
}

impl AppState {
    pub fn new(workdir: PathBuf, profile: ProfileSpec, initial_panel: Panel) -> Self {
        let mut collapsed_groups = BTreeSet::new();
        collapsed_groups.insert("[global]".to_string());
        let stats = UsageTracker::in_memory(&workdir);
        Self {
            workdir,
            profile: profile.filter(|s| !s.trim().is_empty()),
            generation: 0,
            session: SessionPhase::Active,
            quit_guard: QuitGuard::Idle,
            dirty: true,
            tick_count: 0,
            active_panel: initial_panel,
            focus: if initial_panel == Panel::Jobs {
                FocusArea::Log
            } else {
                FocusArea::Sidebar
            },
            screen_mode: ScreenMode::Normal,
            log_mode: LogPanelMode::Compact,
            task_subview: TaskSubView::Spec,
            tool_subview: ToolSubView::Details,
            env_subview: EnvSubView::Detail,
            config_subview: ConfigSubView::File,
            overlay: Overlay::None,
            filters: PanelFilters::default(),
            list_states: PanelListStates::default(),
            detail_scroll: ScrollState::default(),
            auto_follow: true,
            domain_states: DomainStates::default(),
            toasts: Vec::new(),
            last_click: None,
            tasks: Vec::new(),
            show_hidden_tasks: false,
            monorepo_all_tasks: false,
            collapsed_groups,
            task_rows: Vec::new(),
            script_cache: ScriptCache::new(),
            task_info_cache: HashMap::new(),
            task_deps_cache: HashMap::new(),
            task_history_cache: HashMap::new(),
            last_task: None,
            tools_vm: ToolViewModel::default(),
            tool_scope: ToolScope::All,
            registry: Vec::new(),
            env_vm: EnvViewModel::default(),
            env_filter: EnvFilter::All,
            revealed_env_keys: HashMap::new(),
            config_vm: ConfigViewModel::default(),
            templates: Vec::new(),
            selected_daemon_idx: 0,
            jobs: BTreeMap::new(),
            latest_task_job: HashMap::new(),
            command_log: CommandLog::default(),
            show_internal_commands: false,
            selected_job_id: None,
            stats,
        }
    }

    pub fn push_toast(&mut self, level: ToastLevel, msg: impl Into<String>) {
        let ttl = match level {
            ToastLevel::Error | ToastLevel::Warning => Duration::from_secs(5),
            ToastLevel::Info | ToastLevel::Success => Duration::from_secs(3),
        };
        self.toasts.push(Toast::new(level, msg, ttl));
        if self.toasts.len() > 5 {
            self.toasts.remove(0);
        }
        self.dirty = true;
    }

    pub fn prune_expired_toasts(&mut self) -> bool {
        let now = Instant::now();
        let before = self.toasts.len();
        self.toasts.retain(|t| t.expires_at > now);
        let expired_secrets_before = self.revealed_env_keys.len();
        self.revealed_env_keys.retain(|_, exp| *exp > now);
        let expired_ctrl_c = matches!(
            self.quit_guard,
            QuitGuard::Armed { expires_at } if expires_at <= now
        );
        if expired_ctrl_c {
            self.quit_guard = QuitGuard::Idle;
        }
        self.toasts.len() != before
            || self.revealed_env_keys.len() != expired_secrets_before
            || expired_ctrl_c
    }

    pub fn is_exiting(&self) -> bool {
        matches!(self.session, SessionPhase::Exiting)
    }

    pub fn request_exit(&mut self) {
        self.session = SessionPhase::Exiting;
    }

    pub fn request_foreground(&mut self, req: ForegroundRequest) {
        if matches!(self.session, SessionPhase::Active) {
            self.session = SessionPhase::ForegroundHandoff(req);
        }
    }

    pub fn pending_foreground(&self) -> Option<&ForegroundRequest> {
        match &self.session {
            SessionPhase::ForegroundHandoff(req) => Some(req),
            _ => None,
        }
    }

    pub fn take_foreground_request(&mut self) -> Option<ForegroundRequest> {
        match std::mem::replace(&mut self.session, SessionPhase::Active) {
            SessionPhase::ForegroundHandoff(req) => Some(req),
            other => {
                self.session = other;
                None
            }
        }
    }

    pub fn is_force_quit_armed(&self) -> bool {
        matches!(
            self.quit_guard,
            QuitGuard::Armed { expires_at } if expires_at > Instant::now()
        )
    }

    pub fn active_toast(&self) -> Option<&Toast> {
        self.toasts.last()
    }

    pub fn update_job_status(&mut self, id: JobId, status: JobStatus) -> Option<&JobRecord> {
        let job = self.jobs.get_mut(&id)?;
        if !job.status.is_running() {
            return None;
        }
        job.status = status.clone();
        self.update_log(|state| state.command_log.update_job_status(id, status));
        self.jobs.get(&id)
    }

    pub fn running_jobs_count(&self) -> usize {
        self.jobs.values().filter(|j| j.status.is_running()).count()
    }

    pub fn is_domain_loading(&self, domain: Domain) -> bool {
        self.active_load(domain).is_loading()
    }

    pub fn domain_error(&self, domain: Domain) -> Option<&str> {
        self.active_load(domain).error()
    }

    fn active_load(&self, domain: Domain) -> &DomainLoadState {
        let target = match domain {
            Domain::TaskInfo | Domain::TaskDeps | Domain::TaskHistory => {
                self.selected_task().map(|t| t.name.as_str())
            }
            Domain::ToolDetail => self.selected_tool().map(|t| t.name.as_str()),
            Domain::ToolVersions => match &self.overlay {
                Overlay::RegistryPicker {
                    step:
                        RegistryStep::PickVersion { tool, .. } | RegistryStep::PickScope { tool, .. },
                } => Some(tool.as_str()),
                _ => None,
            },
            _ => None,
        };
        self.domain_states.get_target(domain, target)
    }

    pub fn wakeup_schedule(&self) -> WakeupSchedule {
        if self.domain_states.any_loading() || self.running_jobs_count() > 0 {
            return WakeupSchedule::Animate;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };
        for toast in &self.toasts {
            consider(toast.expires_at);
        }
        let now = Instant::now();
        for &exp in self.revealed_env_keys.values() {
            let remaining = exp.saturating_duration_since(now);
            consider(
                exp - Duration::from_secs(
                    remaining.saturating_sub(Duration::from_nanos(1)).as_secs(),
                ),
            );
        }
        if let QuitGuard::Armed { expires_at } = self.quit_guard {
            consider(expires_at);
        }
        match earliest {
            Some(at) => WakeupSchedule::Deadline(at),
            None => WakeupSchedule::Idle,
        }
    }

    pub fn has_active_animations(&self) -> bool {
        matches!(self.wakeup_schedule(), WakeupSchedule::Animate)
    }

    pub fn domain_ready(&self, domain: Domain) -> bool {
        matches!(self.domain_states.get(domain), DomainLoadState::Ready { generation } if *generation == self.generation)
    }

    pub fn templates_ready(&self) -> bool {
        self.domain_ready(Domain::Templates)
    }

    pub fn current_task(&self, name: &str) -> Option<&MiseTask> {
        if !self.domain_ready(Domain::Tasks) {
            return None;
        }
        self.tasks.iter().find(|task| {
            task.name == name
                && crate::model::task_tree::task_in_scope(
                    task,
                    self.show_hidden_tasks,
                    self.monorepo_all_tasks,
                )
        })
    }

    pub fn task_requires_tty(&self, name: &str) -> bool {
        self.tasks
            .iter()
            .filter(|t| t.name == name)
            .chain(self.task_info_cache.get(name))
            .any(|t| t.interactive || t.raw)
    }

    pub fn sensitive_arg_key(&self, name: &str) -> bool {
        let key = name.trim_start_matches('-');
        self.env_vm.is_sensitive(key)
            || self
                .env_vm
                .is_sensitive(&key.replace('-', "_").to_ascii_uppercase())
    }

    pub fn task_definition_unresolved(&self, task: &MiseTask) -> bool {
        let info = self
            .domain_states
            .get_target(Domain::TaskInfo, Some(&task.name));
        info.is_loading()
            || info.error().is_some()
            || (task.usage_spec.is_none()
                && !self.task_info_cache.contains_key(&task.name)
                && !task.usage.trim().is_empty())
    }

    pub fn argument_metadata_ready(&self, name: &str) -> bool {
        self.env_ready() && self.task_argument_definition_ready(name)
    }

    pub(super) fn task_argument_definition_ready(&self, name: &str) -> bool {
        let definition = self.domain_states.get_target(Domain::TaskInfo, Some(name));
        !definition.is_loading()
            && definition.error().is_none()
            && self.current_task(name).is_some_and(|task| {
                task.usage_spec.is_some() || self.task_info_cache.contains_key(name)
            })
    }

    pub fn sensitive_task_args(&self, name: &str, args: &[String]) -> bool {
        !args.is_empty()
            && (!self.argument_metadata_ready(name) || self.known_sensitive_args(name, args))
    }

    pub(crate) fn task_replay(
        &self,
        name: &str,
        args: &[String],
        background: bool,
        force: bool,
        scaffold: bool,
    ) -> TaskReplay {
        TaskReplay {
            args: self
                .task_args_visible(name, args, scaffold)
                .then(|| args.to_vec()),
            profile: self.profile.clone(),
            background,
            force,
            scaffold,
        }
    }

    fn known_sensitive_args(&self, name: &str, args: &[String]) -> bool {
        if args.is_empty() {
            return false;
        }
        if args.iter().any(|arg| {
            arg.contains("••••")
                || arg.split_once('=').map_or_else(
                    || arg.starts_with('-') && self.sensitive_arg_key(arg),
                    |(key, value)| {
                        self.sensitive_arg_key(key)
                            || value
                                .split_once('=')
                                .is_some_and(|(key, _)| self.sensitive_arg_key(key))
                    },
                )
        }) {
            return true;
        }
        self.tasks
            .iter()
            .filter(|t| t.name == name)
            .chain(self.task_info_cache.get(name))
            .filter_map(|t| t.usage_spec.as_ref())
            .any(|spec| {
                spec.cmd
                    .args
                    .iter()
                    .any(|a| self.sensitive_arg_key(&a.name))
                    || spec.cmd.flags.iter().any(|f| {
                        (self.sensitive_arg_key(&f.name)
                            || f.long
                                .iter()
                                .chain(&f.short)
                                .any(|key| self.sensitive_arg_key(key))
                            || f.arg
                                .as_ref()
                                .is_some_and(|a| self.sensitive_arg_key(&a.name)))
                            && args.iter().any(|arg| {
                                let key = arg.split('=').next().unwrap_or_default();
                                key.strip_prefix("--") == Some(f.name.as_str())
                                    || f.long
                                        .iter()
                                        .any(|l| key.strip_prefix("--") == Some(l.as_str()))
                                    || f.short.iter().any(|s| {
                                        key.strip_prefix('-').is_some_and(|k| k.starts_with(s))
                                    })
                            })
                    })
            })
    }

    pub fn known_sensitive_field(&self, name: &str, field: &ArgField) -> bool {
        let mut args = Vec::new();
        field.append_cli_args(&mut args);
        if args.is_empty()
            && let Some(flag) = &field.flag
        {
            args.push(flag.clone());
        }
        self.sensitive_arg_key(&field.name) || self.known_sensitive_args(name, &args)
    }

    pub(super) fn known_sensitive_input(&self, name: &str, input: &str) -> bool {
        self.known_sensitive_args(name, &crate::runner::foreground::draft_shell_words(input).0)
    }

    pub(super) fn protect_task_draft(&mut self) {
        if let Overlay::TaskArgsForm {
            task_name,
            fields,
            extra_args,
            ..
        } = &self.overlay
            && (fields
                .iter()
                .any(|field| self.known_sensitive_field(task_name, field))
                || self.known_sensitive_input(task_name, &extra_args.value))
        {
            self.overlay =
                Overlay::Invalidated("Argument metadata changed. Re-enter sensitive arguments.");
        }
    }

    pub fn mask_task_input(&self, name: &str, input: &str) -> bool {
        !input.is_empty()
            && !crate::runner::split_shell_words(input)
                .is_ok_and(|args| !self.sensitive_task_args(name, &args))
    }

    pub fn can_recall_args(&self, name: &str, entry: &str) -> bool {
        crate::runner::split_shell_words(entry)
            .is_ok_and(|args| !args.is_empty() && !self.known_sensitive_args(name, &args))
    }

    pub(super) fn task_args_visible(&self, name: &str, args: &[String], scaffold: bool) -> bool {
        if !scaffold {
            return !self.sensitive_task_args(name, args);
        }
        name == "new"
            && self.env_ready()
            && self.templates_ready()
            && matches!(args, [template, _] if self.templates.iter().any(|t| &t.name == template))
            && self
                .current_task(name)
                .is_some_and(|task| crate::app::reducer::should_open_template_scaffold(self, task))
            && !self.known_sensitive_args(name, args)
    }

    pub fn task_display_args(
        &self,
        name: &str,
        args: &[String],
        force: bool,
        scaffold: bool,
    ) -> Vec<String> {
        let safe = if self.task_args_visible(name, args, scaffold) {
            args.to_vec()
        } else {
            vec!["••••••••".into()]
        };
        crate::runner::BackgroundRunner::task_args(name.into(), safe, force)
    }

    pub fn scaffold_command(&self, template: &str, name: &str, force: bool) -> String {
        use crate::runner::BackgroundRunner;
        let args =
            BackgroundRunner::task_args("new".into(), vec![template.into(), name.into()], force);
        let full = BackgroundRunner::build_mise_args(&self.workdir, &self.profile, &args);
        format!(
            "mise {}",
            crate::runner::foreground::join_shell_words(&full)
        )
    }

    pub fn format_mise_command(&self, args: &[String]) -> String {
        let mut parts = vec!["mise".to_string()];
        if let Some(profile) = self
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            parts.extend(["-E".to_string(), profile.to_string()]);
        }
        parts.extend_from_slice(args);
        crate::runner::foreground::join_shell_words(&parts)
    }

    pub fn env_ready(&self) -> bool {
        self.domain_ready(Domain::Env)
    }

    pub fn env_save_error(
        &self,
        mode: &EnvFormMode,
        value: &str,
        sensitive: bool,
    ) -> Option<&'static str> {
        if mode.needs_value() || value.contains("••••") {
            Some("Enter a new value or press Ctrl-u to explicitly clear it")
        } else if !self.env_ready() {
            Some("Env redaction data unavailable. Wait for loading or reload before saving.")
        } else if sensitive && !value.is_empty() && !self.env_vm.is_sensitive(mode.key_str().trim())
        {
            Some("Clear the sensitive value and re-enter it for this key")
        } else {
            None
        }
    }

    pub fn update_env_form(&mut self) {
        let form = match &mut self.overlay {
            Overlay::InvalidatedEnv(form) => form.as_mut(),
            other => other,
        };
        if let Overlay::EnvSetForm {
            mode,
            sensitive_value,
            target_policy,
            target_idx,
            ..
        } = form
        {
            let sensitive_key = self.env_vm.is_sensitive(mode.key_str().trim());
            *sensitive_value |= sensitive_key;
            if !mode.is_edit() && *target_policy == TargetFilePolicy::AutoRouted {
                *target_idx = Some(usize::from(*sensitive_value));
            }
        }
    }

    pub fn invalidate_env_confirmation(&mut self) {
        if let Overlay::Confirm {
            action: ConfirmAction::SetEnv(form),
            ..
        } = &mut self.overlay
        {
            self.overlay = Overlay::InvalidatedEnv(std::mem::take(form));
        }
    }

    /// Format a `mise` CLI command for display / Command Log while redacting sensitive
    /// `mise set KEY=VAL` values so secrets never leak into modals or logs.
    pub fn format_mise_command_safe(&self, args: &[String], sensitive_value: bool) -> String {
        let is_set = args.first().map(String::as_str) == Some("set");
        if !is_set {
            return self.format_mise_command(args);
        }
        let mut safe_args = args.to_vec();
        if let Some(arg) = safe_args.last_mut()
            && let Some((k, value)) = arg.split_once('=')
            && !value.is_empty()
            && (sensitive_value || !self.env_ready() || self.env_vm.is_sensitive(k))
        {
            *arg = format!("{k}=••••••••");
        }
        self.format_mise_command(&safe_args)
    }

    pub(crate) fn redact_editor_program(&self, program: &str) -> String {
        self.redact_editor_token(program)
    }

    pub(crate) fn redact_editor_args(&self, args: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len());
        let mut redact_next = false;
        for arg in args {
            if redact_next {
                out.push("••••••••".to_string());
                redact_next = false;
                continue;
            }
            if arg.starts_with('-') && !arg.contains('=') && self.sensitive_arg_key(arg) {
                out.push(arg.clone());
                redact_next = true;
                continue;
            }
            out.push(self.redact_editor_token(arg));
        }
        out
    }

    fn redact_editor_token(&self, token: &str) -> String {
        let Some((key, value)) = token.split_once('=') else {
            return token.to_string();
        };
        if value.is_empty() {
            return token.to_string();
        }
        let key_sensitive =
            self.sensitive_arg_key(key) || (!key.starts_with('-') && !self.env_ready());
        if key_sensitive {
            return format!("{key}=••••••••");
        }
        if let Some((inner_key, inner_val)) = value.split_once('=')
            && !inner_val.is_empty()
            && (self.sensitive_arg_key(inner_key) || !self.env_ready())
        {
            return format!("{key}={inner_key}=••••••••");
        }
        token.to_string()
    }

    pub(super) fn build_task_rows(&self) -> Vec<TaskRow> {
        let mut tree = TaskTree {
            collapsed: self.collapsed_groups.iter().cloned().collect(),
            show_hidden: self.show_hidden_tasks,
            monorepo_all: self.monorepo_all_tasks,
            rows: Vec::new(),
        };
        tree.rebuild(&self.tasks, &self.filters.tasks);
        tree.rows
    }

    pub fn rebuild_task_rows(&mut self) {
        self.task_rows = self.build_task_rows();
        self.clamp_panel_selection(Panel::Tasks);
        self.preload_selected_content();
    }

    pub fn rebuild_tools(&mut self) {
        self.tools_vm
            .rebuild(&self.workdir, self.tool_scope, &self.filters.tools);
        self.clamp_panel_selection(Panel::Tools);
    }

    pub fn rebuild_env(&mut self) {
        self.env_vm
            .rebuild(&self.workdir, self.env_filter, &self.filters.env);
        self.clamp_panel_selection(Panel::Env);
    }

    pub fn rebuild_config(&mut self) {
        self.config_vm.rebuild(&self.filters.config);
        self.clamp_panel_selection(Panel::Config);
        self.preload_selected_content();
    }

    pub fn rebuild_panel(&mut self, panel: Panel) {
        match panel {
            Panel::Tasks => self.rebuild_task_rows(),
            Panel::Tools => self.rebuild_tools(),
            Panel::Env => self.rebuild_env(),
            Panel::Config => self.rebuild_config(),
            Panel::Jobs => self.clamp_panel_selection(Panel::Jobs),
        }
    }

    /// Preload the currently selected task script or config file into memory caches
    /// so `ui::render` never performs disk I/O.
    pub fn preload_selected_content(&mut self) {
        if let Some(task) = self.selected_task().cloned() {
            let _ = self.script_cache.preload_task(&task);
        }
        if let Some(cfg) = self.selected_config().cloned() {
            self.config_vm.preload_file(PathBuf::from(cfg.entry.path));
        }
    }

    pub(super) fn update_log(&mut self, change: impl FnOnce(&mut Self)) {
        let selected = self.selected_command_log_entry().map(|e| (e.source, e.id));
        change(self);
        let index = selected.and_then(|key| {
            self.filtered_command_log()
                .iter()
                .position(|e| (e.source, e.id) == key)
        });
        if selected.is_some() {
            self.list_states.jobs.select(index);
        } else {
            self.clamp_panel_selection(Panel::Jobs);
        }
        if self.active_panel == Panel::Jobs || self.focus == FocusArea::Log {
            self.selected_job_id = self.selected_command_log_entry().and_then(|e| e.job_id);
        }
    }

    pub fn filtered_command_log(&self) -> Vec<&CommandLogEntry> {
        let raw = self.command_log.filtered(self.show_internal_commands);
        let q = self.filters.jobs.trim();
        if q.is_empty() {
            return raw;
        }
        raw.into_iter()
            .filter(|entry| {
                fuzzy_match(q, &entry.command).is_some()
                    || entry
                        .summary
                        .as_deref()
                        .is_some_and(|s| fuzzy_match(q, s).is_some())
            })
            .collect()
    }

    pub fn current_list_len(&self, panel: Panel) -> usize {
        match panel {
            Panel::Tasks => self.task_rows.len(),
            Panel::Tools => self.tools_vm.rows.len(),
            Panel::Env => self.env_vm.rows.len(),
            Panel::Config => self.config_vm.rows.len(),
            Panel::Jobs => self.filtered_command_log().len(),
        }
    }

    pub fn clamp_panel_selection(&mut self, panel: Panel) {
        let len = self.current_list_len(panel);
        let ls = self.list_states.get_mut(panel);
        if len == 0 {
            ls.select(None);
        } else {
            let next = ls.selected().unwrap_or(0).min(len - 1);
            ls.select(Some(next));
        }
    }

    pub fn clamp_all_selections(&mut self) {
        for panel in Panel::ALL {
            self.clamp_panel_selection(panel);
        }
    }

    pub fn selected_task(&self) -> Option<&MiseTask> {
        let idx = self.list_states.tasks.selected()?;
        self.task_rows.get(idx).and_then(TaskRow::as_task)
    }

    pub fn selected_task_with_info(&self) -> Option<&MiseTask> {
        let task = self.selected_task()?;
        self.task_info_cache.get(&task.name).or(Some(task))
    }

    pub fn selected_task_job(&self) -> Option<&JobRecord> {
        let task = self.selected_task()?;
        let job_id = self.latest_task_job.get(&task.name)?;
        self.jobs.get(job_id)
    }

    pub fn selected_tool(&self) -> Option<&crate::model::tools::ToolRow> {
        let idx = self.list_states.tools.selected()?;
        self.tools_vm.rows.get(idx)
    }

    pub fn selected_env(&self) -> Option<&crate::model::env::EnvRow> {
        let idx = self.list_states.env.selected()?;
        self.env_vm.rows.get(idx)
    }

    pub fn selected_config(&self) -> Option<&crate::model::config::ConfigFileRow> {
        let idx = self.list_states.config.selected()?;
        self.config_vm.rows.get(idx)
    }

    pub fn selected_command_log_entry(&self) -> Option<&CommandLogEntry> {
        let entries = self.filtered_command_log();
        let idx = self.list_states.jobs.selected()?;
        entries.get(idx).copied()
    }

    pub fn selected_job_record(&self) -> Option<&JobRecord> {
        self.selected_command_log_entry()
            .and_then(|entry| entry.job_id)
            .and_then(|id| self.jobs.get(&id))
    }

    pub fn is_env_revealed(&self, key: &str) -> bool {
        self.revealed_env_keys
            .get(key)
            .is_some_and(|exp| *exp > Instant::now())
    }

    pub fn env_reveal_remaining_secs(&self, key: &str) -> Option<u64> {
        let exp = self.revealed_env_keys.get(key)?;
        let now = Instant::now();
        (*exp > now).then(|| exp.duration_since(now).as_secs_f64().ceil() as u64)
    }

    pub fn filtered_registry(&self, query: &str) -> Vec<RegistryMatch> {
        let src = if !self.tools_vm.registry.is_empty() {
            &self.tools_vm.registry
        } else {
            &self.registry
        };
        filter_registry_entries(src, query)
    }

    pub fn discover_profile_candidates(&self) -> Vec<String> {
        let mut out = vec!["default".to_string()];
        let discovered = MiseClient::new(&self.workdir).discover_profiles();
        for p in discovered {
            if !out.contains(&p) {
                out.push(p);
            }
        }
        if let Some(active) = self.profile.as_deref()
            && !out.iter().any(|p| p == active)
        {
            out.push(active.to_string());
        }
        out
    }

    pub fn build_generate_items(&self) -> Vec<GenerateItem> {
        build_scaffold_catalog(&self.templates)
            .into_iter()
            .map(|entry| GenerateItem {
                label: entry.label,
                description: entry.description,
                command_preview: match &entry.kind {
                    ScaffoldKind::WorkspaceTemplate { template_name, .. } => {
                        self.scaffold_command(template_name, "<name>", false)
                    }
                    ScaffoldKind::MiseGenerate {
                        command_preview, ..
                    } => (*command_preview).into(),
                },
                kind: match entry.kind {
                    ScaffoldKind::MiseGenerate {
                        args, output_hint, ..
                    } => GenerateKind::MiseGenerate { args, output_hint },
                    ScaffoldKind::WorkspaceTemplate { template_name, .. } => {
                        GenerateKind::WorkspaceTemplate { template_name }
                    }
                },
            })
            .collect()
    }

    pub fn record_foreground_result(
        &mut self,
        req: &ForegroundRequest,
        code: i32,
        duration_ms: u128,
        job_id: JobId,
    ) {
        let status = if code == 0 {
            JobStatus::Success { duration_ms }
        } else {
            JobStatus::Failed { code, duration_ms }
        };
        let (label, task_name, command_display) = match req {
            ForegroundRequest::RunTask {
                name,
                args,
                force,
                scaffold,
            } => {
                let cmd = self.task_display_args(name, args, *force, *scaffold);
                (
                    format!("task:{name}"),
                    Some(name.clone()),
                    self.format_mise_command(&cmd),
                )
            }
            ForegroundRequest::WatchTask { name } => (
                format!("watch:{name}"),
                Some(name.clone()),
                self.format_mise_command(&["watch".to_string(), "-t".to_string(), name.clone()]),
            ),
            ForegroundRequest::EditFile {
                path, display_argv, ..
            } => (
                format!("edit:{}", path.display()),
                None,
                crate::runner::foreground::join_shell_words(display_argv),
            ),
            ForegroundRequest::RunMiseCommand { args, label, .. } => (
                label.clone(),
                None,
                self.format_mise_command_safe(args, false),
            ),
        };
        let task_replay = match req {
            ForegroundRequest::RunTask {
                name,
                args,
                force,
                scaffold,
            } => Some(self.task_replay(name, args, false, *force, *scaffold)),
            _ => None,
        };

        let summary = format!("exit {code} ({:.2}s)", duration_ms as f64 / 1000.0);
        let record = JobRecord {
            id: job_id,
            label: label.clone(),
            task_name: task_name.clone(),
            task_replay,
            command_display: command_display.clone(),
            pid: None,
            started_at: Instant::now(),
            status: status.clone(),
            lines: vec![JobOutputLine {
                text: format!("(ran in foreground TTY: `{command_display}`, {summary})"),
                is_stderr: code != 0,
            }],
        };

        self.jobs.insert(job_id, record);
        if let Some(t) = task_name {
            self.latest_task_job.insert(t, job_id);
        }
        self.update_log(|state| {
            state.command_log.record(
                CommandSource::User,
                command_display,
                Some(job_id),
                status,
                Some(summary.clone()),
            );
        });

        let level = if code == 0 {
            ToastLevel::Success
        } else {
            ToastLevel::Error
        };
        self.push_toast(level, format!("{label}: {summary}"));
    }

    pub fn spinner_char(&self) -> char {
        const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        FRAMES[(self.tick_count as usize) % FRAMES.len()]
    }
}
