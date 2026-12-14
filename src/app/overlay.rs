use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::action::{
    Action, ConfigSubView, Domain, EnvSubView, FocusArea, Panel, TaskSubView, ToastLevel,
    ToolSubView,
};
use crate::app::keymap::{KeyContext, help_entries, palette_items, resolve_menu_key};
use crate::app::reducer::{
    apply_action, ensure_active_data_loaded, execute_confirmed, jump_to_task,
    launch_task_execution, move_panel_selection, open_template_scaffold, trigger_hot_reload,
    validate_scaffold_project_name,
};
use crate::app::state::{
    AppState, ArgFieldKind, ArgsFocus, ConfirmAction, EnvFormFocus, EnvFormMode, GenerateKind,
    InstallScope, JumpHint, JumpTarget, Overlay, RegistryStep, StatsScope, TargetFilePolicy,
    TextInput,
};
use crate::mise::loader::MiseLoader;
use crate::model::fuzzy::fuzzy_match;
use crate::runner::BackgroundRunner;
use crate::ui::layout::LayoutMap;

const SUBVIEW_HINT_KEYS: &[char] = &['a', 's', 'd', 'f'];
const ROW_HINT_KEYS: &[char] = &[
    'g', 'h', 'j', 'k', 'l', 'w', 'r', 't', 'y', 'u', 'i', 'o', 'p', 'q', 'z', 'x', 'c', 'v', 'b',
    'n', 'm',
];

/// Generate strictly prefix-free 1-char + 2-char Avy hint codes for `count` items.
/// - When `count <= alphabet.len()`: every item gets a 1-char code (instant 1-key jump).
/// - When `count > alphabet.len()`: reserves the minimal number of trailing letters as prefixes
///   so earlier rows stay 1-key and overflow rows get unambiguous 2-key codes (up to `K * K` rows).
pub fn generate_avy_codes(alphabet: &[char], count: usize) -> Vec<(char, Option<char>)> {
    let k = alphabet.len();
    if k == 0 || count == 0 {
        return Vec::new();
    }
    if count <= k {
        return alphabet[..count].iter().map(|&c| (c, None)).collect();
    }
    let max_cap = k * k;
    let effective = count.min(max_cap);
    let prefix_count = if k <= 1 {
        0
    } else {
        (effective - k).div_ceil(k - 1).min(k)
    };
    let single_count = k.saturating_sub(prefix_count);

    let mut out = Vec::with_capacity(effective);
    for &c in &alphabet[..single_count] {
        out.push((c, None));
    }
    'outer: for &p in &alphabet[single_count..k] {
        for &q in alphabet {
            if out.len() >= effective {
                break 'outer;
            }
            out.push((p, Some(q)));
        }
    }
    out
}

/// Compute deterministic Avy/Ace-Window-style jump hints for all jumpable targets on screen.
/// Shared between `handle_overlay_key` and `ui::overlay::render` so labels and targets are 100% aligned.
pub fn compute_jump_hints(state: &AppState, layout: &LayoutMap) -> Vec<JumpHint> {
    let mut hints = Vec::new();

    // 1. Right-pane sub-view tabs (`a`, `s`, `d`, `f`)
    let subview_count = match state.active_panel {
        Panel::Tasks => TaskSubView::ALL.len(),
        Panel::Tools => ToolSubView::ALL.len(),
        Panel::Env => EnvSubView::ALL.len(),
        Panel::Config => ConfigSubView::ALL.len(),
        Panel::Jobs => 0,
    };
    for (idx, &key) in SUBVIEW_HINT_KEYS.iter().take(subview_count).enumerate() {
        let rect = layout
            .main_subtabs
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, r)| *r);
        let (col, row, visible) = match rect {
            Some(r) if r.width > 0 && r.height > 0 => (r.x, r.y, true),
            _ => (0, 0, false),
        };
        hints.push(JumpHint {
            first: key,
            second: None,
            col,
            row,
            target: JumpTarget::SubView(idx),
            visible,
        });
    }

    // 2. Panels (`1` - `5`) — anchored directly on `[N]` so brackets never double up
    for panel in Panel::ALL {
        let key = char::from(b'0' + panel.number());
        let rect = if panel == Panel::Jobs {
            if layout.log_area.width > 0 && layout.log_area.height > 0 {
                Some(layout.log_area)
            } else {
                layout
                    .header_panels
                    .iter()
                    .find(|(p, _)| *p == panel)
                    .map(|(_, r)| *r)
            }
        } else {
            layout
                .sidebar_panels
                .iter()
                .find(|(p, outer, _)| *p == panel && outer.width > 0 && outer.height > 0)
                .map(|(_, outer, _)| *outer)
                .or_else(|| {
                    layout
                        .header_panels
                        .iter()
                        .find(|(p, _)| *p == panel)
                        .map(|(_, r)| *r)
                })
        };
        let (col, row, visible) = match rect {
            Some(r) if r.width > 0 && r.height > 0 => {
                let c = if layout.is_narrow {
                    r.x
                } else {
                    r.x.saturating_add(2)
                };
                (c, r.y, true)
            }
            _ => (0, 0, false),
        };
        hints.push(JumpHint {
            first: key,
            second: None,
            col,
            row,
            target: JumpTarget::Panel(panel),
            visible,
        });
    }

    // 3. Header `ENV:[profile]` badge (`e`)
    let prof_vis = layout.header_profile.width > 0 && layout.header_profile.height > 0;
    hints.push(JumpHint {
        first: 'e',
        second: None,
        col: layout.header_profile.x,
        row: layout.header_profile.y,
        target: JumpTarget::ProfileSwitcher,
        visible: prof_vis,
    });

    // 4. Visible rows in the active list (prefix-free 1-char + 2-char Avy codes up to 441 rows!)
    let sidebar = layout
        .sidebar_panels
        .iter()
        .find(|(_, _, inner)| !inner.is_empty())
        .map(|(panel, _, inner)| (*panel, FocusArea::Sidebar, *inner));
    let log =
        (!layout.log_inner.is_empty()).then_some((Panel::Jobs, FocusArea::Log, layout.log_inner));
    let list = match state.focus {
        FocusArea::Log => log.or(sidebar),
        FocusArea::Main if state.active_panel == Panel::Jobs => log.or(sidebar),
        FocusArea::Sidebar | FocusArea::Main => sidebar,
    };

    if let Some((target_panel, focus, inner)) = list {
        let offset = state.list_states.get(target_panel).offset();
        let len = state.current_list_len(target_panel);
        let visible_rows = (inner.height as usize).min(len.saturating_sub(offset));
        let codes = generate_avy_codes(ROW_HINT_KEYS, visible_rows);
        for (i, (first, second)) in codes.into_iter().enumerate() {
            let row_index = offset + i;
            hints.push(JumpHint {
                first,
                second,
                col: inner.x,
                row: inner.y.saturating_add(i as u16),
                target: JumpTarget::ListRow {
                    panel: target_panel,
                    focus,
                    row_index,
                },
                visible: true,
            });
        }
    }

    hints
}

