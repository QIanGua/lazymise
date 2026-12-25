use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::action::{
    Action, ConfigSubView, Domain, EnvSubView, FocusArea, LogPanelMode, Panel, TaskSubView,
    ToastLevel, ToolSubView,
};
use crate::app::keymap::{KeyContext, context_menu_items, help_entries, palette_items};
use crate::app::state::{
    AppState, ArgField, ArgFieldKind, ArgsFocus, ConfirmAction, DomainLoadState, EnvFormFocus,
    EnvFormMode, FORCE_QUIT_WINDOW, ForegroundRequest, LastTask, Overlay, QuitGuard, RegistryStep,
    SECRET_REVEAL_TTL, StatsScope, TargetFilePolicy, TextInput,
};
use crate::events::{
    CommandSource, JobId, JobOutputLine, JobRecord, JobStatus, MiseDataEvent, MisePayload,
    RunnerEvent, TaskReplay,
};
use crate::mise::loader::MiseLoader;
use crate::mise::schema::MiseTask;
use crate::model::task_tree::{TaskRow, task_group_key};
use crate::runner::{
    BackgroundRunner, KillOutcome, command_exists, copy_to_clipboard_detailed,
    find_task_line_in_file, find_tool_line_in_file, split_shell_words,
};

fn command_domain(args: &[String]) -> Option<Domain> {
    match args.first()?.as_str() {
        "upgrade" | "uninstall" | "unuse" | "install" | "prune" => Some(Domain::Tools),
        "trust" => Some(Domain::Config),
        "unset" => Some(Domain::Env),
        "daemons" => Some(Domain::Daemons),
        _ => None,
    }
}

fn query_ready(state: &mut AppState, domain: Domain, loader: Option<&MiseLoader>) -> bool {
    if state.domain_ready(domain) {
        return true;
    }
    let error = state.domain_error(domain).map(str::to_owned);
    if domain != Domain::Audit
        && let Some(loader) = loader
        && state.domain_states.needs_fetch(domain, state.generation)
    {
        request_query(state, loader, domain);
    }
    let message = if let Some(error) = error {
        format!("{domain} failed: {error}")
    } else if state.is_domain_loading(domain) {
        format!("Loading {domain}. Try again when ready.")
    } else if domain == Domain::Audit {
        "Audit not run. Press A in Tools first.".into()
    } else {
        format!("{domain} unavailable. Refresh first.")
    };
    state.push_toast(ToastLevel::Warning, message);
    false
}

fn command_ready(state: &mut AppState, args: &[String], loader: Option<&MiseLoader>) -> bool {
    let query = match args {
        [cmd] if cmd == "upgrade" => Some(Domain::Outdated),
        [cmd, flag] if cmd == "upgrade" && flag == "--vulnerable" => Some(Domain::Audit),
        [cmd, ..] if cmd == "daemons" => Some(Domain::Daemons),
        _ => None,
    };
    if query.is_some_and(|domain| !query_ready(state, domain, loader)) {
        return false;
    }
    if query == Some(Domain::Daemons)
        && !state
            .config_vm
            .daemons
            .iter()
            .any(|d| Some(&d.name) == args.get(2))
    {
        state.push_toast(ToastLevel::Warning, "Daemon no longer available");
        return false;
    }
    if command_domain(args).is_some_and(|domain| !state.domain_ready(domain)) {
        state.push_toast(
            ToastLevel::Warning,
            "Target unavailable. Review the action after loading.",
        );
        return false;
    }
    true
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PanelTarget {
    Group(String),
    Task(TaskIdentity, Option<JobId>),
    Tool(String, crate::mise::schema::MiseToolEntry),
    Env(String, Option<String>, Option<String>),
    Config(Option<(String, Option<bool>)>, Option<(String, String)>),
    Log(CommandSource, u64),
}

type TaskIdentity = (String, bool, String, Option<String>);

fn task_identity(task: &MiseTask) -> TaskIdentity {
    (
        task.name.clone(),
        task.global,
        task.source.clone(),
        task.file.clone(),
    )
}

fn bound_task(overlay: &Overlay) -> Option<&str> {
    match overlay {
        Overlay::TaskArgsForm { task_name, .. } => Some(task_name.as_str()),
        Overlay::TemplateScaffold { .. }
        | Overlay::Confirm {
            action: ConfirmAction::ScaffoldTemplate { .. },
            ..
        } => Some("new"),
        Overlay::GenerateMenu { items, selected }
            if matches!(
                items.get(*selected).map(|i| &i.kind),
                Some(crate::app::state::GenerateKind::WorkspaceTemplate { .. })
            ) =>
        {
            Some("new")
        }
        _ => None,
    }
}

fn compatible_task(listed: &MiseTask, detail: &MiseTask) -> bool {
    listed.name == detail.name
        && listed.global == detail.global
        && (listed.source.is_empty() || detail.source.is_empty() || listed.source == detail.source)
        && (listed.file.is_none() || detail.file.is_none() || listed.file == detail.file)
}

pub(super) fn retain_task_links(state: &mut AppState, keep: impl Fn(&MiseTask) -> bool) {
    let retained: std::collections::HashSet<_> = state
        .tasks
        .iter()
        .filter(|task| {
            state.latest_task_job.contains_key(&task.name)
                || state
                    .last_task
                    .as_ref()
                    .is_some_and(|last| last.name == task.name)
        })
        .filter(|task| keep(task))
        .map(|task| task.name.as_str())
        .collect();
    state
        .latest_task_job
        .retain(|name, _| retained.contains(name.as_str()));
    if state
        .last_task
        .as_ref()
        .is_some_and(|last| !retained.contains(last.name.as_str()))
    {
        state.last_task = None;
    }
    for job in state.jobs.values_mut() {
        if job
            .task_name
            .as_deref()
            .is_some_and(|name| !retained.contains(name))
        {
            job.task_name = None;
            job.task_replay = None;
        }
    }
}

fn reject_task_info(state: &mut AppState, name: &str) {
    let reason = "Task definition changed. Refresh and select the task again.";
    retain_task_links(state, |task| task.name != name);
    state.task_info_cache.remove(name);
    state.domain_states.finish(
        Domain::TaskInfo,
        Some(name),
        state.generation,
        Some(reason.into()),
    );
    if bound_task(&state.overlay) == Some(name)
        || matches!(menu_target(state).0, Some(PanelTarget::Task((task, ..), _)) if task == name)
    {
        state.overlay = Overlay::Invalidated(reason);
    }
    state.dirty = true;
}

fn refresh_task_rows(state: &mut AppState) {
    state.last_click = None;
    let rows = state.build_task_rows();
    let position = state
        .list_states
        .tasks
        .selected()
        .and_then(|idx| state.task_rows.get(idx))
        .and_then(|old| {
            rows.iter().position(|row| match (old, row) {
                (TaskRow::Task { task: a, .. }, TaskRow::Task { task: b, .. }) => {
                    a.name == b.name && task_identity(a) == task_identity(b)
                }
                (TaskRow::Group { key: a, .. }, TaskRow::Group { key: b, .. }) => a == b,
                _ => false,
            })
        });
    state.task_rows = rows;
    state.list_states.tasks.select(position);
    state.preload_selected_content();
}

fn menu_target(state: &AppState) -> (Option<PanelTarget>, Option<(Action, String)>) {
    let effective = KeyContext::from_state(state).effective_panel();
    let item = match &state.overlay {
        Overlay::ContextMenu { .. } => None,
        Overlay::Help { query, selected } => help_entries(state, &query.value)
            .into_iter()
            .nth(*selected)
            .map(|binding| (binding.action, binding.label.to_string())),
        Overlay::CommandPalette { query, selected } => palette_items(state, &query.value)
            .into_iter()
            .nth(*selected)
            .map(|item| (item.action, item.label)),
        _ => return (None, None),
    };
    let panel = match item.as_ref().map(|(action, _)| action) {
        None if !matches!(state.overlay, Overlay::ContextMenu { .. }) => return (None, None),
        None | Some(Action::JobKillSelected) => effective,
        Some(
            Action::TaskRunBackground
            | Action::TaskRunForeground
            | Action::TaskRunForce
            | Action::TaskRunWithArgs
            | Action::TaskWatch
            | Action::TaskEditSource
            | Action::TaskCopyCommand
            | Action::TaskToggleFold,
        ) => Panel::Tasks,
        Some(
            Action::ToolUpgradeSelected
            | Action::ToolRemoveSelected
            | Action::ToolOpenUrl
            | Action::ToolEditSource,
        ) => Panel::Tools,
        Some(
            Action::EnvAddOrEdit
            | Action::EnvUnset
            | Action::EnvToggleReveal
            | Action::EnvCopyValue
            | Action::EnvCopyPair,
        ) => Panel::Env,
        Some(
            Action::ConfigEditSelected
            | Action::ConfigToggleTrust
            | Action::DaemonToggleSelected
            | Action::DaemonRestartSelected,
        ) => Panel::Config,
        Some(Action::JobInspect | Action::JobRerunSelected | Action::JobCopyCommand) => Panel::Jobs,
        _ => return (None, item),
    };
    let include_job = matches!(
        item.as_ref().map(|(action, _)| action),
        None | Some(Action::JobKillSelected)
    );
    let index = state.list_states.get(panel).selected();
    let target = match panel {
        Panel::Tasks => state.selected_task().map(|task| {
            let job = if include_job {
                state.selected_task_job().map(|j| j.id)
            } else {
                None
            };
            PanelTarget::Task(task_identity(task), job)
        }),
        Panel::Config => Some(PanelTarget::Config(
            state
                .selected_config()
                .map(|c| (c.entry.path.clone(), c.trusted)),
            state
                .config_vm
                .daemons
                .get(state.selected_daemon_idx)
                .map(|d| (d.name.clone(), d.status.clone())),
        )),
        _ => index.and_then(|i| row_target(state, panel, i)),
    };
    (target, item)
}

pub(crate) fn row_target(state: &AppState, panel: Panel, index: usize) -> Option<PanelTarget> {
    Some(match panel {
        Panel::Tasks => match state.task_rows.get(index)? {
            TaskRow::Group { key, .. } => PanelTarget::Group(key.clone()),
            TaskRow::Task { task, .. } => PanelTarget::Task(task_identity(task), None),
        },
        Panel::Tools => {
            let tool = state.tools_vm.rows.get(index)?;
            PanelTarget::Tool(tool.name.clone(), tool.entry.clone())
        }
        Panel::Env => {
            let env = state.env_vm.rows.get(index)?;
            PanelTarget::Env(env.key.clone(), env.source.clone(), env.tool.clone())
        }
        Panel::Config => {
            let config = state.config_vm.rows.get(index)?;
            PanelTarget::Config(Some((config.entry.path.clone(), config.trusted)), None)
        }
        Panel::Jobs => {
            let entry = *state.filtered_command_log().get(index)?;
            PanelTarget::Log(entry.source, entry.id)
        }
    })
}

fn invalidate_confirmation(state: &mut AppState, changed: Option<Domain>) {
    if changed.is_none_or(|d| d == Domain::Env) {
        state.invalidate_env_confirmation();
    }
    if let Overlay::Confirm { action, .. } = &state.overlay {
        let affected = match action {
            ConfirmAction::MiseCommand { args, .. } => command_domain(args).is_some_and(|domain| {
                changed.is_none_or(|d| d == domain)
                    || matches!(
                        (args[0].as_str(), changed),
                        ("upgrade", Some(Domain::Outdated | Domain::Audit))
                    )
            }),
            ConfirmAction::ScaffoldTemplate { .. } => changed.is_none_or(|d| d == Domain::Tasks),
            _ => false,
        };
        if affected {
            state.overlay = Overlay::Invalidated("Target refreshed. Review the action again.");
        }
    }
}

/// Trigger Tier-1 hot-path parallel reload (and optional Tier-2 background warmup).
pub fn trigger_hot_reload(state: &mut AppState, loader: &MiseLoader, warmup_tier2: bool) {
    let menu = menu_target(state);
    state.protect_task_draft();
    let generation = loader.next_generation();
    state.generation = generation;
    invalidate_confirmation(state, None);
    state.domain_states.reset_all();
    state.script_cache.clear();
    state.task_info_cache.clear();
    state.task_deps_cache.clear();
    state.task_history_cache.clear();
    for task in &mut state.tasks {
        task.history = None;
    }
    state.registry.clear();
    state.tools_vm = Default::default();
    state.config_vm = Default::default();
    state.selected_daemon_idx = 0;
    state.env_vm = Default::default();
    state.revealed_env_keys.clear();
    refresh_task_rows(state);
    state.rebuild_tools();
    state.rebuild_config();
    for d in [
        Domain::Tasks,
        Domain::Tools,
        Domain::Env,
        Domain::Config,
        Domain::Templates,
    ] {
        state.domain_states.mark_loading(d, generation);
    }

    loader.request_hot_reload(
        generation,
        state.profile.clone(),
        state.show_hidden_tasks,
        state.monorepo_all_tasks,
    );

    if warmup_tier2 {
        request_query(state, loader, Domain::Registry);
        request_query(state, loader, Domain::Outdated);
        request_query(state, loader, Domain::Doctor);
    }

    ensure_active_data_loaded(state, loader);
    if let Overlay::RegistryPicker {
        step: RegistryStep::PickVersion { selected, .. } | RegistryStep::SearchTool { selected, .. },
    } = &mut state.overlay
    {
        *selected = 0;
    }
    match &mut state.overlay {
        Overlay::RegistryPicker {
            step:
                RegistryStep::PickVersion { tool, versions, .. }
                | RegistryStep::PickScope { tool, versions, .. },
        } => {
            let name = tool.clone();
            versions.truncate(1);
            request_target(state, loader, Domain::ToolVersions, &name);
        }
        Overlay::TaskArgsForm {
            task_name,
            recent_args,
            focus,
            ..
        } => {
            focus.detach_history();
            let name = task_name.clone();
            recent_args.clear();
            request_target(state, loader, Domain::TaskHistory, &name);
            request_target(state, loader, Domain::TaskInfo, &name);
        }
        _ => {}
    }
    if menu != menu_target(state) {
        state.overlay = Overlay::Invalidated("Selection changed. Reopen the menu.");
    }
    state.dirty = true;
}

fn request_query(state: &mut AppState, loader: &MiseLoader, domain: Domain) -> bool {
    if state.domain_states.is_loading(domain) {
        return false;
    }
    invalidate_confirmation(state, Some(domain));
    match domain {
        Domain::Daemons => state.config_vm.daemons.clear(),
        Domain::Deps => state.config_vm.deps.clear(),
        Domain::Doctor => state.config_vm.doctor = None,
        Domain::Audit => {
            state.tools_vm.audit = None;
            state.rebuild_tools();
        }
        Domain::Outdated => {
            state.tools_vm.outdated.clear();
            state.rebuild_tools();
        }
        Domain::LockDryRun => state.tools_vm.lock_preview = None,
        _ => {}
    }
    state.domain_states.invalidate(domain, None);
    state.domain_states.mark_loading(domain, state.generation);
    loader.request_domain(state.generation, state.profile.clone(), domain, None);
    true
}

pub(super) fn request_target(
    state: &mut AppState,
    loader: &MiseLoader,
    domain: Domain,
    target: &str,
) {
    if state
        .domain_states
        .get_target(domain, Some(target))
        .is_loading()
    {
        return;
    }
    let id = loader.request_domain(
        state.generation,
        state.profile.clone(),
        domain,
        Some(target.to_string()),
    );
    state
        .domain_states
        .start(domain, Some(target), state.generation, id);
}

/// Ensure lazy/on-demand domains for the active panel, subview, and selection are fetched.
pub fn ensure_active_data_loaded(state: &mut AppState, loader: &MiseLoader) {
    let gen_id = state.generation;

    match state.active_panel {
        Panel::Tasks => {
            if let Some(task) = state
                .selected_task()
                .and_then(|t| state.current_task(&t.name))
                .cloned()
            {
                let _ = state.script_cache.preload_task(&task);
                match state.task_subview {
                    TaskSubView::Spec => {
                        if !state.task_info_cache.contains_key(&task.name)
                            && !task.usage.trim().is_empty()
                        {
                            request_target(state, loader, Domain::TaskInfo, &task.name);
                        }
                    }
                    TaskSubView::Deps => {
                        if !state.task_deps_cache.contains_key(&task.name) {
                            request_target(state, loader, Domain::TaskDeps, &task.name);
                        }
                    }
                    TaskSubView::History => {
                        if task.usage_spec.is_none()
                            && !state.task_info_cache.contains_key(&task.name)
                        {
                            request_target(state, loader, Domain::TaskInfo, &task.name);
                        }
                        if !state.task_history_cache.contains_key(&task.name) {
                            request_target(state, loader, Domain::TaskHistory, &task.name);
                        }
                    }
                    TaskSubView::Output => {}
                }
            }
        }
        Panel::Tools => {
            if let Some(tool) = state.selected_tool().cloned()
                && !state.tools_vm.details_cache.contains_key(&tool.name)
            {
                request_target(state, loader, Domain::ToolDetail, &tool.name);
            }
            if state.domain_states.needs_fetch(Domain::Outdated, gen_id) {
                request_query(state, loader, Domain::Outdated);
            }
            if state.tool_subview == ToolSubView::Lock
                && state.domain_states.needs_fetch(Domain::LockDryRun, gen_id)
            {
                request_query(state, loader, Domain::LockDryRun);
            }
        }
        Panel::Config => {
            state.preload_selected_content();
            let domains: &[Domain] = match state.config_subview {
                ConfigSubView::File => &[Domain::ConfigExplain],
                ConfigSubView::Doctor => &[Domain::Doctor],
                ConfigSubView::Settings => &[Domain::Settings],
                ConfigSubView::Services => &[Domain::Daemons, Domain::Deps],
            };
            for &domain in domains {
                if state.domain_states.needs_fetch(domain, gen_id) {
                    request_query(state, loader, domain);
                }
            }
        }
        Panel::Env | Panel::Jobs => {}
    }
}

/// Apply a semantic `Action` to `AppState` and dispatch async / runner / foreground side effects.
pub fn apply_action(
    state: &mut AppState,
    action: Action,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) {
    if matches!(
        action,
        Action::TaskRunForeground
            | Action::TaskRunBackground
            | Action::TaskRunForce
            | Action::TaskRunWithArgs
            | Action::TaskWatch
            | Action::TaskEditSource
            | Action::TaskCopyCommand
    ) && state
        .selected_task()
        .is_some_and(|t| state.current_task(&t.name).is_none())
    {
        state.push_toast(
            ToastLevel::Warning,
            "Task unavailable. Wait for the current task list.",
        );
        return;
    }
    record_action_usage(state, &action);
    match action {
        Action::Quit => {
            let running = state.running_jobs_count();
            if running > 0 {
                state.overlay = Overlay::Confirm {
                    title: format!("Quit with {running} running background job(s)?"),
                    detail: "All active background process groups will be terminated cleanly."
                        .to_string(),
                    command_preview: "SIGTERM -> SIGKILL active job process groups".to_string(),
                    action: ConfirmAction::QuitWithRunningJobs,
                };
            } else {
                state.request_exit();
            }
        }
        Action::ForceQuit => {
            let running = state.running_jobs_count();
            let now = Instant::now();
            if running == 0 {
                state.request_exit();
            } else if matches!(
                state.quit_guard,
                QuitGuard::Armed { expires_at } if expires_at > now
            ) {
                runner.kill_all();
                state.quit_guard = QuitGuard::Idle;
                state.request_exit();
            } else {
                state.quit_guard = QuitGuard::Armed {
                    expires_at: now + FORCE_QUIT_WINDOW,
                };
                state.push_toast(
                    ToastLevel::Warning,
                    format!(
                        "{running} job(s) running — press Ctrl-C again within 3s to force quit"
                    ),
                );
            }
        }
        Action::FocusPanel(panel) => {
            state.active_panel = panel;
            state.focus = if panel == Panel::Jobs {
                if state.log_mode == LogPanelMode::Hidden {
                    state.log_mode = LogPanelMode::Compact;
                }
                FocusArea::Log
            } else {
                FocusArea::Sidebar
            };
            state.detail_scroll.scroll_top();
            state.clamp_panel_selection(panel);
            state.preload_selected_content();
            ensure_active_data_loaded(state, loader);
        }
        Action::CycleFocusNext => {
            state.focus = match state.focus {
                FocusArea::Sidebar => FocusArea::Main,
                FocusArea::Main => {
                    if state.log_mode != LogPanelMode::Hidden {
                        FocusArea::Log
                    } else {
                        FocusArea::Sidebar
                    }
                }
                FocusArea::Log => FocusArea::Sidebar,
            };
        }
        Action::CycleFocusPrev => {
            state.focus = match state.focus {
                FocusArea::Sidebar => {
                    if state.log_mode != LogPanelMode::Hidden {
                        FocusArea::Log
                    } else {
                        FocusArea::Main
                    }
                }
                FocusArea::Main => FocusArea::Sidebar,
                FocusArea::Log => FocusArea::Main,
            };
        }
        Action::FocusLeft => {
            if state.focus == FocusArea::Sidebar
                && state.active_panel == Panel::Tasks
                && let Some(TaskRow::Group { key, collapsed, .. }) = state
                    .list_states
                    .tasks
                    .selected()
                    .and_then(|i| state.task_rows.get(i))
                && !collapsed
            {
                let k = key.clone();
                state.collapsed_groups.insert(k);
                state.rebuild_task_rows();
                state.dirty = true;
                return;
            }
            state.focus = FocusArea::Sidebar;
        }
        Action::FocusRight => {
            if state.focus == FocusArea::Sidebar
                && state.active_panel == Panel::Tasks
                && let Some(TaskRow::Group { key, collapsed, .. }) = state
                    .list_states
                    .tasks
                    .selected()
                    .and_then(|i| state.task_rows.get(i))
                && *collapsed
            {
                let k = key.clone();
                state.collapsed_groups.remove(&k);
                state.rebuild_task_rows();
                state.dirty = true;
                return;
            }
            state.focus = FocusArea::Main;
        }
        Action::NextSubView | Action::PrevSubView | Action::SelectSubView(_) => {
            fn switch<T: Copy + Eq>(view: &mut T, all: &[T], action: &Action) -> bool {
                let Some(current) = all.iter().position(|v| v == view) else {
                    return false;
                };
                let next = match action {
                    Action::NextSubView => (current + 1) % all.len(),
                    Action::PrevSubView => (current + all.len() - 1) % all.len(),
                    Action::SelectSubView(index) if *index < all.len() => *index,
                    _ => return false,
                };
                *view = all[next];
                current != next
            }
            let changed = match state.active_panel {
                Panel::Tasks => switch(&mut state.task_subview, &TaskSubView::ALL, &action),
                Panel::Tools => switch(&mut state.tool_subview, &ToolSubView::ALL, &action),
                Panel::Env => switch(&mut state.env_subview, &EnvSubView::ALL, &action),
                Panel::Config => switch(&mut state.config_subview, &ConfigSubView::ALL, &action),
                Panel::Jobs => return,
            };
            if matches!(action, Action::SelectSubView(_)) {
                state.focus = FocusArea::Main;
            }
            if changed {
                state.stats.record_ui_action("ui:SwitchSubView");
            }
            state.detail_scroll.scroll_top();
            ensure_active_data_loaded(state, loader);
        }
        Action::ZoomIn => {
            state.screen_mode = state.screen_mode.zoom_in();
            state.push_toast(
                ToastLevel::Info,
                format!("Screen mode: {}", state.screen_mode.label()),
            );
        }
        Action::ZoomOut => {
            state.screen_mode = state.screen_mode.zoom_out();
            state.push_toast(
                ToastLevel::Info,
                format!("Screen mode: {}", state.screen_mode.label()),
            );
        }
        Action::ToggleLogPanel => {
            state.log_mode = state.log_mode.cycle();
            if state.log_mode == LogPanelMode::Hidden && state.focus == FocusArea::Log {
                state.focus = FocusArea::Sidebar;
            }
        }
        Action::MoveUp => move_cursor_or_scroll(state, -1, loader),
        Action::MoveDown => move_cursor_or_scroll(state, 1, loader),
        Action::MoveTop => move_top(state, loader),
        Action::MoveBottom => move_bottom(state, loader),
        Action::HalfPageDown => {
            let step = state.detail_scroll.half_page();
            move_cursor_or_scroll(state, step, loader);
        }
        Action::HalfPageUp => {
            let step = -state.detail_scroll.half_page();
            move_cursor_or_scroll(state, step, loader);
        }
        Action::OpenFilter => {
            let panel = if state.focus == FocusArea::Log {
                Panel::Jobs
            } else {
                state.active_panel
            };
            let existing = state.filters.get(panel).to_string();
            state.overlay = Overlay::Filter {
                panel,
                input: TextInput::new(existing),
            };
        }
        Action::ClearFilter => {
            let panel = if state.focus == FocusArea::Log {
                Panel::Jobs
            } else {
                state.active_panel
            };
            if !state.filters.get(panel).is_empty() {
                state.filters.get_mut(panel).clear();
                state.rebuild_panel(panel);
                move_panel_selection(state, panel, 0, loader);
                state.push_toast(ToastLevel::Info, "Filter cleared");
            }
        }
        Action::OpenHelp => {
            state.overlay = Overlay::Help {
                query: TextInput::default(),
                selected: 0,
            };
        }
        Action::OpenContextMenu => {
            let items = context_menu_items(state);
            let title = format!(" {} ACTIONS ", state.active_panel.title());
            state.overlay = Overlay::ContextMenu {
                title,
                items,
                selected: 0,
            };
        }
        Action::OpenCommandPalette => {
            state.overlay = Overlay::CommandPalette {
                query: TextInput::default(),
                selected: 0,
            };
        }
        Action::OpenProfileSwitcher => {
            let candidates = state.discover_profile_candidates();
            let active = state.profile.as_deref().unwrap_or("default");
            let selected = candidates.iter().position(|c| c == active).unwrap_or(0);
            state.overlay = Overlay::ProfileSwitcher {
                candidates,
                input: TextInput::default(),
                selected,
            };
        }
        Action::OpenJumpHints => {
            state.overlay = Overlay::JumpHints { prefix: None };
        }
        Action::OpenUsageStats => {
            state.overlay = Overlay::UsageStats {
                scope: crate::app::state::StatsScope::Global,
                scroll: 0,
            };
        }
        Action::ReloadAll => {
            state.push_toast(ToastLevel::Info, "Reloading mise state...");
            trigger_hot_reload(state, loader, true);
        }
        Action::RerunLastTask => {
            if let Some(last) = state.last_task.clone() {
                rerun_task(state, loader, runner, last.name, last.replay);
            } else {
                state.push_toast(ToastLevel::Warning, "No previous task to re-run");
            }
        }

        // ---- Tasks panel ----
        Action::TaskRunForeground
        | Action::TaskRunBackground
        | Action::TaskRunWithArgs
        | Action::TaskRunForce => {
            if let Some(task) = state.selected_task().cloned() {
                start_task(state, loader, runner, &task, action);
            } else if matches!(
                action,
                Action::TaskRunForeground | Action::TaskRunBackground
            ) {
                toggle_current_task_group(state);
            }
        }
        Action::TaskWatch => {
            if let Some(task) = state.selected_task().cloned() {
                if state.task_definition_unresolved(&task) {
                    request_target(state, loader, Domain::TaskInfo, &task.name);
                    state.push_toast(
                        ToastLevel::Warning,
                        "Wait for task definition before watching.",
                    );
                } else if !command_exists("watchexec") {
                    state.push_toast(
                        ToastLevel::Warning,
                        "`watchexec` not found on PATH (required by `mise watch`). Install via `mise use -g watchexec`.",
                    );
                } else {
                    state.last_task = Some(LastTask {
                        name: task.name.clone(),
                        replay: None,
                    });
                    let job_id = spawn_user_mise_job(
                        state,
                        runner,
                        vec!["watch".into(), "-t".into(), task.name.clone()],
                        format!("watch:{}", task.name),
                        Some(task.name.clone()),
                        false,
                    );
                    state.latest_task_job.insert(task.name.clone(), job_id);
                    state.task_subview = TaskSubView::Output;
                    state.detail_scroll.scroll_top();
                    state.push_toast(
                        ToastLevel::Info,
                        format!("Watching `{}` in background (job #{})", task.name, job_id.0),
                    );
                }
            }
        }
        Action::TaskToggleFold => toggle_current_task_group(state),
        Action::TaskToggleHidden => {
            state.show_hidden_tasks = !state.show_hidden_tasks;
            trigger_hot_reload(state, loader, false);
            state.push_toast(
                ToastLevel::Info,
                if state.show_hidden_tasks {
                    "Showing hidden tasks (--hidden)"
                } else {
                    "Hiding hidden tasks"
                },
            );
        }
        Action::TaskToggleMonorepoAll => {
            state.monorepo_all_tasks = !state.monorepo_all_tasks;
            trigger_hot_reload(state, loader, false);
            state.push_toast(
                ToastLevel::Info,
                if state.monorepo_all_tasks {
                    "Monorepo mode: showing all subpackage tasks (--all)"
                } else {
                    "Showing local workspace tasks"
                },
            );
        }
        Action::TaskValidate => {
            spawn_user_mise_job(
                state,
                runner,
                vec!["tasks".into(), "validate".into()],
                "tasks:validate".into(),
                None,
                false,
            );
            state.push_toast(ToastLevel::Info, "Running `mise tasks validate`...");
        }
        Action::TaskEditSource => {
            if let Some(task) = state.selected_task() {
                if let Some(path) = task.editable_path() {
                    let path_buf = PathBuf::from(path);
                    let line = find_task_line_in_file(&path_buf, &task.name);
                    request_editor(state, path_buf, line);
                } else {
                    state.push_toast(ToastLevel::Warning, "Task has no editable source file");
                }
            }
        }
        Action::TaskCopyCommand => {
            if let Some(task) = state.selected_task() {
                let cmd = state.format_mise_command(&["run".into(), task.name.clone()]);
                copy_and_toast(state, &cmd, &format!("Copied `{cmd}`"), false);
            }
        }
        Action::TaskToggleAutoFollow | Action::JobToggleAutoFollow => {
            state.auto_follow = !state.auto_follow;
            if state.auto_follow {
                state.detail_scroll.scroll_bottom();
            }
            state.push_toast(
                ToastLevel::Info,
                if state.auto_follow {
                    "Output auto-follow ON"
                } else {
                    "Output auto-follow OFF"
                },
            );
        }

        // ---- Tools panel ----
        Action::ToolOpenRegistry => {
            if state.registry.is_empty()
                && state.tools_vm.registry.is_empty()
                && state
                    .domain_states
                    .needs_fetch(Domain::Registry, state.generation)
            {
                request_query(state, loader, Domain::Registry);
            }
            state.overlay = Overlay::RegistryPicker {
                step: RegistryStep::SearchTool {
                    query: TextInput::default(),
                    selected: 0,
                },
            };
        }
        Action::ToolInstallAll => {
            let args = vec!["install".into()];
            if !command_ready(state, &args, Some(loader)) {
                return;
            }
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Install configured mise tools".into(),
                detail: format!(
                    "{} missing tool(s) detected.",
                    state.tools_vm.missing_count()
                ),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise install".into(),
                },
            };
        }
        Action::ToolUpgradeSelected => {
            if let Some(tool) = state.selected_tool() {
                let name = tool.name.clone();
                let args = vec!["upgrade".into(), name.clone()];
                let preview = state.format_mise_command(&args);
                let detail = tool
                    .outdated
                    .as_ref()
                    .map(|o| {
                        format!(
                            "Upgrades `{name}`: {} -> {}",
                            o.current.as_deref().unwrap_or(&tool.entry.version),
                            o.latest
                        )
                    })
                    .unwrap_or_else(|| format!("Upgrades `{name}` to latest matching version."));
                state.overlay = Overlay::Confirm {
                    title: format!("Upgrade tool `{name}`"),
                    detail,
                    command_preview: preview,
                    action: ConfirmAction::MiseCommand {
                        args,
                        foreground: false,
                        reload_after: true,
                        label: format!("upgrade:{name}"),
                    },
                };
            }
        }
        Action::ToolUpgradeAll => {
            let args = vec!["upgrade".into()];
            if !command_ready(state, &args, Some(loader)) {
                return;
            }
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Upgrade all outdated tools".into(),
                detail: format!(
                    "{} outdated tool(s) currently reported.",
                    state.tools_vm.outdated_count()
                ),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise upgrade".into(),
                },
            };
        }
        Action::ToolUpgradeVulnerable => {
            let args = vec!["upgrade".into(), "--vulnerable".into()];
            if !command_ready(state, &args, Some(loader)) {
                return;
            }
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Upgrade vulnerable tools".into(),
                detail: format!(
                    "{} CVE finding(s) reported by `mise audit`.",
                    state.tools_vm.vulnerability_count()
                ),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "upgrade --vulnerable".into(),
                },
            };
        }
        Action::ToolRemoveSelected => {
            if let Some(tool) = state.selected_tool() {
                let name = tool.name.clone();
                if tool.should_uninstall_version_only() {
                    let spec = format!("{name}@{}", tool.entry.version);
                    let args = vec!["uninstall".into(), spec.clone()];
                    let preview = state.format_mise_command(&args);
                    state.overlay = Overlay::Confirm {
                        title: format!("Uninstall `{spec}`"),
                        detail: format!(
                            "Uninstalls only version `{}` of `{name}` without editing mise.toml.",
                            tool.entry.version
                        ),
                        command_preview: preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("uninstall:{spec}"),
                        },
                    };
                } else {
                    let args = vec!["unuse".into(), name.clone()];
                    let preview = state.format_mise_command(&args);
                    let source_hint = tool
                        .entry
                        .source
                        .as_ref()
                        .and_then(|s| s.path.as_deref())
                        .unwrap_or("mise.toml");
                    state.overlay = Overlay::Confirm {
                        title: format!("Unuse `{name}` from config"),
                        detail: format!(
                            "Removes `{name}` from `{source_hint}` and uninstalls it via `mise unuse`."
                        ),
                        command_preview: preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("unuse:{name}"),
                        },
                    };
                }
            }
        }
        Action::ToolPrune => {
            let args = vec!["prune".into()];
            if !command_ready(state, &args, Some(loader)) {
                return;
            }
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Prune unused tool versions".into(),
                detail: format!(
                    "{} version(s) currently scheduled for pruning.",
                    state.tools_vm.prunable_count()
                ),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise prune".into(),
                },
            };
        }
        Action::ToolLockPreview => {
            state.active_panel = Panel::Tools;
            state.tool_subview = ToolSubView::Lock;
            if request_query(state, loader, Domain::LockDryRun) {
                state.stats.record_mise_feature("lock --dry-run");
                state.push_toast(ToastLevel::Info, "Running `mise lock --dry-run`...");
            }
        }
        Action::ToolLockApply => {
            let args = vec!["lock".into()];
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Update mise.lock".into(),
                detail: "Locks resolved tool versions, URLs, and checksums in mise.lock.".into(),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise lock".into(),
                },
            };
        }
        Action::ToolRunAudit => {
            state.active_panel = Panel::Tools;
            state.tool_subview = ToolSubView::Audit;
            if request_query(state, loader, Domain::Audit) {
                state.stats.record_mise_feature("audit");
                state.push_toast(ToastLevel::Info, "Running OSV.dev security audit...");
            }
        }
        Action::ToolRefreshOutdated => {
            if request_query(state, loader, Domain::Outdated) {
                state.stats.record_mise_feature("outdated");
                state.push_toast(ToastLevel::Info, "Checking outdated tools...");
            }
        }
        Action::ToolCycleScope => {
            state.tool_scope = state.tool_scope.next();
            state.rebuild_tools();
            state.push_toast(
                ToastLevel::Info,
                format!("Tools scope: {}", state.tool_scope.label()),
            );
        }
        Action::ToolOpenUrl => {
            let url = state.selected_tool().and_then(|tool| {
                tool.outdated
                    .as_ref()
                    .and_then(|o| o.release_url.clone())
                    .or_else(|| {
                        state
                            .tools_vm
                            .detail_for(&tool.name)
                            .and_then(|d| d.url.clone())
                    })
            });
            if let Some(url) = url {
                match open_url(&url) {
                    Ok(()) => state.push_toast(ToastLevel::Success, format!("Opened {url}")),
                    Err(e) => state.push_toast(ToastLevel::Error, format!("Open URL failed: {e}")),
                }
            } else {
                state.push_toast(
                    ToastLevel::Warning,
                    "No homepage or release URL for this tool",
                );
            }
        }
        Action::ToolEditSource => {
            if let Some(tool) = state.selected_tool()
                && let Some(path) = tool
                    .entry
                    .source
                    .as_ref()
                    .and_then(|s| s.path.as_deref())
                    .filter(|p| !p.is_empty())
            {
                let path_buf = PathBuf::from(path);
                let backend = state
                    .tools_vm
                    .detail_for(&tool.name)
                    .and_then(|d| d.backend.as_deref());
                let line = find_tool_line_in_file(&path_buf, &tool.name, backend);
                request_editor(state, path_buf, line);
            } else {
                state.push_toast(ToastLevel::Warning, "Tool has no editable config source");
            }
        }

        // ---- Env panel ----
        Action::EnvAddNew => {
            let (target_files, target_idx) = env_target_files(state, None);
            state.overlay = Overlay::EnvSetForm {
                mode: EnvFormMode::Create {
                    key: TextInput::default(),
                },
                value: TextInput::default(),
                sensitive_value: false,
                target_files,
                target_idx,
                target_policy: TargetFilePolicy::AutoRouted,
                focus: EnvFormFocus::Key,
            };
        }
        Action::EnvAddOrEdit => {
            if let Some(row) = state.selected_env().cloned() {
                let (target_files, target_idx) =
                    env_target_files(state, Some(row.source.as_deref().unwrap_or_default()));
                let masked_secret = row.sensitive && !state.is_env_revealed(&row.key);
                let initial_val = if masked_secret {
                    state.push_toast(
                        ToastLevel::Info,
                        format!(
                            "`{}` is masked — enter a new value or press S first to reveal",
                            row.key
                        ),
                    );
                    TextInput::default()
                } else {
                    TextInput::new(row.value)
                };
                state.overlay = Overlay::EnvSetForm {
                    mode: EnvFormMode::Edit {
                        fixed_key: row.key,
                        masked: masked_secret,
                    },
                    sensitive_value: row.sensitive,
                    value: initial_val,
                    target_files,
                    target_idx,
                    target_policy: TargetFilePolicy::AutoRouted,
                    focus: EnvFormFocus::Value,
                };
            } else {
                let (target_files, target_idx) = env_target_files(state, None);
                state.overlay = Overlay::EnvSetForm {
                    mode: EnvFormMode::Create {
                        key: TextInput::default(),
                    },
                    value: TextInput::default(),
                    sensitive_value: false,
                    target_files,
                    target_idx,
                    target_policy: TargetFilePolicy::AutoRouted,
                    focus: EnvFormFocus::Key,
                };
            }
        }
        Action::EnvUnset => {
            if let Some(row) = state.selected_env() {
                let key = row.key.clone();
                let args = vec!["unset".into(), key.clone()];
                let preview = state.format_mise_command(&args);
                state.overlay = Overlay::Confirm {
                    title: format!("Unset env variable `{key}`"),
                    detail: format!("Removes `{key}` from project mise.toml via `mise unset`."),
                    command_preview: preview,
                    action: ConfirmAction::MiseCommand {
                        args,
                        foreground: false,
                        reload_after: true,
                        label: format!("unset:{key}"),
                    },
                };
            }
        }
        Action::EnvToggleReveal => {
            if let Some(row) = state.selected_env() {
                let key = row.key.clone();
                if state.is_env_revealed(&key) {
                    state.revealed_env_keys.remove(&key);
                    state.push_toast(ToastLevel::Info, format!("Masked `{key}`"));
                } else {
                    state
                        .revealed_env_keys
                        .insert(key.clone(), Instant::now() + SECRET_REVEAL_TTL);
                    state.push_toast(
                        ToastLevel::Warning,
                        format!("Revealed `{key}` (auto-masks in 30s)"),
                    );
                }
            }
        }
        Action::EnvCopyValue => {
            if let Some(row) = state.selected_env().cloned() {
                let msg = format!("Copied value of `{}`", row.key);
                copy_and_toast(state, &row.value, &msg, row.sensitive);
            }
        }
        Action::EnvCopyPair => {
            if let Some(row) = state.selected_env().cloned() {
                let pair = format!("{}={}", row.key, row.value);
                let msg = format!("Copied `{}=...`", row.key);
                copy_and_toast(state, &pair, &msg, row.sensitive);
            }
        }
        Action::EnvCycleFilter => {
            state.env_filter = state.env_filter.next();
            state.rebuild_env();
            state.push_toast(
                ToastLevel::Info,
                format!("Env filter: {}", state.env_filter.label()),
            );
        }

        // ---- Config & Health panel ----
        Action::ConfigEditSelected => {
            if let Some(cfg) = state.selected_config() {
                let first_diag_line = state
                    .config_vm
                    .cached_diagnostics_for(&cfg.entry.path)
                    .iter()
                    .find(|d| d.line > 0)
                    .map(|d| d.line as usize);
                let path = PathBuf::from(&cfg.entry.path);
                request_editor(state, path, first_diag_line);
            }
        }
        Action::ConfigToggleTrust => {
            if let Some(cfg) = state.selected_config() {
                let path = cfg.entry.path.clone();
                let is_trusted = cfg.trusted == Some(true);
                let (args, verb) = if is_trusted {
                    (
                        vec!["trust".into(), "--untrust".into(), path.clone()],
                        "Untrust",
                    )
                } else {
                    (vec!["trust".into(), path.clone()], "Trust")
                };
                let preview = state.format_mise_command(&args);
                state.overlay = Overlay::Confirm {
                    title: format!("{verb} config file"),
                    detail: format!("{verb} `{path}` in mise trust registry."),
                    command_preview: preview,
                    action: ConfirmAction::MiseCommand {
                        args,
                        foreground: false,
                        reload_after: true,
                        label: format!("trust:{verb}"),
                    },
                };
            }
        }
        Action::ConfigFormat => {
            let args = vec!["fmt".into()];
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Format mise.toml (`mise fmt`)".into(),
                detail: "Formats project mise.toml in place.".into(),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise fmt".into(),
                },
            };
        }
        Action::ConfigRefreshDoctor => {
            state.active_panel = Panel::Config;
            state.config_subview = ConfigSubView::Doctor;
            if request_query(state, loader, Domain::Doctor) {
                state.stats.record_mise_feature("doctor");
                state.push_toast(ToastLevel::Info, "Running `mise doctor --json`...");
            }
        }
        Action::ConfigDoctorReshim => {
            let args = vec!["reshim".into()];
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Rebuild mise shims (`mise reshim`)".into(),
                detail: "Re-generates shims for all installed tools.".into(),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise reshim".into(),
                },
            };
        }
        Action::ConfigDoctorProject => {
            spawn_user_mise_job(
                state,
                runner,
                vec!["doctor".into(), "project".into()],
                "doctor:project".into(),
                None,
                false,
            );
            state.push_toast(ToastLevel::Info, "Running `mise doctor project`...");
        }
        Action::ConfigOpenGenerate => {
            let items = state.build_generate_items();
            state.overlay = Overlay::GenerateMenu { items, selected: 0 };
        }
        Action::DaemonToggleSelected | Action::DaemonRestartSelected => {
            if !query_ready(state, Domain::Daemons, Some(loader)) {
                return;
            }
            let Some(daemon) = state.config_vm.daemons.get(state.selected_daemon_idx) else {
                state.push_toast(ToastLevel::Info, "No [daemons] configured in this project");
                return;
            };
            let name = &daemon.name;
            let sub = if action == Action::DaemonRestartSelected {
                "restart"
            } else if is_daemon_running(&daemon.status) {
                "stop"
            } else {
                "start"
            };
            let args = vec!["daemons".into(), sub.into(), name.clone()];
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: format!("{sub} daemon `{name}`"),
                detail: format!("Current status: {}", daemon.status),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: format!("daemon:{sub}:{name}"),
                },
            };
        }
        Action::DepsSync => {
            let args = vec!["deps".into()];
            let preview = state.format_mise_command(&args);
            state.overlay = Overlay::Confirm {
                title: "Sync project dependencies (`mise deps`)".into(),
                detail: "Runs configured [deps] providers to sync project dependencies.".into(),
                command_preview: preview,
                action: ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: "mise deps".into(),
                },
            };
        }

        // ---- Jobs & Command Log panel ----
        Action::JobInspect => {
            if let Some(entry) = state.selected_command_log_entry() {
                state.selected_job_id = entry.job_id;
                state.active_panel = Panel::Jobs;
                state.focus = FocusArea::Main;
                state.detail_scroll.scroll_top();
            }
        }
        Action::JobKillSelected => {
            let target_id = match KeyContext::from_state(state).effective_panel() {
                Panel::Tasks => state
                    .selected_task_job()
                    .filter(|job| job.status.is_running())
                    .map(|job| job.id),
                Panel::Jobs => state
                    .selected_command_log_entry()
                    .and_then(|entry| entry.job_id),
                _ => None,
            };
            if let Some(id) = target_id {
                match runner.kill_job_checked(id) {
                    KillOutcome::SentSigterm => {
                        state.update_job_status(id, JobStatus::Terminating);
                        state.push_toast(
                            ToastLevel::Warning,
                            format!("Sent SIGTERM to job #{}...", id.0),
                        );
                    }
                    KillOutcome::StopOnStart => {
                        state.update_job_status(id, JobStatus::Terminating);
                        state.push_toast(
                            ToastLevel::Warning,
                            format!("Job #{} is starting. Stop requested.", id.0),
                        );
                    }
                    KillOutcome::CancelledBeforeSpawn => {
                        state.update_job_status(id, JobStatus::Terminating);
                        state.push_toast(
                            ToastLevel::Warning,
                            format!("Cancelled pending job #{}...", id.0),
                        );
                    }
                    KillOutcome::AlreadyTerminating => {
                        state.push_toast(
                            ToastLevel::Info,
                            format!("Job #{} is already terminating...", id.0),
                        );
                    }
                    KillOutcome::NotRunning => {
                        state.push_toast(ToastLevel::Info, format!("Job #{} is not running", id.0));
                    }
                }
            } else {
                state.push_toast(ToastLevel::Info, "No running background job to kill");
            }
        }
        Action::JobRerunSelected => {
            let Some(entry) = state.selected_command_log_entry().cloned() else {
                return;
            };
            let Some(record) = entry
                .job_id
                .and_then(|id| state.jobs.get(&id))
                .filter(|record| record.command_display == entry.command)
            else {
                state.push_toast(ToastLevel::Warning, "Cannot re-run this log entry");
                return;
            };
            if let (Some(name), Some(replay)) = (&record.task_name, &record.task_replay) {
                rerun_task(state, loader, runner, name.clone(), Some(replay.clone()));
                return;
            }
            let args = split_shell_words(&entry.command).ok().and_then(|words| {
                let (program, args) = words.split_first()?;
                let args = match args {
                    [flag, _, rest @ ..] if flag == "-E" => rest,
                    _ => args,
                };
                (program == "mise"
                    && !args.is_empty()
                    && !record.label.starts_with("edit:")
                    && !entry.command.contains("••••")
                    && state.format_mise_command(args) == entry.command)
                    .then(|| args.to_vec())
            });
            let Some(args) = args else {
                state.push_toast(
                    ToastLevel::Warning,
                    "Cannot replay this command safely. Re-enter the command and any secret value.",
                );
                return;
            };
            if let Some(name) = record.task_name.clone() {
                rerun_task(state, loader, runner, name, None);
                return;
            }
            if matches!(args[0].as_str(), "run" | "watch") {
                state.push_toast(ToastLevel::Warning, "Task unavailable in this profile");
                return;
            }
            let label = record.label.clone();
            if !command_ready(state, &args, Some(loader)) {
                return;
            }
            let action = if args[0] == "set" {
                let Some((target, key, value)) = (match args.as_slice() {
                    [_, file, target, assignment] if file == "--file" => {
                        assignment.split_once('=').map(|(k, v)| (target, k, v))
                    }
                    _ => None,
                }) else {
                    state.push_toast(ToastLevel::Warning, "Re-enter the environment variable");
                    return;
                };
                if !state.env_ready() || state.env_vm.is_sensitive(key) {
                    state.push_toast(ToastLevel::Warning, "Re-enter the environment value in Env");
                    return;
                }
                ConfirmAction::SetEnv(Box::new(Overlay::EnvSetForm {
                    mode: EnvFormMode::Edit {
                        fixed_key: key.into(),
                        masked: false,
                    },
                    value: TextInput::new(value),
                    sensitive_value: false,
                    target_files: vec![target.clone()],
                    target_idx: Some(0),
                    target_policy: TargetFilePolicy::UserPinned,
                    focus: EnvFormFocus::Value,
                }))
            } else {
                ConfirmAction::MiseCommand {
                    args,
                    foreground: false,
                    reload_after: true,
                    label: label.clone(),
                }
            };
            state.overlay = Overlay::Confirm {
                title: "Re-run command".into(),
                detail: format!(
                    "Repeat {} from {} with the scope shown below.",
                    label,
                    state.workdir.display()
                ),
                command_preview: entry.command,
                action,
            };
        }
        Action::JobCopyCommand => {
            if let Some(entry) = state.selected_command_log_entry() {
                let cmd = entry.command.clone();
                copy_and_toast(state, &cmd, &format!("Copied `{cmd}`"), false);
            }
        }
        Action::JobClearFinished => {
            state.update_log(|state| state.command_log.clear_completed());
            state.jobs.retain(|_, j| j.status.is_running());
            state.push_toast(ToastLevel::Info, "Cleared completed jobs & log entries");
        }
        Action::ToggleInternalCommands => {
            state.update_log(|state| state.show_internal_commands = !state.show_internal_commands);
            state.push_toast(
                ToastLevel::Info,
                if state.show_internal_commands {
                    "Showing internal mise queries in Command Log"
                } else {
                    "Showing user commands only in Command Log"
                },
            );
        }
    }

    state.dirty = true;
}