/// Filter `ProfileSwitcher` candidates live with fuzzy matching (shared between key handler & renderer).
pub fn filtered_profile_candidates(
    candidates: &[String],
    query: &str,
) -> Vec<(String, Vec<usize>)> {
    let q = query.trim();
    if q.is_empty() {
        return candidates.iter().map(|c| (c.clone(), Vec::new())).collect();
    }
    let mut scored: Vec<(i32, String, Vec<usize>)> = candidates
        .iter()
        .filter_map(|c| fuzzy_match(q, c).map(|m| (m.score, c.clone(), m.matched_indices)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, c, idx)| (c, idx)).collect()
}

/// Handle keyboard input when an `Overlay` is active. Returns `true` if handled.
pub fn handle_overlay_key(
    state: &mut AppState,
    key: KeyEvent,
    layout: &LayoutMap,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) -> bool {
    if matches!(state.overlay, Overlay::None) {
        return false;
    }

    // Ctrl-C inside any overlay closes it cleanly (never traps the user)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        state.overlay = Overlay::None;
        state.dirty = true;
        return true;
    }

    let overlay = std::mem::take(&mut state.overlay);
    match overlay {
        Overlay::None => return false,
        Overlay::InvalidatedEnv(form) => {
            state.overlay = if key.code == KeyCode::Esc {
                *form
            } else {
                Overlay::InvalidatedEnv(form)
            };
        }
        Overlay::Invalidated(_) => {
            if key.code != KeyCode::Esc {
                state.overlay = overlay;
            }
        }
        Overlay::JumpHints { prefix } => match key.code {
            KeyCode::Esc | KeyCode::Char(';') => {}
            KeyCode::Backspace if prefix.is_some() => {
                state.overlay = Overlay::JumpHints { prefix: None };
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let ch = c.to_ascii_lowercase();
                let hints = compute_jump_hints(state, layout);
                match prefix {
                    None => {
                        // Direct 1-char match?
                        if let Some(hit) =
                            hints.iter().find(|h| h.first == ch && h.second.is_none())
                        {
                            execute_jump_target(state, hit.target, loader, runner);
                        } else if hints.iter().any(|h| h.first == ch && h.second.is_some()) {
                            // Prefix of 2-char Avy hints -> narrow on screen!
                            state.overlay = Overlay::JumpHints { prefix: Some(ch) };
                        }
                    }
                    Some(p) => {
                        if let Some(hit) =
                            hints.iter().find(|h| h.first == p && h.second == Some(ch))
                        {
                            execute_jump_target(state, hit.target, loader, runner);
                        }
                    }
                }
            }
            _ => {}
        },
        Overlay::UsageStats {
            mut scope,
            mut scroll,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                scope = scope.next();
                scroll = 0;
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                scope = scope.prev();
                scroll = 0;
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::Char('1') => {
                state.overlay = Overlay::UsageStats {
                    scope: StatsScope::Global,
                    scroll: 0,
                };
            }
            KeyCode::Char('2') => {
                state.overlay = Overlay::UsageStats {
                    scope: StatsScope::CurrentProject,
                    scroll: 0,
                };
            }
            KeyCode::Char('3') => {
                state.overlay = Overlay::UsageStats {
                    scope: StatsScope::Projects,
                    scroll: 0,
                };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                scroll = scroll.saturating_add(1).min(layout.usage_max_scroll);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::Up | KeyCode::Char('k') => {
                scroll = scroll.saturating_sub(1);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::PageDown => {
                scroll = scroll.saturating_add(8).min(layout.usage_max_scroll);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::PageUp => {
                scroll = scroll.saturating_sub(8);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::Char('c') => {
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
                    Err(e) => {
                        state.push_toast(ToastLevel::Error, format!("Reset stats failed: {e}"));
                    }
                }
                state.overlay = Overlay::UsageStats { scope, scroll: 0 };
            }
            _ => {
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
        },
        Overlay::Help {
            mut query,
            mut selected,
        } => {
            let entries = help_entries(state, &query.value);
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Char('?') if query.value.is_empty() => {}
                KeyCode::Down => {
                    if !entries.is_empty() {
                        selected = (selected + 1).min(entries.len() - 1);
                    }
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::Up => {
                    selected = selected.saturating_sub(1);
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !entries.is_empty() {
                        selected = (selected + 1) % entries.len();
                    }
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !entries.is_empty() {
                        selected = if selected == 0 {
                            entries.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::PageDown => {
                    if !entries.is_empty() {
                        selected = (selected + 8).min(entries.len() - 1);
                    }
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::PageUp => {
                    selected = selected.saturating_sub(8);
                    state.overlay = Overlay::Help { query, selected };
                }
                KeyCode::Enter => {
                    if let Some(binding) = entries.get(selected) {
                        let action = binding.action.clone();
                        apply_action(state, action, loader, runner);
                    }
                }
                _ => {
                    if handle_text_input(&mut query, key) {
                        selected = 0;
                    }
                    state.overlay = Overlay::Help { query, selected };
                }
            }
        }
        Overlay::Filter { panel, mut input } => match key.code {
            KeyCode::Enter => {
                *state.filters.get_mut(panel) = input.value;
                state.rebuild_panel(panel);
                move_panel_selection(state, panel, 0, loader);
            }
            KeyCode::Esc => {
                state.filters.get_mut(panel).clear();
                state.rebuild_panel(panel);
                move_panel_selection(state, panel, 0, loader);
                state.push_toast(ToastLevel::Info, "Filter cleared");
            }
            KeyCode::Down => {
                move_panel_selection(state, panel, 1, loader);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Up => {
                move_panel_selection(state, panel, -1, loader);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                move_panel_selection(state, panel, 1, loader);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                move_panel_selection(state, panel, -1, loader);
                state.overlay = Overlay::Filter { panel, input };
            }
            _ => {
                if handle_text_input(&mut input, key) {
                    *state.filters.get_mut(panel) = input.value.clone();
                    state.rebuild_panel(panel);
                    move_panel_selection(state, panel, 0, loader);
                }
                state.overlay = Overlay::Filter { panel, input };
            }
        },
        Overlay::ContextMenu {
            title,
            items,
            mut selected,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('x') | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                if !items.is_empty() {
                    selected = (selected + 1) % items.len();
                }
                state.overlay = Overlay::ContextMenu {
                    title,
                    items,
                    selected,
                };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !items.is_empty() {
                    selected = if selected == 0 {
                        items.len() - 1
                    } else {
                        selected - 1
                    };
                }
                state.overlay = Overlay::ContextMenu {
                    title,
                    items,
                    selected,
                };
            }
            KeyCode::Enter => {
                if let Some(item) = items.get(selected) {
                    let action = item.action.clone();
                    apply_action(state, action, loader, runner);
                }
            }
            KeyCode::Char(_) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let action = resolve_menu_key(key, KeyContext::from_state(state));
                if let Some(item) = items.iter().find(|i| Some(&i.action) == action.as_ref()) {
                    let action = item.action.clone();
                    apply_action(state, action, loader, runner);
                } else {
                    state.overlay = Overlay::ContextMenu {
                        title,
                        items,
                        selected,
                    };
                }
            }
            _ => {
                state.overlay = Overlay::ContextMenu {
                    title,
                    items,
                    selected,
                };
            }
        },
        Overlay::CommandPalette {
            mut query,
            mut selected,
        } => {
            let items = palette_items(state, &query.value);
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Down => {
                    if !items.is_empty() {
                        selected = (selected + 1).min(items.len() - 1);
                    }
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::Up => {
                    selected = selected.saturating_sub(1);
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::PageDown => {
                    if !items.is_empty() {
                        selected = (selected + 8).min(items.len() - 1);
                    }
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::PageUp => {
                    selected = selected.saturating_sub(8);
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !items.is_empty() {
                        selected = (selected + 1) % items.len();
                    }
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !items.is_empty() {
                        selected = if selected == 0 {
                            items.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
                KeyCode::Enter => {
                    if let Some(item) = items.get(selected) {
                        if let Some(task_name) = item.label.strip_prefix("Task: ") {
                            jump_to_task(state, task_name, loader);
                        } else {
                            let action = item.action.clone();
                            apply_action(state, action, loader, runner);
                        }
                    }
                }
                _ => {
                    if handle_text_input(&mut query, key) {
                        selected = 0;
                    }
                    state.overlay = Overlay::CommandPalette { query, selected };
                }
            }
        }
        Overlay::ProfileSwitcher {
            candidates,
            mut input,
            mut selected,
        } => {
            let filtered = filtered_profile_candidates(&candidates, &input.value);
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Down => {
                    if !filtered.is_empty() {
                        selected = (selected + 1) % filtered.len();
                    }
                    state.overlay = Overlay::ProfileSwitcher {
                        candidates,
                        input,
                        selected,
                    };
                }
                KeyCode::Up => {
                    if !filtered.is_empty() {
                        selected = if selected == 0 {
                            filtered.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    state.overlay = Overlay::ProfileSwitcher {
                        candidates,
                        input,
                        selected,
                    };
                }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !filtered.is_empty() {
                        selected = (selected + 1) % filtered.len();
                    }
                    state.overlay = Overlay::ProfileSwitcher {
                        candidates,
                        input,
                        selected,
                    };
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !filtered.is_empty() {
                        selected = if selected == 0 {
                            filtered.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    state.overlay = Overlay::ProfileSwitcher {
                        candidates,
                        input,
                        selected,
                    };
                }
                KeyCode::Enter => {
                    let chosen = if let Some((cand, _)) = filtered.get(selected) {
                        cand.clone()
                    } else if !input.value.trim().is_empty() {
                        input.value.trim().to_string()
                    } else {
                        "default".to_string()
                    };
                    let next_profile = if chosen == "default" || chosen.is_empty() {
                        None
                    } else {
                        Some(chosen.clone())
                    };
                    if state.profile != next_profile {
                        state.tasks.clear();
                        state.templates.clear();
                        state.last_task = None;
                        state.latest_task_job.clear();
                        state.profile = next_profile;
                    }
                    let label = state.profile.as_deref().unwrap_or("default").to_string();
                    state.push_toast(ToastLevel::Info, format!("Switched MISE_ENV -> {label}"));
                    trigger_hot_reload(state, loader, true);
                }
                _ => {
                    if handle_text_input(&mut input, key) {
                        selected = 0;
                    }
                    state.overlay = Overlay::ProfileSwitcher {
                        candidates,
                        input,
                        selected,
                    };
                }
            }
        }
        Overlay::Confirm {
            title,
            detail,
            command_preview,
            action,
        } => match key.code {
            KeyCode::Char('y') | KeyCode::Enter if layout.confirmation_visible => {
                execute_confirmed(state, action, runner);
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                state.push_toast(ToastLevel::Info, "Action cancelled");
            }
            _ => {
                state.overlay = Overlay::Confirm {
                    title,
                    detail,
                    command_preview,
                    action,
                };
            }
        },
        Overlay::TaskArgsForm {
            task_name,
            mut background,
            mut force,
            mut fields,
            mut extra_args,
            recent_args,
            mut focus,
        } => {
            let mut keep_open = true;
            match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Down | KeyCode::Up
                    if !recent_args.is_empty()
                        && (!matches!(focus, ArgsFocus::Field(_))
                            || (key.code == KeyCode::Up && focus == ArgsFocus::Field(0))) =>
                {
                    let len = recent_args.len();
                    let next = match (focus, key.code) {
                        (ArgsFocus::History(Some(i)), KeyCode::Up) => (i + len - 1) % len,
                        (ArgsFocus::History(Some(i)), _) => (i + 1) % len,
                        (_, KeyCode::Up) => len - 1,
                        _ => 0,
                    };
                    let step = if key.code == KeyCode::Up { len - 1 } else { 1 };
                    if let Some(index) = (0..len)
                        .map(|offset| (next + offset * step) % len)
                        .find(|&i| state.can_recall_args(&task_name, &recent_args[i]))
                    {
                        focus = ArgsFocus::History(Some(index));
                        extra_args = TextInput::new(recent_args[index].clone());
                    } else {
                        state.push_toast(ToastLevel::Warning, "Re-enter sensitive arguments");
                    }
                }
                KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up
                    if !fields.is_empty() =>
                {
                    if matches!(focus, ArgsFocus::History(_)) {
                        extra_args = TextInput::default();
                    }
                    let current = match focus {
                        ArgsFocus::Field(i) => i,
                        _ => fields.len(),
                    };
                    let step = if matches!(key.code, KeyCode::Tab | KeyCode::Down) {
                        1
                    } else {
                        fields.len()
                    };
                    let next = (current + step) % (fields.len() + 1);
                    focus = if next == fields.len() {
                        ArgsFocus::ExtraArgs
                    } else {
                        ArgsFocus::Field(next)
                    };
                }
                KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if !state.task_requires_tty(&task_name) {
                        background = !background;
                    }
                }
                KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    force = !force;
                }
                KeyCode::Enter => {
                    match focus.build_args(&fields, &extra_args.value, state, &task_name) {
                        Ok(_) if state.current_task(&task_name).is_none() => {
                            state.push_toast(
                                ToastLevel::Warning,
                                "Task unavailable. Wait for the current task list.",
                            );
                        }
                        Ok(_)
                            if state.current_task(&task_name).is_some_and(|t| {
                                crate::app::reducer::should_open_template_scaffold(state, t)
                            }) =>
                        {
                            open_template_scaffold(state, None, background, force);
                            keep_open = false;
                        }
                        Ok(args) => {
                            launch_task_execution(
                                state,
                                runner,
                                task_name.clone(),
                                args,
                                background,
                                force,
                            );
                            keep_open = false;
                        }
                        Err((invalid, message)) => {
                            focus = invalid;
                            state.push_toast(ToastLevel::Warning, message);
                        }
                    }
                }
                _ => match focus {
                    ArgsFocus::Field(idx) if idx < fields.len() => {
                        let field = &mut fields[idx];
                        match &mut field.kind {
                            ArgFieldKind::Bool {
                                enabled,
                                default_on,
                                negate,
                            } => {
                                if matches!(
                                    key.code,
                                    KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                                ) && (!*default_on || negate.is_some())
                                {
                                    *enabled = !*enabled;
                                    field.edited = true;
                                }
                            }
                            ArgFieldKind::Choice { choices, selected } => {
                                let count = choices.len() + usize::from(!field.required);
                                let current = selected.unwrap_or(choices.len());
                                let next = match key.code {
                                    KeyCode::Left => (current + count - 1) % count,
                                    KeyCode::Right | KeyCode::Char(' ') => (current + 1) % count,
                                    _ => current,
                                };
                                if current != next {
                                    field.edited = true;
                                    *selected = (next < choices.len()).then_some(next);
                                }
                            }
                            ArgFieldKind::Text => {
                                let protected = state.known_sensitive_field(&task_name, field);
                                field.edited |= handle_text_input(&mut field.input, key);
                                if protected
                                    && !field.input.value.trim().is_empty()
                                    && !state.known_sensitive_field(&task_name, field)
                                {
                                    state.overlay = Overlay::Invalidated(
                                        "Re-enter sensitive arguments after changing an option.",
                                    );
                                    state.dirty = true;
                                    return true;
                                }
                            }
                        }
                    }
                    _ => {
                        if matches!(focus, ArgsFocus::History(_))
                            && !state.argument_metadata_ready(&task_name)
                            && !(key.code == KeyCode::Char('u')
                                && key.modifiers.contains(KeyModifiers::CONTROL))
                        {
                            state.push_toast(
                                ToastLevel::Warning,
                                "Wait for task and Env data before editing recalled arguments",
                            );
                        } else {
                            let old_len = extra_args.value.len();
                            let protected = extra_args.cursor < extra_args.value.chars().count()
                                && state.known_sensitive_input(&task_name, &extra_args.value);
                            if handle_text_input(&mut extra_args, key) {
                                if protected
                                    && !extra_args.value.is_empty()
                                    && extra_args.value.len() != old_len
                                {
                                    state.overlay = Overlay::Invalidated(
                                        "Re-enter sensitive arguments after changing an option.",
                                    );
                                    state.dirty = true;
                                    return true;
                                }
                                focus.detach_history();
                            }
                        }
                        if extra_args.value.trim().is_empty() {
                            focus.leave_history(&fields, &mut extra_args);
                        }
                    }
                },
            }
            if keep_open {
                state.overlay = Overlay::TaskArgsForm {
                    task_name,
                    background,
                    force,
                    fields,
                    extra_args,
                    recent_args,
                    focus,
                };
            }
        }
        Overlay::RegistryPicker { step } => match step {
            RegistryStep::SearchTool {
                mut query,
                mut selected,
            } => {
                let matches = state.filtered_registry(&query.value);
                selected = selected.min(matches.len().saturating_sub(1));
                let mut next_step: Option<RegistryStep> = None;
                match key.code {
                    KeyCode::Esc => {}
                    KeyCode::Down => {
                        if !matches.is_empty() {
                            selected = (selected + 1).min(matches.len() - 1);
                        }
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !matches.is_empty() {
                            selected = (selected + 1) % matches.len();
                        }
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !matches.is_empty() {
                            selected = if selected == 0 {
                                matches.len() - 1
                            } else {
                                selected - 1
                            };
                        }
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::PageDown => {
                        if !matches.is_empty() {
                            selected = (selected + 10).min(matches.len() - 1);
                        }
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(10);
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                    KeyCode::Enter => {
                        if let Some(m) = matches.get(selected) {
                            let tool = m.entry.short.clone();
                            crate::app::reducer::request_target(
                                state,
                                loader,
                                Domain::ToolVersions,
                                &tool,
                            );
                            next_step = Some(RegistryStep::PickVersion {
                                tool,
                                query: TextInput::default(),
                                selected: 0,
                                versions: vec!["latest".to_string()],
                            });
                        } else {
                            next_step = Some(RegistryStep::SearchTool { query, selected });
                        }
                    }
                    _ => {
                        if handle_text_input(&mut query, key) {
                            selected = 0;
                        }
                        next_step = Some(RegistryStep::SearchTool { query, selected });
                    }
                }
                if let Some(step) = next_step {
                    state.overlay = Overlay::RegistryPicker { step };
                }
            }
            RegistryStep::PickVersion {
                tool,
                mut query,
                mut selected,
                versions,
            } => {
                let filtered: Vec<&String> = if query.value.trim().is_empty() {
                    versions.iter().collect()
                } else {
                    versions
                        .iter()
                        .filter(|v| v.contains(query.value.trim()))
                        .collect()
                };
                selected = selected.min(filtered.len().saturating_sub(1));
                let next_step = match key.code {
                    KeyCode::Esc => RegistryStep::SearchTool {
                        query: TextInput::default(),
                        selected: 0,
                    },
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
                        }
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::PageDown => {
                        if !filtered.is_empty() {
                            selected = (selected + 10).min(filtered.len() - 1);
                        }
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(10);
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !filtered.is_empty() {
                            selected = (selected + 1) % filtered.len();
                        }
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !filtered.is_empty() {
                            selected = if selected == 0 {
                                filtered.len() - 1
                            } else {
                                selected - 1
                            };
                        }
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                    KeyCode::Enter => {
                        let chosen = filtered
                            .get(selected)
                            .map(|s| (*s).clone())
                            .or_else(|| {
                                let custom = query.value.trim();
                                (!custom.is_empty()).then(|| custom.to_string())
                            })
                            .unwrap_or_else(|| "latest".to_string());
                        RegistryStep::PickScope {
                            tool,
                            version: chosen,
                            versions,
                            scope: InstallScope::Project,
                        }
                    }
                    _ => {
                        if handle_text_input(&mut query, key) {
                            selected = 0;
                        }
                        RegistryStep::PickVersion {
                            tool,
                            query,
                            selected,
                            versions,
                        }
                    }
                };
                state.overlay = Overlay::RegistryPicker { step: next_step };
            }
            RegistryStep::PickScope {
                tool,
                version,
                versions,
                mut scope,
            } => {
                let confirm_install = |state: &mut AppState, chosen: InstallScope| {
                    let spec = format!("{tool}@{version}");
                    let (args, scope_desc) = match chosen {
                        InstallScope::Global => (
                            vec!["use".into(), "-g".into(), spec.clone()],
                            "global config",
                        ),
                        InstallScope::Project => {
                            (vec!["use".into(), spec.clone()], "project mise.toml")
                        }
                    };
                    let cmd_preview = state.format_mise_command(&args);
                    state.overlay = Overlay::Confirm {
                        title: format!("Add tool `{spec}` to {scope_desc}"),
                        detail: format!("Installs and pins `{spec}` in {scope_desc}."),
                        command_preview: cmd_preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("use:{spec}"),
                        },
                    };
                };
                match key.code {
                    KeyCode::Esc => {
                        let prev_sel = versions.iter().position(|v| v == &version).unwrap_or(0);
                        state.overlay = Overlay::RegistryPicker {
                            step: RegistryStep::PickVersion {
                                tool,
                                query: TextInput::default(),
                                selected: prev_sel,
                                versions,
                            },
                        };
                    }
                    KeyCode::Up | KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('k') => {
                        scope = scope.toggle();
                        state.overlay = Overlay::RegistryPicker {
                            step: RegistryStep::PickScope {
                                tool,
                                version,
                                versions,
                                scope,
                            },
                        };
                    }
                    KeyCode::Char('1') | KeyCode::Char('p') => {
                        confirm_install(state, InstallScope::Project);
                    }
                    KeyCode::Char('2') | KeyCode::Char('g') => {
                        confirm_install(state, InstallScope::Global);
                    }
                    KeyCode::Enter => {
                        confirm_install(state, scope);
                    }
                    _ => {
                        state.overlay = Overlay::RegistryPicker {
                            step: RegistryStep::PickScope {
                                tool,
                                version,
                                versions,
                                scope,
                            },
                        };
                    }
                }
            }
        },
        Overlay::EnvSetForm {
            mut mode,
            mut value,
            mut sensitive_value,
            target_files,
            mut target_idx,
            mut target_policy,
            mut focus,
        } => {
            let mut keep_open = true;
            match key.code {
                KeyCode::Esc => {
                    keep_open = false;
                }
                KeyCode::Char('t')
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && !target_files.is_empty() =>
                {
                    target_idx = Some(target_idx.map_or(0, |i| (i + 1) % target_files.len()));
                    target_policy = TargetFilePolicy::UserPinned;
                }
                KeyCode::Tab | KeyCode::Down => {
                    focus = mode.next_focus(focus);
                }
                KeyCode::BackTab | KeyCode::Up => {
                    focus = mode.prev_focus(focus);
                }
                KeyCode::Left if focus == EnvFormFocus::TargetFile && !target_files.is_empty() => {
                    target_idx = Some(
                        (target_idx.unwrap_or(0) + target_files.len() - 1) % target_files.len(),
                    );
                    target_policy = TargetFilePolicy::UserPinned;
                }
                KeyCode::Right | KeyCode::Char(' ')
                    if focus == EnvFormFocus::TargetFile && !target_files.is_empty() =>
                {
                    target_idx = Some(target_idx.map_or(0, |i| (i + 1) % target_files.len()));
                    target_policy = TargetFilePolicy::UserPinned;
                }
                KeyCode::Enter => {
                    let k = mode.key_str().trim().to_string();
                    let v = &value.value;
                    if k.is_empty() || k.contains('=') || k.chars().any(char::is_whitespace) {
                        state.push_toast(
                            ToastLevel::Warning,
                            "Env key must be non-empty without spaces or `=`",
                        );
                        if !mode.is_edit() {
                            focus = EnvFormFocus::Key;
                        }
                    } else if !mode.is_edit() && focus == EnvFormFocus::Key && v.is_empty() {
                        // Advance smoothly from KEY to VALUE when value hasn't been entered yet
                        focus = EnvFormFocus::Value;
                    } else if let Some(error) = state.env_save_error(&mode, v, sensitive_value) {
                        state.push_toast(ToastLevel::Warning, error);
                        focus = EnvFormFocus::Value;
                    } else if let Some(target) = target_idx.and_then(|i| target_files.get(i)) {
                        let args = mode.set_args(target, v);
                        let preview = state.format_mise_command_safe(&args, sensitive_value);
                        state.overlay = Overlay::Confirm {
                            title: format!("Set `{k}` in `{target}`"),
                            detail: format!("Writes `{k}` to `{target}` via `mise set`."),
                            command_preview: preview,
                            action: ConfirmAction::SetEnv(Box::new(Overlay::EnvSetForm {
                                mode,
                                value,
                                sensitive_value,
                                target_files,
                                target_idx,
                                target_policy,
                                focus,
                            })),
                        };
                        state.dirty = true;
                        return true;
                    } else {
                        focus = EnvFormFocus::TargetFile;
                        state.push_toast(
                            ToastLevel::Warning,
                            "Select a target file with Ctrl-t before saving",
                        );
                    }
                }
                _ => match focus {
                    EnvFormFocus::Key => {
                        if let EnvFormMode::Create {
                            key: ref mut env_key,
                        } = mode
                        {
                            let old_key = env_key.value.clone();
                            handle_text_input(env_key, key);
                            if env_key.value.trim() != old_key.trim() {
                                sensitive_value = !value.value.is_empty()
                                    && (sensitive_value || !state.env_ready());
                            }
                        }
                    }
                    EnvFormFocus::Value => {
                        let was_empty = value.value.is_empty();
                        if handle_text_input(&mut value, key)
                            && (!was_empty
                                || !value.value.is_empty()
                                || (key.code == KeyCode::Char('u')
                                    && key.modifiers.contains(KeyModifiers::CONTROL)))
                        {
                            if let EnvFormMode::Edit { masked, .. } = &mut mode {
                                *masked = false;
                            }
                            if !was_empty && value.value.is_empty() && state.env_ready() {
                                sensitive_value = false;
                            }
                        }
                    }
                    EnvFormFocus::TargetFile => {}
                },
            }
            if keep_open {
                state.overlay = Overlay::EnvSetForm {
                    mode,
                    value,
                    sensitive_value,
                    target_files,
                    target_idx,
                    target_policy,
                    focus,
                };
                state.update_env_form();
            }
        }
        Overlay::GenerateMenu {
            items,
            mut selected,
        } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Char('j') | KeyCode::Down => {
                if !items.is_empty() {
                    selected = (selected + 1) % items.len();
                }
                state.overlay = Overlay::GenerateMenu { items, selected };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !items.is_empty() {
                    selected = if selected == 0 {
                        items.len() - 1
                    } else {
                        selected - 1
                    };
                }
                state.overlay = Overlay::GenerateMenu { items, selected };
            }
            KeyCode::Enter => {
                if let Some(item) = items.get(selected).cloned() {
                    match item.kind {
                        GenerateKind::MiseGenerate { args, .. } => {
                            let preview = state.format_mise_command(&args);
                            state.overlay = Overlay::Confirm {
                                title: format!("Run `{}`", item.label),
                                detail: item.description,
                                command_preview: preview,
                                action: ConfirmAction::MiseCommand {
                                    args,
                                    foreground: false,
                                    reload_after: true,
                                    label: item.label,
                                },
                            };
                        }
                        GenerateKind::WorkspaceTemplate { template_name } => {
                            if state
                                .current_task("new")
                                .is_some_and(|t| t.global && state.task_definition_unresolved(t))
                            {
                                crate::app::reducer::request_target(
                                    state,
                                    loader,
                                    Domain::TaskInfo,
                                    "new",
                                );
                                state.push_toast(ToastLevel::Warning, "Loading task definition. Select the template again when ready.");
                                state.overlay = Overlay::GenerateMenu { items, selected };
                            } else {
                                open_template_scaffold(state, Some(&template_name), true, false);
                                if matches!(state.overlay, Overlay::None) {
                                    state.overlay = Overlay::GenerateMenu { items, selected };
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                state.overlay = Overlay::GenerateMenu { items, selected };
            }
        },
        Overlay::TemplateScaffold {
            mut selected_template,
            mut project_name,
            mut validation,
            mut background,
            force,
            return_to_generate,
        } => {
            let count = state.templates.len();
            let Some(tpl) = state.templates.get(selected_template) else {
                state.push_toast(
                    ToastLevel::Warning,
                    "Template unavailable. Select a template again.",
                );
                state.dirty = true;
                return true;
            };
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => {
                    if return_to_generate {
                        let items = state.build_generate_items();
                        if let Some(selected) = items.iter().position(|item| matches!(&item.kind, GenerateKind::WorkspaceTemplate { template_name } if template_name == &tpl.name)) {
                            state.overlay = Overlay::GenerateMenu { items, selected };
                        }
                    }
                }
                KeyCode::Down | KeyCode::Tab => selected_template = (selected_template + 1) % count,
                KeyCode::Up | KeyCode::BackTab => {
                    selected_template = (selected_template + count - 1) % count
                }
                KeyCode::Char('n') if ctrl => selected_template = (selected_template + 1) % count,
                KeyCode::Char('p') if ctrl => {
                    selected_template = (selected_template + count - 1) % count
                }
                KeyCode::Char('b') if ctrl => {
                    if !state.task_requires_tty("new") {
                        background = !background;
                    }
                }
                KeyCode::Enter
                    if !state.current_task("new").is_some_and(|t| {
                        crate::app::reducer::should_open_template_scaffold(state, t)
                    }) =>
                {
                    state.push_toast(ToastLevel::Warning, "Global new task unavailable");
                }
                KeyCode::Enter if !state.templates_ready() => {
                    state.push_toast(
                        ToastLevel::Warning,
                        "Templates not ready. Try again after loading.",
                    );
                }
                KeyCode::Enter => {
                    validation =
                        validate_scaffold_project_name(&state.workdir, &project_name.value);
                    match &validation {
                        Ok(target) => {
                            let name = project_name.value.trim().to_string();
                            state.overlay = Overlay::Confirm {
                                title: "Create workspace".into(),
                                detail: format!("Create workspace at {}", target.display()),
                                command_preview: state.scaffold_command(&tpl.name, &name, force),
                                action: ConfirmAction::ScaffoldTemplate {
                                    template: tpl.name.clone(),
                                    name,
                                    background,
                                    force,
                                },
                            };
                        }
                        Err(reason) => state.push_toast(ToastLevel::Warning, *reason),
                    }
                }
                _ => {
                    handle_text_input(&mut project_name, key);
                    validation =
                        validate_scaffold_project_name(&state.workdir, &project_name.value);
                }
            }
            if key.code != KeyCode::Esc && matches!(state.overlay, Overlay::None) {
                state.overlay = Overlay::TemplateScaffold {
                    selected_template,
                    project_name,
                    validation,
                    background,
                    force,
                    return_to_generate,
                };
            }
        }
    }

    state.dirty = true;
    true
}

/// Execute a resolved Avy/Ace-Window jump target.
fn execute_jump_target(
    state: &mut AppState,
    target: JumpTarget,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) {
    match target {
        JumpTarget::Panel(panel) => {
            apply_action(state, Action::FocusPanel(panel), loader, runner);
        }
        JumpTarget::ProfileSwitcher => {
            apply_action(state, Action::OpenProfileSwitcher, loader, runner);
        }
        JumpTarget::SubView(idx) => {
            apply_action(state, Action::SelectSubView(idx), loader, runner);
        }
        JumpTarget::ListRow {
            panel,
            focus,
            row_index,
        } => {
            if row_index < state.current_list_len(panel) {
                if focus == FocusArea::Sidebar {
                    state.active_panel = panel;
                }
                state.focus = focus;
                state.list_states.get_mut(panel).select(Some(row_index));
                if panel == Panel::Jobs {
                    state.selected_job_id =
                        state.selected_command_log_entry().and_then(|e| e.job_id);
                } else {
                    state.detail_scroll.scroll_top();
                    state.preload_selected_content();
                    ensure_active_data_loaded(state, loader);
                }
            }
        }
    }
}

/// Shared Unicode-safe text input key handler (cursor movement, delete word, clear line).
pub fn handle_text_input(input: &mut TextInput, key: KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('w') => {
                input.delete_word_back();
                true
            }
            KeyCode::Char('u') => {
                input.clear();
                true
            }
            KeyCode::Char('a') => {
                input.move_home();
                false
            }
            KeyCode::Char('e') => {
                input.move_end();
                false
            }
            _ => false,
        };
    }

    match key.code {
        KeyCode::Backspace => {
            input.backspace();
            true
        }
        KeyCode::Delete => {
            input.delete_char();
            true
        }
        KeyCode::Left => {
            input.move_left();
            false
        }
        KeyCode::Right => {
            input.move_right();
            false
        }
        KeyCode::Home => {
            input.move_home();
            false
        }
        KeyCode::End => {
            input.move_end();
            false
        }
        KeyCode::Char(c) => {
            input.insert_char(c);
            true
        }
        _ => false,
    }
}