/// Execute a confirmed `ConfirmAction`.
pub fn execute_confirmed(state: &mut AppState, action: ConfirmAction, runner: &BackgroundRunner) {
    match action {
        ConfirmAction::SetEnv(form) => {
            if let Overlay::EnvSetForm {
                mode,
                value,
                sensitive_value,
                ..
            } = form.as_ref()
                && let Some(error) = state.env_save_error(mode, &value.value, *sensitive_value)
            {
                state.push_toast(ToastLevel::Warning, error);
                state.overlay = *form;
                return;
            }
            if let Overlay::EnvSetForm {
                mode,
                value,
                sensitive_value,
                target_files,
                target_idx: Some(i),
                ..
            } = *form
            {
                let args = mode.set_args(&target_files[i], &value.value);
                let label = format!("set:{}", mode.key_str().trim());
                spawn_user_mise_job(state, runner, args, label.clone(), None, sensitive_value);
                state.push_toast(
                    ToastLevel::Info,
                    format!("Running {label} in background..."),
                );
            }
        }
        ConfirmAction::ResetStats(scope) => {
            let current_only = scope == StatsScope::CurrentProject;
            match state.stats.reset_scope(current_only) {
                Ok(()) => {
                    let msg = if current_only {
                        "Cleared usage stats for current project"
                    } else {
                        "Cleared all usage stats"
                    };
                    state.push_toast(ToastLevel::Info, msg);
                }
                Err(e) => state.push_toast(ToastLevel::Error, format!("Reset stats failed: {e}")),
            }
            state.overlay = Overlay::UsageStats { scope, scroll: 0 };
        }
        ConfirmAction::QuitWithRunningJobs => {
            runner.kill_all();
            state.request_exit();
        }
        ConfirmAction::MiseCommand {
            args,
            foreground,
            reload_after,
            label,
        } => {
            if !command_ready(state, &args, None) {
                return;
            }
            if foreground {
                state.stats.record_mise_args(&args);
                state.request_foreground(ForegroundRequest::RunMiseCommand {
                    args,
                    wait_for_enter: true,
                    reload_after,
                    label,
                });
            } else {
                spawn_user_mise_job(state, runner, args, label.clone(), None, false);
                state.push_toast(
                    ToastLevel::Info,
                    format!("Running `{label}` in background..."),
                );
            }
        }
        ConfirmAction::ScaffoldTemplate {
            template,
            name,
            background,
            force,
        } => {
            if !state
                .current_task("new")
                .is_some_and(|t| should_open_template_scaffold(state, t))
                || !state.templates_ready()
                || !state.templates.iter().any(|t| t.name == template)
            {
                state.push_toast(
                    ToastLevel::Warning,
                    "Template unavailable. Select a template again.",
                );
                return;
            }
            match validate_scaffold_project_name(&state.workdir, &name) {
                Ok(_) => launch_task_execution(
                    state,
                    runner,
                    "new".into(),
                    vec![template, name],
                    background,
                    force,
                ),
                Err(reason) => state.push_toast(ToastLevel::Warning, reason),
            }
        }
    }
    state.dirty = true;
}

/// Launch a task in either foreground TTY or background streaming job.
pub fn launch_task_execution(
    state: &mut AppState,
    runner: &BackgroundRunner,
    task_name: String,
    extra_args: Vec<String>,
    background: bool,
    force: bool,
) {
    if state
        .current_task(&task_name)
        .is_none_or(|task| state.task_definition_unresolved(task))
    {
        state.push_toast(
            ToastLevel::Warning,
            "Task unavailable. Wait for the current task list.",
        );
        return;
    }
    let background = background && !state.task_requires_tty(&task_name);
    let replay = state.task_replay(&task_name, &extra_args, background, force);
    state.last_task = Some(LastTask {
        name: task_name.clone(),
        replay: Some(replay.clone()),
    });
    state.stats.record_mise_feature("run");
    state.stats.record_task(&task_name);
    if !background {
        state.request_foreground(ForegroundRequest::RunTask {
            name: task_name,
            args: extra_args,
            force,
        });
        state.dirty = true;
        return;
    }

    let cmd_args = state.task_display_args(&task_name, &extra_args, force);
    let cmd_display = state.format_mise_command(&cmd_args);
    let job_id = runner.spawn_mise_task(
        state.workdir.clone(),
        state.profile.clone(),
        task_name.clone(),
        extra_args,
        force,
    );

    let record = JobRecord {
        id: job_id,
        label: format!("task:{task_name}"),
        task_name: Some(task_name.clone()),
        task_replay: Some(replay),
        command_display: cmd_display.clone(),
        pid: None,
        started_at: Instant::now(),
        status: JobStatus::Running,
        lines: vec![JobOutputLine {
            text: format!("$ {cmd_display}"),
            is_stderr: false,
        }],
    };
    state.jobs.insert(job_id, record);
    state.latest_task_job.insert(task_name.clone(), job_id);
    state.selected_job_id = Some(job_id);
    state.update_log(|state| {
        state.command_log.record(
            CommandSource::User,
            cmd_display,
            Some(job_id),
            JobStatus::Running,
            Some(format!("job #{}", job_id.0)),
        );
    });
    state.task_subview = TaskSubView::Output;
    state.detail_scroll.scroll_top();
    state.push_toast(
        ToastLevel::Info,
        format!("Started `{task_name}` in background (job #{})", job_id.0),
    );
    state.dirty = true;
}

/// Apply an incoming asynchronous `MiseDataEvent` (dropping stale generations).
pub fn apply_mise_event(state: &mut AppState, ev: MiseDataEvent, loader: &MiseLoader) {
    if ev.generation != state.generation {
        return;
    }
    let log_id = ev.log_entry.as_ref().map(|log| log.id);
    let (target, error) = match &ev.payload {
        MisePayload::TaskInfo { task_name, .. }
        | MisePayload::TaskDeps { task_name, .. }
        | MisePayload::TaskHistory { task_name, .. } => (Some(task_name.as_str()), None),
        MisePayload::ToolDetail { tool_name, .. } | MisePayload::ToolVersions { tool_name, .. } => {
            (Some(tool_name.as_str()), None)
        }
        MisePayload::Error { target, message } => (target.as_deref(), Some(message.clone())),
        _ => (None, None),
    };
    if target.is_some()
        && !matches!(state.domain_states.get_target(ev.domain, target), DomainLoadState::Loading { request_id: Some(active), .. } if Some(*active) == log_id)
    {
        return;
    }
    let menu = menu_target(state);
    if let Some(log) = ev.log_entry {
        state.update_log(|state| {
            state.command_log.push(log);
        });
    }
    if (ev.domain == Domain::Env && state.env_ready())
        || (ev.domain == Domain::Tasks && state.domain_ready(Domain::Tasks))
        || (ev.domain == Domain::TaskInfo
            && matches!(&state.overlay, Overlay::TaskArgsForm { task_name, .. } if Some(task_name.as_str()) == target && state.task_info_cache.contains_key(task_name)))
    {
        state.protect_task_draft();
    }
    invalidate_confirmation(state, Some(ev.domain));
    let previous_load = state
        .domain_states
        .finish(ev.domain, target, ev.generation, error);
    let stale_summary = |name: &str| matches!(&previous_load, DomainLoadState::Loading { stale_summaries, .. } if stale_summaries.contains(name));

    match ev.payload {
        MisePayload::Tasks(mut tasks) => {
            for task in &mut tasks {
                if stale_summary(&task.name) {
                    task.history = None;
                }
            }
            let had_none = state.tasks.is_empty();
            if had_none && tasks.iter().any(|t| !t.global) {
                state.collapsed_groups.insert("[global]".to_string());
            }
            let by_name: std::collections::HashMap<_, _> =
                tasks.iter().map(|t| (&t.name, t)).collect();
            retain_task_links(state, |old| {
                by_name
                    .get(&old.name)
                    .is_some_and(|new| task_identity(old) == task_identity(new))
            });
            let bound_name = bound_task(&state.overlay);
            let previous = bound_name
                .and_then(|name| state.current_task(name))
                .map(task_identity);
            state.tasks = tasks;
            let changed = bound_name.is_some_and(|name| {
                let current = state.current_task(name).map(task_identity);
                current.is_none() || previous != current
            });
            let conflicts: Vec<_> = state
                .task_info_cache
                .iter()
                .filter(|(name, info)| {
                    !state
                        .tasks
                        .iter()
                        .any(|t| &t.name == *name && compatible_task(t, info))
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in conflicts {
                reject_task_info(state, &name);
            }
            refresh_task_rows(state);
            if changed {
                state.overlay = Overlay::Invalidated("Task changed or no longer available");
            }
            if had_none
                && let Some(pos) = state.task_rows.iter().position(|r| r.as_task().is_some())
            {
                state.list_states.tasks.select(Some(pos));
                state.preload_selected_content();
            }
            if state.active_panel == Panel::Tasks {
                ensure_active_data_loaded(state, loader);
            }
        }
        MisePayload::TaskInfo {
            task_name,
            mut task,
        } => {
            let listed = state.tasks.iter().find(|t| t.name == task_name);
            // tasks info can omit the scope reported by tasks ls. Only inherit
            // it for an exact source match, never for conflicting declarations.
            if task.global_omitted
                && let Some(listed) = listed
                && task.name == listed.name
                && !task.source.is_empty()
                && task.source == listed.source
                && task.file == listed.file
            {
                task.global = listed.global;
            }
            if task.name != task_name
                || (listed.is_none() && !state.is_domain_loading(Domain::Tasks))
                || listed.is_some_and(|t| !compatible_task(t, &task))
                || state
                    .task_info_cache
                    .get(&task_name)
                    .is_some_and(|old| !compatible_task(old, &task))
            {
                reject_task_info(state, &task_name);
                return;
            }
            if stale_summary(&task_name) {
                task.history = None;
            }
            if let Overlay::TaskArgsForm {
                task_name: open_task,
                fields,
                extra_args,
                focus,
                ..
            } = &mut state.overlay
                && open_task == &task_name
            {
                let mut next = task
                    .usage_spec
                    .as_ref()
                    .map(build_arg_fields)
                    .unwrap_or_default();
                let mut active = None;
                let restored = fields.iter().enumerate().all(|(i, old)| {
                    let Some((index, field)) = next
                        .iter_mut()
                        .enumerate()
                        .find(|(_, field)| old.name == field.name && old.flag == field.flag)
                    else {
                        return !old.edited;
                    };
                    if *focus == ArgsFocus::Field(i) {
                        active = Some(index);
                    }
                    field.preserve_input(old)
                });
                if !restored {
                    state.overlay =
                        Overlay::Invalidated("Task inputs changed. Re-enter arguments.");
                } else {
                    if matches!(focus, ArgsFocus::Field(_))
                        || (fields.is_empty()
                            && extra_args.value.is_empty()
                            && *focus == ArgsFocus::ExtraArgs)
                    {
                        *focus = if next.is_empty() {
                            ArgsFocus::ExtraArgs
                        } else {
                            ArgsFocus::Field(active.unwrap_or(0))
                        };
                    }
                    *fields = next;
                }
            }
            state.task_info_cache.insert(task_name, *task);
        }
        MisePayload::TaskDeps {
            task_name,
            tree_lines,
        } => {
            state.task_deps_cache.insert(task_name, tree_lines);
        }
        MisePayload::TaskHistory { task_name, entries } => {
            if let Overlay::TaskArgsForm {
                task_name: ref open_task,
                ref mut recent_args,
                ..
            } = state.overlay
                && open_task == &task_name
                && recent_args.is_empty()
            {
                *recent_args = collect_recent_args(&entries);
            }
            state.task_history_cache.insert(task_name, entries);
        }
        MisePayload::Tools(map) => {
            state.tools_vm.raw_tools = map;
            state.rebuild_tools();
            if state.active_panel == Panel::Tools {
                ensure_active_data_loaded(state, loader);
            }
        }
        MisePayload::ToolDetail { tool_name, detail } => {
            state.tools_vm.details_cache.insert(tool_name, *detail);
        }
        MisePayload::ToolVersions {
            tool_name,
            mut versions,
        } => {
            // Reverse so newest releases appear at the top after "latest"
            versions.reverse();
            let mut choices = Vec::with_capacity(versions.len() + 1);
            choices.push("latest".to_string());
            choices.extend(versions);
            if let Overlay::RegistryPicker {
                step:
                    RegistryStep::PickVersion { tool, versions, .. }
                    | RegistryStep::PickScope { tool, versions, .. },
            } = &mut state.overlay
                && tool == &tool_name
            {
                *versions = choices;
            }
        }
        MisePayload::Registry(entries) => {
            state.tools_vm.registry = entries.clone();
            state.registry = entries;
        }
        MisePayload::Outdated(map) => {
            state.tools_vm.outdated = map;
            state.rebuild_tools();
        }
        MisePayload::Audit(report) => {
            let count = report.vulnerabilities.len();
            state.tools_vm.audit = Some(report);
            state.rebuild_tools();
            if count > 0 {
                state.push_toast(
                    ToastLevel::Warning,
                    format!("Audit found {count} vulnerability(ies)"),
                );
            } else {
                state.push_toast(ToastLevel::Success, "Audit clean: 0 vulnerabilities");
            }
        }
        MisePayload::LockDryRun(text) => {
            state.tools_vm.lock_preview = Some(text);
        }
        MisePayload::Env {
            extended,
            redacted_keys,
            paths,
            vars,
        } => {
            state.env_vm.raw_extended = extended;
            state.env_vm.redacted_keys = redacted_keys;
            state.update_env_form();
            state.env_vm.paths = paths;
            state.env_vm.vars = vars;
            state.rebuild_env();
        }
        MisePayload::Config { files, trust } => {
            state.config_vm.raw_files = files;
            state.config_vm.trust_entries = trust;
            state.rebuild_config();
        }
        MisePayload::ConfigExplain(items) => {
            state.config_vm.explain_items = items;
            state.rebuild_config();
        }
        MisePayload::Doctor(report) => {
            state.config_vm.doctor = Some(*report);
        }
        MisePayload::Settings(entries) => {
            state.config_vm.settings = entries;
            state.rebuild_config();
        }
        MisePayload::Daemons(daemons) => {
            state.config_vm.daemons = daemons;
            if state.config_vm.daemons.is_empty() {
                state.selected_daemon_idx = 0;
            } else {
                state.selected_daemon_idx = state
                    .selected_daemon_idx
                    .min(state.config_vm.daemons.len() - 1);
            }
        }
        MisePayload::Deps(deps) => {
            state.config_vm.deps = deps;
        }
        MisePayload::Templates(templates) => {
            let previous = std::mem::replace(&mut state.templates, templates);
            let updated = matches!(state.overlay, Overlay::GenerateMenu { .. })
                .then(|| state.build_generate_items());
            let available = match (&mut state.overlay, updated) {
                (Overlay::GenerateMenu { items, selected }, Some(updated)) => {
                    let index = items
                        .get(*selected)
                        .and_then(|old| updated.iter().position(|item| item.kind == old.kind));
                    if let Some(index) = index {
                        *items = updated;
                        *selected = index;
                    }
                    index.is_some()
                }
                (
                    Overlay::TemplateScaffold {
                        selected_template, ..
                    },
                    _,
                ) => {
                    let index = previous
                        .get(*selected_template)
                        .and_then(|old| state.templates.iter().position(|t| t.name == old.name));
                    if let Some(index) = index {
                        *selected_template = index;
                    }
                    index.is_some()
                }
                (
                    Overlay::Confirm {
                        action: ConfirmAction::ScaffoldTemplate { template, .. },
                        ..
                    },
                    _,
                ) => state.templates.iter().any(|t| &t.name == template),
                _ => true,
            };
            if !available {
                state.overlay =
                    Overlay::Invalidated("Template unavailable. Select a template again.");
            }
        }
        MisePayload::Error { message, target } => {
            let domain = ev.domain;
            match domain {
                Domain::Daemons => state.config_vm.daemons.clear(),
                Domain::Deps => state.config_vm.deps.clear(),
                Domain::Tasks => {
                    retain_task_links(state, |_| false);
                    state.tasks.clear();
                    state.task_info_cache.clear();
                    refresh_task_rows(state);
                    if bound_task(&state.overlay).is_some() {
                        state.overlay = Overlay::Invalidated("Task no longer available");
                    }
                }
                Domain::Tools => {
                    state.tools_vm.raw_tools.clear();
                    state.rebuild_tools();
                }
                Domain::Config => {
                    state.config_vm.raw_files.clear();
                    state.config_vm.trust_entries.clear();
                    state.rebuild_config();
                }
                Domain::Env => {
                    state.env_vm = Default::default();
                    state.revealed_env_keys.clear();
                    state.rebuild_env();
                }
                _ => {}
            }
            // Silently ignore optional experimental probes if unsupported
            if !matches!(domain, Domain::Daemons | Domain::Deps) {
                let subject =
                    target.map_or_else(|| domain.to_string(), |t| format!("{domain} ({t})"));
                state.push_toast(ToastLevel::Error, format!("{subject}: {message}"));
            }
        }
    }

    if matches!(ev.domain, Domain::Tasks | Domain::TaskInfo)
        && matches!(
            state.overlay,
            Overlay::TemplateScaffold { .. }
                | Overlay::Confirm {
                    action: ConfirmAction::ScaffoldTemplate { .. },
                    ..
                }
        )
        && state.domain_ready(Domain::Tasks)
        && !state
            .current_task("new")
            .is_some_and(|t| should_open_template_scaffold(state, t))
    {
        state.overlay = Overlay::Invalidated("Task definition changed. Select the template again.");
    }
    if matches!(ev.domain, Domain::TaskInfo | Domain::Tasks | Domain::Env)
        && let Overlay::TaskArgsForm {
            task_name,
            focus: ArgsFocus::History(_),
            extra_args,
            ..
        } = &state.overlay
        && state.argument_metadata_ready(task_name)
        && split_shell_words(&extra_args.value)
            .is_ok_and(|args| state.sensitive_task_args(task_name, &args))
    {
        state.overlay = Overlay::Invalidated("Re-enter sensitive arguments");
    }
    if menu != menu_target(state) {
        state.overlay = Overlay::Invalidated("Selection changed. Reopen the menu.");
    }
    state.dirty = true;
}

pub(super) fn invalidate_history(state: &mut AppState, loader: &MiseLoader, name: &str) {
    state.task_history_cache.remove(name);
    state.domain_states.invalidate_task_summary(name);
    for task in state.tasks.iter_mut().filter(|task| task.name == name) {
        task.history = None;
    }
    for row in &mut state.task_rows {
        if let TaskRow::Task { task, .. } = row
            && task.name == name
        {
            task.history = None;
        }
    }
    if let Some(task) = state.task_info_cache.get_mut(name) {
        task.history = None;
    }
    state
        .domain_states
        .invalidate(Domain::TaskHistory, Some(name));
    let mut visible = state.active_panel == Panel::Tasks
        && state.task_subview == TaskSubView::History
        && state.selected_task().is_some_and(|t| t.name == name);
    if let Overlay::TaskArgsForm {
        task_name,
        recent_args,
        focus,
        ..
    } = &mut state.overlay
        && task_name == name
    {
        focus.detach_history();
        recent_args.clear();
        visible = true;
    }
    if visible {
        request_target(state, loader, Domain::TaskHistory, name);
    }
}

/// Apply an incoming `RunnerEvent` to job records, command log, auto-follow, and reload hooks.
pub fn apply_runner_event(state: &mut AppState, ev: RunnerEvent, loader: &MiseLoader) {
    match ev {
        RunnerEvent::Started { job_id, pid } => {
            if let Some(rec) = state.jobs.get_mut(&job_id) {
                rec.pid = pid;
            }
        }
        RunnerEvent::Terminating { job_id } => {
            state.update_job_status(job_id, JobStatus::Terminating);
        }
        RunnerEvent::Output {
            job_id,
            line,
            overwrite_last,
        } => {
            if let Some(rec) = state.jobs.get_mut(&job_id) {
                rec.push_line(line, overwrite_last);
                let line_count = rec.lines.len().min(u16::MAX as usize) as u16;
                let viewing_this_job = match state.active_panel {
                    Panel::Tasks => {
                        state.task_subview == TaskSubView::Output
                            && state.selected_task_job().is_some_and(|j| j.id == job_id)
                    }
                    Panel::Jobs => state.selected_job_id == Some(job_id),
                    _ => false,
                };
                if viewing_this_job && state.auto_follow {
                    state.detail_scroll.content_len = line_count.saturating_add(3);
                    state.detail_scroll.scroll_bottom();
                }
            }
        }
        RunnerEvent::Finished {
            job_id,
            exit_code,
            duration_ms,
            killed,
        } => {
            let status = if killed {
                JobStatus::Killed { duration_ms }
            } else if exit_code == 0 {
                JobStatus::Success { duration_ms }
            } else {
                JobStatus::Failed {
                    code: exit_code,
                    duration_ms,
                }
            };
            let Some(rec) = state.update_job_status(job_id, status.clone()) else {
                return;
            };
            let label = rec.label.clone();
            let is_mutation = rec.task_name.is_none()
                && !label.starts_with("task:")
                && !label.starts_with("watch:")
                && !label.starts_with("tasks:validate")
                && !label.starts_with("doctor:");
            if let Some(task) = rec.task_name.clone() {
                invalidate_history(state, loader, &task);
            }
            let secs = duration_ms as f64 / 1000.0;
            match status {
                JobStatus::Success { .. } => {
                    state.push_toast(ToastLevel::Success, format!("{label} OK ({secs:.2}s)"));
                    if is_mutation {
                        trigger_hot_reload(state, loader, true);
                    }
                }
                JobStatus::Killed { .. } => {
                    state.push_toast(ToastLevel::Warning, format!("{label} killed ({secs:.2}s)"));
                }
                JobStatus::Failed { code, .. } => {
                    state.push_toast(
                        ToastLevel::Error,
                        format!("{label} failed exit {code} ({secs:.2}s)"),
                    );
                }
                JobStatus::Running | JobStatus::Terminating => {}
            }
        }
    }
    state.dirty = true;
}

/// Jump directly to a named task from the Command Palette: switches to Tasks panel,
/// ensures hidden/monorepo visibility and expands its group, clears conflicting filter,
/// selects the task row, and preloads its script cache.
pub fn jump_to_task(state: &mut AppState, task_name: &str, loader: &MiseLoader) {
    if !state.domain_ready(Domain::Tasks) {
        state.push_toast(ToastLevel::Warning, "Wait for the current task list");
        return;
    }
    state.active_panel = Panel::Tasks;
    state.focus = FocusArea::Sidebar;

    if let Some(task) = state.tasks.iter().find(|t| t.name == task_name).cloned() {
        if task.hide {
            state.show_hidden_tasks = true;
        }
        if task.name.starts_with("//") {
            state.monorepo_all_tasks = true;
        }
        let group = task_group_key(&task);
        state.collapsed_groups.remove(&group);
    }

    state.rebuild_task_rows();
    let found = state
        .task_rows
        .iter()
        .position(|r| r.as_task().is_some_and(|t| t.name == task_name));

    let pos = if let Some(idx) = found {
        Some(idx)
    } else if !state.filters.tasks.is_empty() {
        state.filters.tasks.clear();
        state.rebuild_task_rows();
        state
            .task_rows
            .iter()
            .position(|r| r.as_task().is_some_and(|t| t.name == task_name))
    } else {
        None
    };

    if let Some(idx) = pos {
        state.list_states.tasks.select(Some(idx));
        state.detail_scroll.scroll_top();
        state.preload_selected_content();
        ensure_active_data_loaded(state, loader);
        state.push_toast(ToastLevel::Info, format!("Jumped to task `{task_name}`"));
    } else {
        state.push_toast(ToastLevel::Warning, format!("Task `{task_name}` not found"));
    }
    state.dirty = true;
}

// -----------------------------------------------------------------------------
// Internal helpers
// -----------------------------------------------------------------------------

fn record_action_usage(state: &mut AppState, action: &Action) {
    match action {
        // High-frequency cursor/scroll motions are excluded so real feature usage stands out
        Action::MoveUp
        | Action::MoveDown
        | Action::MoveTop
        | Action::MoveBottom
        | Action::HalfPageDown
        | Action::HalfPageUp
        | Action::CycleFocusNext
        | Action::CycleFocusPrev
        | Action::FocusLeft
        | Action::FocusRight
        | Action::Quit
        | Action::ForceQuit
        | Action::ClearFilter
        | Action::NextSubView
        | Action::PrevSubView
        | Action::SelectSubView(_)
        | Action::OpenUsageStats => {}

        Action::FocusPanel(p) => {
            state
                .stats
                .record_ui_action(&format!("panel:{}", p.short_title()));
        }
        Action::ZoomIn | Action::ZoomOut => state.stats.record_ui_action("ui:Zoom"),
        Action::ToggleLogPanel => state.stats.record_ui_action("ui:LogDrawer"),
        Action::OpenFilter => state.stats.record_ui_action("ui:Filter"),
        Action::OpenHelp => state.stats.record_ui_action("ui:Help"),
        Action::OpenContextMenu => state.stats.record_ui_action("ui:ContextMenu"),
        Action::OpenCommandPalette => state.stats.record_ui_action("ui:CommandPalette"),
        Action::OpenProfileSwitcher => state.stats.record_ui_action("ui:ProfileSwitcher"),
        Action::OpenJumpHints => state.stats.record_ui_action("ui:JumpHints"),
        Action::ReloadAll => state.stats.record_ui_action("ui:Reload"),
        Action::RerunLastTask | Action::JobRerunSelected => {
            state.stats.record_ui_action("ui:Rerun");
        }

        // Read-only mise feature queries explicitly triggered by the user
        Action::ToolRunAudit => {
            state.stats.record_ui_action("tools:Audit");
        }
        Action::ToolRefreshOutdated => {
            state.stats.record_ui_action("tools:Outdated");
        }
        Action::ToolLockPreview => {
            state.stats.record_ui_action("tools:LockPreview");
        }
        Action::ConfigRefreshDoctor => {
            state.stats.record_ui_action("config:Doctor");
        }

        // Other panel workflows
        Action::TaskRunForce => state.stats.record_ui_action("tasks:ForceRun"),
        Action::TaskEditSource => state.stats.record_ui_action("tasks:EditSource"),
        Action::TaskCopyCommand => state.stats.record_ui_action("tasks:CopyCmd"),
        Action::TaskToggleHidden => state.stats.record_ui_action("tasks:ToggleHidden"),
        Action::TaskToggleMonorepoAll => state.stats.record_ui_action("tasks:MonorepoAll"),
        Action::ToolOpenRegistry => state.stats.record_ui_action("tools:RegistryPicker"),
        Action::ToolCycleScope => state.stats.record_ui_action("tools:CycleScope"),
        Action::ToolOpenUrl => state.stats.record_ui_action("tools:OpenUrl"),
        Action::ToolEditSource => state.stats.record_ui_action("tools:EditSource"),
        Action::EnvAddNew => state.stats.record_ui_action("env:Add"),
        Action::EnvAddOrEdit => state.stats.record_ui_action("env:Edit"),
        Action::EnvToggleReveal => state.stats.record_ui_action("env:RevealSecret"),
        Action::EnvCopyValue | Action::EnvCopyPair => state.stats.record_ui_action("env:Copy"),
        Action::EnvCycleFilter => state.stats.record_ui_action("env:CycleFilter"),
        Action::ConfigEditSelected => state.stats.record_ui_action("config:EditFile"),
        Action::ConfigOpenGenerate => state.stats.record_ui_action("config:GenerateMenu"),
        Action::JobInspect => state.stats.record_ui_action("jobs:Inspect"),
        Action::JobKillSelected => state.stats.record_ui_action("jobs:Kill"),
        Action::JobCopyCommand => state.stats.record_ui_action("jobs:CopyCmd"),
        Action::JobClearFinished => state.stats.record_ui_action("jobs:Clear"),
        Action::ToggleInternalCommands => state.stats.record_ui_action("jobs:ToggleInternal"),
        Action::TaskRunBackground
        | Action::TaskRunWithArgs
        | Action::TaskRunForeground
        | Action::TaskWatch
        | Action::TaskToggleFold
        | Action::TaskValidate
        | Action::TaskToggleAutoFollow
        | Action::JobToggleAutoFollow
        | Action::ToolInstallAll
        | Action::ToolUpgradeSelected
        | Action::ToolUpgradeAll
        | Action::ToolUpgradeVulnerable
        | Action::ToolRemoveSelected
        | Action::ToolPrune
        | Action::ToolLockApply
        | Action::EnvUnset
        | Action::ConfigToggleTrust
        | Action::ConfigFormat
        | Action::ConfigDoctorReshim
        | Action::ConfigDoctorProject
        | Action::DaemonToggleSelected
        | Action::DaemonRestartSelected
        | Action::DepsSync => {}
    }
}

fn is_daemon_running(status: &str) -> bool {
    status.eq_ignore_ascii_case("running")
        || status.eq_ignore_ascii_case("active")
        || status.eq_ignore_ascii_case("started")
}

fn move_cursor_or_scroll(state: &mut AppState, delta: isize, loader: &MiseLoader) {
    match state.focus {
        FocusArea::Main => {
            if state.active_panel == Panel::Config
                && state.config_subview == ConfigSubView::Services
                && !state.config_vm.daemons.is_empty()
            {
                let len = state.config_vm.daemons.len();
                let cur = state.selected_daemon_idx as isize;
                state.selected_daemon_idx = (cur + delta).clamp(0, (len - 1) as isize) as usize;
                return;
            }
            state.detail_scroll.scroll_by(delta);
            if delta < 0 {
                state.auto_follow = false;
            }
        }
        FocusArea::Log => move_panel_selection(state, Panel::Jobs, delta, loader),
        FocusArea::Sidebar => move_panel_selection(state, state.active_panel, delta, loader),
    }
}

fn move_top(state: &mut AppState, loader: &MiseLoader) {
    match state.focus {
        FocusArea::Main => {
            if state.active_panel == Panel::Config
                && state.config_subview == ConfigSubView::Services
                && !state.config_vm.daemons.is_empty()
            {
                state.selected_daemon_idx = 0;
                return;
            }
            state.detail_scroll.scroll_top();
            state.auto_follow = false;
        }
        FocusArea::Log => {
            if state.current_list_len(Panel::Jobs) > 0 {
                state.list_states.jobs.select(Some(0));
                state.selected_job_id = state.selected_command_log_entry().and_then(|e| e.job_id);
            }
        }
        FocusArea::Sidebar => {
            let panel = state.active_panel;
            if state.current_list_len(panel) > 0 {
                state.list_states.get_mut(panel).select(Some(0));
                state.detail_scroll.scroll_top();
                state.preload_selected_content();
                ensure_active_data_loaded(state, loader);
            }
        }
    }
}

fn move_bottom(state: &mut AppState, loader: &MiseLoader) {
    match state.focus {
        FocusArea::Main => {
            if state.active_panel == Panel::Config
                && state.config_subview == ConfigSubView::Services
                && !state.config_vm.daemons.is_empty()
            {
                state.selected_daemon_idx = state.config_vm.daemons.len() - 1;
                return;
            }
            state.detail_scroll.scroll_bottom();
        }
        FocusArea::Log => {
            let len = state.current_list_len(Panel::Jobs);
            if len > 0 {
                state.list_states.jobs.select(Some(len - 1));
                state.selected_job_id = state.selected_command_log_entry().and_then(|e| e.job_id);
            }
        }
        FocusArea::Sidebar => {
            let panel = state.active_panel;
            let len = state.current_list_len(panel);
            if len > 0 {
                state.list_states.get_mut(panel).select(Some(len - 1));
                state.detail_scroll.scroll_top();
                state.preload_selected_content();
                ensure_active_data_loaded(state, loader);
            }
        }
    }
}

pub(super) fn move_panel_selection(
    state: &mut AppState,
    panel: Panel,
    delta: isize,
    loader: &MiseLoader,
) {
    let len = state.current_list_len(panel);
    let list = state.list_states.get_mut(panel);
    let next = (len > 0).then(|| {
        list.selected()
            .unwrap_or(0)
            .saturating_add_signed(delta)
            .min(len - 1)
    });
    list.select(next);
    if panel == Panel::Jobs {
        state.selected_job_id = state.selected_command_log_entry().and_then(|e| e.job_id);
    } else {
        state.detail_scroll.scroll_top();
        state.preload_selected_content();
        ensure_active_data_loaded(state, loader);
    }
}

fn toggle_current_task_group(state: &mut AppState) {
    let Some(idx) = state.list_states.tasks.selected() else {
        return;
    };
    let key = match state.task_rows.get(idx) {
        Some(TaskRow::Group { key, .. }) => Some(key.clone()),
        Some(TaskRow::Task { task, .. }) => Some(task_group_key(task)),
        None => None,
    };
    if let Some(k) = key {
        if state.collapsed_groups.contains(&k) {
            state.collapsed_groups.remove(&k);
        } else {
            state.collapsed_groups.insert(k.clone());
        }
        state.rebuild_task_rows();
        if let Some(pos) = state
            .task_rows
            .iter()
            .position(|r| r.group_key() == Some(k.as_str()))
        {
            state.list_states.tasks.select(Some(pos));
        }
    }
}

pub fn should_open_template_scaffold(state: &AppState, task: &MiseTask) -> bool {
    template_candidate(state, task) && !state.task_definition_unresolved(task)
}

fn template_candidate(state: &AppState, task: &MiseTask) -> bool {
    task.global
        && task.name == "new"
        && (!state.templates_ready() || !state.templates.is_empty())
        && task
            .usage_spec
            .as_ref()
            .is_none_or(|spec| !spec.has_any_inputs())
        && state
            .task_info_cache
            .get(&task.name)
            .and_then(|info| info.usage_spec.as_ref())
            .is_none_or(|spec| !spec.has_any_inputs())
}

pub fn open_template_scaffold(
    state: &mut AppState,
    initial_template: Option<&str>,
    background: bool,
    force: bool,
) {
    if !state
        .current_task("new")
        .is_some_and(|task| should_open_template_scaffold(state, task))
    {
        state.push_toast(ToastLevel::Warning, "Global new task unavailable");
        return;
    }
    if !state.templates_ready() {
        state.push_toast(
            ToastLevel::Warning,
            "Templates not ready. Try again after loading.",
        );
        return;
    }
    let Some(selected_template) = state
        .templates
        .iter()
        .position(|t| initial_template.is_none_or(|name| t.name == name))
    else {
        state.push_toast(
            ToastLevel::Warning,
            "Template unavailable. Select a template again.",
        );
        return;
    };
    state.overlay = Overlay::TemplateScaffold {
        selected_template,
        project_name: TextInput::default(),
        validation: validate_scaffold_project_name(&state.workdir, ""),
        background,
        force,
        return_to_generate: initial_template.is_some(),
    };
    state.dirty = true;
}

/// Validate a project directory name for `mise run new -- <template> <name>`.
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn validate_scaffold_project_name(
    workdir: &std::path::Path,
    raw_name: &str,
) -> Result<PathBuf, &'static str> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let name = raw_name.trim();
    if name.is_empty() {
        return Err("Enter a project directory name");
    }
    if name.contains('/') || name.contains('\\') || name.starts_with('.') {
        return Err("Project name must be a single directory name (no `/` or leading `.`)");
    }
    if name.chars().any(char::is_whitespace) {
        return Err("Project name cannot contain spaces");
    }
    let target = workdir.join(name);
    match target.symlink_metadata() {
        Ok(_) => Err("Target directory already exists"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(target),
        Err(_) => Err("Cannot inspect target directory"),
    }
}

fn collect_recent_args(entries: &[crate::mise::schema::TaskHistoryEntry]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.args.is_empty() {
            continue;
        }
        let joined = crate::runner::foreground::join_shell_words(&entry.args);
        if !out.contains(&joined) {
            out.push(joined);
            if out.len() >= 8 {
                break;
            }
        }
    }
    out
}

fn open_task_args_form(
    state: &mut AppState,
    task: &MiseTask,
    background: bool,
    force: bool,
    loader: &MiseLoader,
) {
    let fields = task
        .usage_spec
        .as_ref()
        .map(build_arg_fields)
        .unwrap_or_default();

    if (fields.is_empty()
        || state
            .domain_states
            .get_target(Domain::TaskInfo, Some(&task.name))
            .error()
            .is_some())
        && !state.task_info_cache.contains_key(&task.name)
    {
        request_target(state, loader, Domain::TaskInfo, &task.name);
    }

    let recent_args = state
        .task_history_cache
        .get(&task.name)
        .map(|entries| collect_recent_args(entries))
        .unwrap_or_default();

    if !state.task_history_cache.contains_key(&task.name) {
        request_target(state, loader, Domain::TaskHistory, &task.name);
    }

    let focus = if fields.is_empty() {
        ArgsFocus::ExtraArgs
    } else {
        ArgsFocus::Field(0)
    };
    state.stats.record_ui_action("tasks:ArgsForm");
    state.overlay = Overlay::TaskArgsForm {
        task_name: task.name.clone(),
        background,
        force,
        fields,
        extra_args: TextInput::default(),
        recent_args,
        focus,
    };
    state.dirty = true;
}

fn build_arg_fields(spec: &crate::mise::schema::TaskUsageSpec) -> Vec<ArgField> {
    let mut fields = Vec::new();
    for arg in &spec.cmd.args {
        let (kind, input) = if !arg.choices.is_empty() {
            let selected = arg
                .default
                .as_deref()
                .and_then(|d| arg.choices.iter().position(|c| c == d))
                .or(arg.required.then_some(0));
            (
                ArgFieldKind::Choice {
                    choices: arg.choices.clone(),
                    selected,
                },
                TextInput::default(),
            )
        } else {
            (
                ArgFieldKind::Text,
                TextInput::new(arg.default.clone().unwrap_or_default()),
            )
        };
        fields.push(ArgField {
            name: arg.name.clone(),
            flag: None,
            help: arg.help.clone().unwrap_or_else(|| arg.usage.clone()),
            required: arg.required,
            kind,
            edited: false,
            input,
        });
    }
    for flag in &spec.cmd.flags {
        let flag_tok = flag
            .long
            .first()
            .map(|l| format!("--{l}"))
            .or_else(|| flag.short.first().map(|s| format!("-{s}")))
            .unwrap_or_else(|| format!("--{}", flag.name));
        let (kind, input) = match &flag.arg {
            None => {
                let enabled = flag
                    .default
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("true") || d == "1");
                let negate = flag.negate.clone().filter(|v| {
                    v.starts_with('-')
                        && !v.trim_start_matches('-').is_empty()
                        && *v != flag_tok
                        && !v.chars().any(char::is_whitespace)
                });
                (
                    ArgFieldKind::Bool {
                        enabled,
                        default_on: enabled,
                        negate,
                    },
                    TextInput::default(),
                )
            }
            Some(arg) if !arg.choices.is_empty() => {
                let default_val = flag.default.as_deref().or(arg.default.as_deref());
                let selected = default_val
                    .and_then(|d| arg.choices.iter().position(|c| c == d))
                    .or(flag.required.then_some(0));
                (
                    ArgFieldKind::Choice {
                        choices: arg.choices.clone(),
                        selected,
                    },
                    TextInput::default(),
                )
            }
            Some(arg) => {
                let default_val = flag
                    .default
                    .clone()
                    .or_else(|| arg.default.clone())
                    .unwrap_or_default();
                (ArgFieldKind::Text, TextInput::new(default_val))
            }
        };
        fields.push(ArgField {
            name: flag.name.clone(),
            flag: Some(flag_tok),
            help: flag.help.clone().unwrap_or_else(|| flag.usage.clone()),
            required: flag.required,
            kind,
            edited: false,
            input,
        });
    }
    fields
}

fn env_target_files(state: &AppState, source_path: Option<&str>) -> (Vec<String>, Option<usize>) {
    let mut targets = vec!["mise.toml".to_string(), "mise.local.toml".to_string()];
    if let Some(env_name) = state.profile.as_deref().filter(|s| !s.contains(',')) {
        let candidate = format!("mise.{env_name}.toml");
        if !targets.contains(&candidate) {
            targets.push(candidate);
        }
    }

    let Some(source) = source_path else {
        return (targets, Some(0));
    };
    let path = std::path::Path::new(source);
    if !path.is_absolute() || !source.ends_with(".toml") {
        return (targets, None);
    }
    let target = path
        .strip_prefix(&state.workdir)
        .unwrap_or(path)
        .display()
        .to_string();
    let idx = targets
        .iter()
        .position(|t| t == &target)
        .unwrap_or_else(|| {
            targets.push(target);
            targets.len() - 1
        });
    (targets, Some(idx))
}

fn request_editor(state: &mut AppState, path: PathBuf, line: Option<usize>) {
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| "nvim".into());
    match split_shell_words(&editor) {
        Ok(words) if !words.is_empty() => {
            let mut argv = vec![words[0].clone()];
            argv.extend(crate::runner::build_editor_args(
                &words[0],
                &words[1..],
                &path,
                line,
            ));
            let safe_base = state.redact_editor_args(&words[1..]);
            let mut display_argv = vec![state.redact_editor_program(&words[0])];
            display_argv.extend(crate::runner::build_editor_args(
                &words[0], &safe_base, &path, line,
            ));
            state.request_foreground(ForegroundRequest::EditFile {
                path,
                argv,
                display_argv,
            });
        }
        Ok(_) => state.push_toast(ToastLevel::Error, "$EDITOR is empty"),
        Err(e) => state.push_toast(ToastLevel::Error, e.to_string()),
    }
}

fn spawn_user_mise_job(
    state: &mut AppState,
    runner: &BackgroundRunner,
    args: Vec<String>,
    label: String,
    task_name: Option<String>,
    sensitive_value: bool,
) -> JobId {
    state.stats.record_mise_args(&args);
    if let Some(ref t) = task_name {
        state.stats.record_task(t);
    }
    let cmd_display = state.format_mise_command_safe(&args, sensitive_value);
    let job_id = runner.spawn_mise_command(state.workdir.clone(), state.profile.clone(), args);
    let record = JobRecord {
        id: job_id,
        label,
        task_name,
        task_replay: None,
        command_display: cmd_display.clone(),
        pid: None,
        started_at: Instant::now(),
        status: JobStatus::Running,
        lines: vec![JobOutputLine {
            text: format!("$ {cmd_display}"),
            is_stderr: false,
        }],
    };
    state.jobs.insert(job_id, record);
    state.selected_job_id = Some(job_id);
    state.update_log(|state| {
        state.command_log.record(
            CommandSource::User,
            cmd_display,
            Some(job_id),
            JobStatus::Running,
            Some(format!("job #{}", job_id.0)),
        );
    });
    job_id
}

fn copy_and_toast(state: &mut AppState, text: &str, label: &str, is_secret: bool) {
    match copy_to_clipboard_detailed(text) {
        Ok(method) => {
            if is_secret {
                state.push_toast(
                    ToastLevel::Warning,
                    format!("{label} via {} (SENSITIVE VALUE COPIED!)", method.label()),
                );
            } else {
                state.push_toast(
                    ToastLevel::Success,
                    format!("{label} via {}", method.label()),
                );
            }
        }
        Err(err) => {
            state.push_toast(ToastLevel::Error, format!("Clipboard error: {err}"));
        }
    }
}

#[allow(clippy::disallowed_methods)] // explicit I/O boundary
fn open_url(url: &str) -> anyhow::Result<()> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn rerun_task(
    state: &mut AppState,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
    name: String,
    replay: Option<TaskReplay>,
) {
    if state.is_domain_loading(Domain::Tasks) {
        state.push_toast(ToastLevel::Info, "Wait for task data, then press r again.");
        return;
    }
    let Some(task) = state.current_task(&name).cloned() else {
        state.push_toast(ToastLevel::Warning, "Task unavailable in this profile");
        return;
    };
    let Some(TaskReplay {
        args,
        profile,
        background,
        force,
    }) = replay
    else {
        // Watches still use the normal task entry point.
        start_task(state, loader, runner, &task, Action::TaskRunBackground);
        return;
    };
    if profile != state.profile {
        state.push_toast(
            ToastLevel::Warning,
            "Cannot replay this task in a different profile. Re-enter task arguments in Tasks (A).",
        );
        return;
    }
    if template_candidate(state, &task) {
        if state.task_definition_unresolved(&task) {
            request_target(state, loader, Domain::TaskInfo, &name);
            state.push_toast(ToastLevel::Info, "Wait for task data, then press r again.");
        } else {
            open_template_scaffold(state, None, background, force);
        }
        return;
    }
    let Some(args) = args else {
        state.push_toast(ToastLevel::Warning, "Re-enter task arguments in Tasks (A).");
        return;
    };
    if args.is_empty() {
        start_plain_task(state, loader, runner, &task, background, force, false);
        return;
    }
    if state.domain_error(Domain::Env).is_some() {
        state.push_toast(
            ToastLevel::Warning,
            "Env failed. Reload (R) or re-enter arguments in Tasks (A).",
        );
        return;
    }
    let needs_info = !state.task_argument_definition_ready(&name);
    if needs_info || !state.env_ready() {
        if needs_info {
            request_target(state, loader, Domain::TaskInfo, &name);
        }
        state.push_toast(
            ToastLevel::Info,
            "Wait for task and Env data, then press r again.",
        );
        return;
    }
    if state.sensitive_task_args(&name, &args) {
        state.push_toast(ToastLevel::Warning, "Re-enter task arguments in Tasks (A).");
    } else {
        launch_task_execution(state, runner, name, args, background, force);
    }
}

fn start_task(
    state: &mut AppState,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
    task: &MiseTask,
    action: Action,
) {
    let background = action != Action::TaskRunForeground;
    let force = action == Action::TaskRunForce;
    if should_open_template_scaffold(state, task) {
        open_template_scaffold(state, None, background, force);
    } else {
        start_plain_task(
            state,
            loader,
            runner,
            task,
            background,
            force,
            action == Action::TaskRunWithArgs,
        );
    }
}

fn start_plain_task(
    state: &mut AppState,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
    task: &MiseTask,
    background: bool,
    force: bool,
    with_args: bool,
) {
    let info = state.task_info_cache.get(&task.name).unwrap_or(task);
    if state.task_definition_unresolved(task)
        || with_args
        || info
            .usage_spec
            .as_ref()
            .is_some_and(|u| u.has_required_inputs())
    {
        let info = info.clone();
        open_task_args_form(state, &info, background, force, loader);
    } else {
        launch_task_execution(
            state,
            runner,
            task.name.clone(),
            Vec::new(),
            background,
            force,
        );
    }
}
