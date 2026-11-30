use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::action::{
    Action, ConfigSubView, Domain, EnvSubView, FocusArea, Panel, TaskSubView, ToastLevel,
    ToolSubView,
};
use crate::app::keymap::{help_entries, palette_items};
use crate::app::reducer::{
    apply_action, ensure_active_data_loaded, execute_confirmed, jump_to_task,
    launch_task_execution, open_template_scaffold, trigger_hot_reload,
    validate_scaffold_project_name,
};
use crate::app::state::{
    AppState, ArgFieldKind, ConfirmAction, GenerateKind, JumpHint, JumpTarget, Overlay,
    RegistryStep, StatsScope, TextInput,
};
use crate::mise::loader::MiseLoader;
use crate::model::env::EnvRow;
use crate::model::fuzzy::fuzzy_match;
use crate::runner::{BackgroundRunner, split_shell_words};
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
    let (target_panel, inner_opt) = if state.active_panel == Panel::Jobs {
        let r = (layout.log_inner.width > 0 && layout.log_inner.height > 0)
            .then_some(layout.log_inner);
        (Panel::Jobs, r)
    } else {
        let r = layout
            .sidebar_panels
            .iter()
            .find(|(p, _, inner)| {
                *p == state.active_panel && inner.width > 0 && inner.height > 0
            })
            .map(|(_, _, inner)| *inner);
        (state.active_panel, r)
    };

    if let Some(inner) = inner_opt {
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
                target: JumpTarget::SidebarRow {
                    panel: target_panel,
                    row_index,
                },
                visible: true,
            });
        }
    }

    hints
}

/// Filter `ProfileSwitcher` candidates live with fuzzy matching (shared between key handler & renderer).
pub fn filtered_profile_candidates(candidates: &[String], query: &str) -> Vec<(String, Vec<usize>)> {
    let q = query.trim();
    if q.is_empty() {
        return candidates
            .iter()
            .map(|c| (c.clone(), Vec::new()))
            .collect();
    }
    let mut scored: Vec<(i32, String, Vec<usize>)> = candidates
        .iter()
        .filter_map(|c| {
            fuzzy_match(q, c).map(|m| (m.score, c.clone(), m.matched_indices))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .map(|(_, c, idx)| (c, idx))
        .collect()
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
                        if let Some(hit) = hints
                            .iter()
                            .find(|h| h.first == ch && h.second.is_none())
                        {
                            execute_jump_target(state, hit.target, loader, runner);
                        } else if hints
                            .iter()
                            .any(|h| h.first == ch && h.second.is_some())
                        {
                            // Prefix of 2-char Avy hints -> narrow on screen!
                            state.overlay = Overlay::JumpHints { prefix: Some(ch) };
                        }
                    }
                    Some(p) => {
                        if let Some(hit) = hints
                            .iter()
                            .find(|h| h.first == p && h.second == Some(ch))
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
                scroll = scroll.saturating_add(1);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::Up | KeyCode::Char('k') => {
                scroll = scroll.saturating_sub(1);
                state.overlay = Overlay::UsageStats { scope, scroll };
            }
            KeyCode::PageDown => {
                scroll = scroll.saturating_add(8);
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
            }
            KeyCode::Esc => {
                state.filters.get_mut(panel).clear();
                state.rebuild_panel(panel);
                state.push_toast(ToastLevel::Info, "Filter cleared");
            }
            KeyCode::Down => {
                move_filter_selection(state, panel, 1);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Up => {
                move_filter_selection(state, panel, -1);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                move_filter_selection(state, panel, 1);
                state.overlay = Overlay::Filter { panel, input };
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                move_filter_selection(state, panel, -1);
                state.overlay = Overlay::Filter { panel, input };
            }
            _ => {
                if handle_text_input(&mut input, key) {
                    *state.filters.get_mut(panel) = input.value.clone();
                    state.rebuild_panel(panel);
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
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let s = c.to_string();
                if let Some(item) = items.iter().find(|i| i.key_hint == s) {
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
                    state.profile = next_profile;
                    state.task_info_cache.clear();
                    state.task_deps_cache.clear();
                    state.task_history_cache.clear();
                    state.tools_vm.details_cache.clear();
                    state.domain_states.reset_all();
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
            KeyCode::Char('y') | KeyCode::Enter => {
                execute_confirmed(state, action, loader, runner);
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
            mut recent_idx,
            mut focused_field,
        } => {
            let total_fields = fields.len() + 1; // last field is extra_args
            let on_extra_only = fields.is_empty() && !recent_args.is_empty();
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Down if on_extra_only => {
                    let next = match recent_idx {
                        None => 0,
                        Some(i) => (i + 1) % recent_args.len(),
                    };
                    recent_idx = Some(next);
                    extra_args = TextInput::new(recent_args[next].clone());
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::Up if on_extra_only => {
                    let next = match recent_idx {
                        None => recent_args.len() - 1,
                        Some(0) => recent_args.len() - 1,
                        Some(i) => i - 1,
                    };
                    recent_idx = Some(next);
                    extra_args = TextInput::new(recent_args[next].clone());
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::Tab | KeyCode::Down => {
                    focused_field = (focused_field + 1) % total_fields;
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::BackTab | KeyCode::Up => {
                    focused_field = if focused_field == 0 {
                        total_fields - 1
                    } else {
                        focused_field - 1
                    };
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    background = !background;
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    force = !force;
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
                KeyCode::Enter => {
                    // Validate required usage_spec inputs and jump focus directly to first missing field
                    if let Some((missing_idx, missing)) = fields
                        .iter()
                        .enumerate()
                        .find(|(_, f)| f.is_missing_required())
                    {
                        state.push_toast(
                            ToastLevel::Warning,
                            format!("Required argument `{}` cannot be empty", missing.name),
                        );
                        focused_field = missing_idx;
                        state.overlay = Overlay::TaskArgsForm {
                            task_name,
                            background,
                            force,
                            fields,
                            extra_args,
                            recent_args,
                            recent_idx,
                            focused_field,
                        };
                    } else {
                        let mut built_args = Vec::new();
                        for field in &fields {
                            field.append_cli_args(&mut built_args);
                        }
                        if !extra_args.value.trim().is_empty() {
                            match split_shell_words(&extra_args.value) {
                                Ok(parsed) => built_args.extend(parsed),
                                Err(err) => {
                                    state.push_toast(ToastLevel::Error, format!("{err}"));
                                    state.overlay = Overlay::TaskArgsForm {
                                        task_name,
                                        background,
                                        force,
                                        fields,
                                        extra_args,
                                        recent_args,
                                        recent_idx,
                                        focused_field,
                                    };
                                    state.dirty = true;
                                    return true;
                                }
                            }
                        }
                        launch_task_execution(state, runner, task_name, built_args, background, force);
                    }
                }
                _ => {
                    if focused_field < fields.len() {
                        match &mut fields[focused_field].kind {
                            ArgFieldKind::Bool { enabled } => match key.code {
                                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => {
                                    *enabled = !*enabled;
                                }
                                _ => {}
                            },
                            ArgFieldKind::Choice { choices, selected } => {
                                if !choices.is_empty() {
                                    match key.code {
                                        KeyCode::Left => {
                                            *selected = if *selected == 0 {
                                                choices.len() - 1
                                            } else {
                                                *selected - 1
                                            };
                                        }
                                        KeyCode::Right | KeyCode::Char(' ') => {
                                            *selected = (*selected + 1) % choices.len();
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            ArgFieldKind::Text => {
                                handle_text_input(&mut fields[focused_field].input, key);
                            }
                        }
                    } else if handle_text_input(&mut extra_args, key) {
                        recent_idx = None;
                    }
                    state.overlay = Overlay::TaskArgsForm {
                        task_name,
                        background,
                        force,
                        fields,
                        extra_args,
                        recent_args,
                        recent_idx,
                        focused_field,
                    };
                }
            }
        }
        Overlay::RegistryPicker {
            mut query,
            mut selected,
            step,
        } => match step {
            RegistryStep::SearchTool => {
                let matches = state.filtered_registry(&query.value);
                match key.code {
                    KeyCode::Esc => {}
                    KeyCode::Down => {
                        if !matches.is_empty() {
                            selected = (selected + 1).min(matches.len() - 1);
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !matches.is_empty() {
                            selected = (selected + 1) % matches.len();
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !matches.is_empty() {
                            selected = if selected == 0 {
                                matches.len() - 1
                            } else {
                                selected - 1
                            };
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::PageDown => {
                        if !matches.is_empty() {
                            selected = (selected + 10).min(matches.len() - 1);
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(10);
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::Enter => {
                        if let Some(m) = matches.get(selected) {
                            let tool = m.entry.short.clone();
                            state
                                .domain_states
                                .mark_loading(Domain::ToolVersions, state.generation);
                            loader.request_domain(
                                state.generation,
                                state.profile.clone(),
                                Domain::ToolVersions,
                                Some(tool.clone()),
                            );
                            state.overlay = Overlay::RegistryPicker {
                                query: TextInput::default(),
                                selected: 0,
                                step: RegistryStep::PickVersion {
                                    tool,
                                    versions: vec!["latest".to_string()],
                                    loading: true,
                                },
                            };
                        } else {
                            state.overlay = Overlay::RegistryPicker {
                                query,
                                selected,
                                step: RegistryStep::SearchTool,
                            };
                        }
                    }
                    _ => {
                        if handle_text_input(&mut query, key) {
                            selected = 0;
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::SearchTool,
                        };
                    }
                }
            }
            RegistryStep::PickVersion {
                tool,
                versions,
                loading,
            } => {
                let filtered: Vec<&String> = if query.value.trim().is_empty() {
                    versions.iter().collect()
                } else {
                    versions
                        .iter()
                        .filter(|v| v.contains(query.value.trim()))
                        .collect()
                };
                match key.code {
                    KeyCode::Esc => {
                        state.overlay = Overlay::RegistryPicker {
                            query: TextInput::default(),
                            selected: 0,
                            step: RegistryStep::SearchTool,
                        };
                    }
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
                    }
                    KeyCode::PageDown => {
                        if !filtered.is_empty() {
                            selected = (selected + 10).min(filtered.len() - 1);
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(10);
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
                    }
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !filtered.is_empty() {
                            selected = (selected + 1) % filtered.len();
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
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
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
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
                        state.overlay = Overlay::RegistryPicker {
                            query: TextInput::default(),
                            selected: 0,
                            step: RegistryStep::PickScope {
                                tool,
                                version: chosen,
                                versions,
                            },
                        };
                    }
                    _ => {
                        if handle_text_input(&mut query, key) {
                            selected = 0;
                        }
                        state.overlay = Overlay::RegistryPicker {
                            query,
                            selected,
                            step: RegistryStep::PickVersion {
                                tool,
                                versions,
                                loading,
                            },
                        };
                    }
                }
            }
            RegistryStep::PickScope {
                tool,
                version,
                versions,
            } => match key.code {
                KeyCode::Esc => {
                    let prev_sel = versions.iter().position(|v| v == &version).unwrap_or(0);
                    state.overlay = Overlay::RegistryPicker {
                        query: TextInput::default(),
                        selected: prev_sel,
                        step: RegistryStep::PickVersion {
                            tool,
                            versions,
                            loading: false,
                        },
                    };
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('k') => {
                    selected = if selected == 0 { 1 } else { 0 };
                    state.overlay = Overlay::RegistryPicker {
                        query,
                        selected,
                        step: RegistryStep::PickScope {
                            tool,
                            version,
                            versions,
                        },
                    };
                }
                KeyCode::Char('1') | KeyCode::Char('p') => {
                    let spec = format!("{tool}@{version}");
                    let args = vec!["use".into(), spec.clone()];
                    let cmd_preview = state.format_mise_command(&args);
                    state.overlay = Overlay::Confirm {
                        title: format!("Add tool `{spec}` to project mise.toml"),
                        detail: format!("Installs and pins `{spec}` in project mise.toml."),
                        command_preview: cmd_preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("use:{spec}"),
                        },
                    };
                }
                KeyCode::Char('2') | KeyCode::Char('g') => {
                    let spec = format!("{tool}@{version}");
                    let args = vec!["use".into(), "-g".into(), spec.clone()];
                    let cmd_preview = state.format_mise_command(&args);
                    state.overlay = Overlay::Confirm {
                        title: format!("Add tool `{spec}` to global config"),
                        detail: format!("Installs and pins `{spec}` in global config."),
                        command_preview: cmd_preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("use:{spec}"),
                        },
                    };
                }
                KeyCode::Enter => {
                    let spec = format!("{tool}@{version}");
                    let (args, scope_desc) = if selected == 1 {
                        (vec!["use".into(), "-g".into(), spec.clone()], "global config")
                    } else {
                        (vec!["use".into(), spec.clone()], "project mise.toml")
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
                }
                _ => {
                    state.overlay = Overlay::RegistryPicker {
                        query,
                        selected,
                        step: RegistryStep::PickScope {
                            tool,
                            version,
                            versions,
                        },
                    };
                }
            },
        },
        Overlay::EnvSetForm {
            key: mut env_key,
            mut value,
            target_files,
            mut target_idx,
            mut target_overridden,
            mut focused_field,
            is_edit,
        } => match key.code {
            KeyCode::Esc => {}
            KeyCode::Char('t')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !target_files.is_empty() =>
            {
                target_idx = (target_idx + 1) % target_files.len();
                target_overridden = true;
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
            KeyCode::Tab | KeyCode::Down => {
                focused_field = if is_edit {
                    if focused_field == 1 { 2 } else { 1 }
                } else {
                    (focused_field + 1) % 3
                };
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
            KeyCode::BackTab | KeyCode::Up => {
                focused_field = if is_edit {
                    if focused_field == 1 { 2 } else { 1 }
                } else if focused_field == 0 {
                    2
                } else {
                    focused_field - 1
                };
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
            KeyCode::Left if focused_field == 2 && !target_files.is_empty() => {
                target_idx = if target_idx == 0 {
                    target_files.len() - 1
                } else {
                    target_idx - 1
                };
                target_overridden = true;
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
            KeyCode::Right | KeyCode::Char(' ')
                if focused_field == 2 && !target_files.is_empty() =>
            {
                target_idx = (target_idx + 1) % target_files.len();
                target_overridden = true;
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
            KeyCode::Enter => {
                let k = env_key.value.trim().to_string();
                let v = value.value.clone();
                if k.is_empty() || k.contains('=') || k.chars().any(char::is_whitespace) {
                    state.push_toast(
                        ToastLevel::Warning,
                        "Env key must be non-empty without spaces or `=`",
                    );
                    if !is_edit {
                        focused_field = 0;
                    }
                    state.overlay = Overlay::EnvSetForm {
                        key: env_key,
                        value,
                        target_files,
                        target_idx,
                        target_overridden,
                        focused_field,
                        is_edit,
                    };
                } else if !is_edit && focused_field == 0 && v.is_empty() {
                    // Advance smoothly from KEY to VALUE when value hasn't been entered yet
                    state.overlay = Overlay::EnvSetForm {
                        key: env_key,
                        value,
                        target_files,
                        target_idx,
                        target_overridden,
                        focused_field: 1,
                        is_edit,
                    };
                } else {
                    let target = target_files
                        .get(target_idx)
                        .cloned()
                        .unwrap_or_else(|| "mise.toml".to_string());
                    let mut args = vec!["set".to_string()];
                    if target != "mise.toml" {
                        args.push("--file".to_string());
                        args.push(target.clone());
                    }
                    args.push(format!("{k}={v}"));
                    let preview = state.format_mise_command_safe(&args);
                    state.overlay = Overlay::Confirm {
                        title: format!("Set `{k}` in `{target}`"),
                        detail: format!("Writes `{k}` to `{target}` via `mise set`."),
                        command_preview: preview,
                        action: ConfirmAction::MiseCommand {
                            args,
                            foreground: false,
                            reload_after: true,
                            label: format!("set:{k}"),
                        },
                    };
                }
            }
            _ => {
                match focused_field {
                    0 if !is_edit => {
                        if handle_text_input(&mut env_key, key) && !target_overridden {
                            // Auto-route sensitive keys to gitignored mise.local.toml
                            if EnvRow::is_sensitive_key(&env_key.value)
                                && let Some(local_idx) =
                                    target_files.iter().position(|f| f == "mise.local.toml")
                            {
                                target_idx = local_idx;
                            }
                        }
                    }
                    1 => {
                        handle_text_input(&mut value, key);
                    }
                    _ => {}
                }
                state.overlay = Overlay::EnvSetForm {
                    key: env_key,
                    value,
                    target_files,
                    target_idx,
                    target_overridden,
                    focused_field,
                    is_edit,
                };
            }
        },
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
                        GenerateKind::MiseGenerate { args } => {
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
                            open_template_scaffold(state, Some(&template_name), true, true);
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
            mut background,
            return_to_generate,
        } => {
            let tpl_count = state.templates.len();
            if tpl_count > 0 {
                selected_template = selected_template.min(tpl_count - 1);
            }
            match key.code {
                KeyCode::Esc => {
                    if return_to_generate {
                        let items = state.build_generate_items();
                        state.overlay = Overlay::GenerateMenu { items, selected: 0 };
                    }
                }
                KeyCode::Down | KeyCode::Tab => {
                    if tpl_count > 0 {
                        selected_template = (selected_template + 1) % tpl_count;
                    }
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
                KeyCode::Up | KeyCode::BackTab => {
                    if tpl_count > 0 {
                        selected_template = if selected_template == 0 {
                            tpl_count - 1
                        } else {
                            selected_template - 1
                        };
                    }
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if tpl_count > 0 {
                        selected_template = (selected_template + 1) % tpl_count;
                    }
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if tpl_count > 0 {
                        selected_template = if selected_template == 0 {
                            tpl_count - 1
                        } else {
                            selected_template - 1
                        };
                    }
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
                KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    background = !background;
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
                KeyCode::Enter => {
                    let Some(tpl) = state.templates.get(selected_template).cloned() else {
                        state.push_toast(ToastLevel::Warning, "No workspace templates discovered");
                        state.dirty = true;
                        return true;
                    };
                    match validate_scaffold_project_name(&state.workdir, &project_name.value) {
                        Ok(_) => {
                            let name = project_name.value.trim().to_string();
                            launch_task_execution(
                                state,
                                runner,
                                "new".to_string(),
                                vec![tpl.name, name],
                                background,
                                false,
                            );
                        }
                        Err(reason) => {
                            state.push_toast(ToastLevel::Warning, reason);
                            state.overlay = Overlay::TemplateScaffold {
                                selected_template,
                                project_name,
                                background,
                                return_to_generate,
                            };
                        }
                    }
                }
                _ => {
                    handle_text_input(&mut project_name, key);
                    state.overlay = Overlay::TemplateScaffold {
                        selected_template,
                        project_name,
                        background,
                        return_to_generate,
                    };
                }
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
            state.focus = FocusArea::Main;
            state.detail_scroll.scroll_top();
            match state.active_panel {
                Panel::Tasks => {
                    if let Some(&sv) = TaskSubView::ALL.get(idx) {
                        state.task_subview = sv;
                    }
                }
                Panel::Tools => {
                    if let Some(&sv) = ToolSubView::ALL.get(idx) {
                        state.tool_subview = sv;
                    }
                }
                Panel::Env => {
                    if let Some(&sv) = EnvSubView::ALL.get(idx) {
                        state.env_subview = sv;
                    }
                }
                Panel::Config => {
                    if let Some(&sv) = ConfigSubView::ALL.get(idx) {
                        state.config_subview = sv;
                    }
                }
                Panel::Jobs => {}
            }
            ensure_active_data_loaded(state, loader);
        }
        JumpTarget::SidebarRow { panel, row_index } => {
            let len = state.current_list_len(panel);
            if len > 0 {
                let clamped = row_index.min(len - 1);
                state.active_panel = panel;
                state.focus = if panel == Panel::Jobs {
                    FocusArea::Log
                } else {
                    FocusArea::Sidebar
                };
                state.list_states.get_mut(panel).select(Some(clamped));
                if panel == Panel::Jobs {
                    state.selected_job_id = state
                        .selected_command_log_entry()
                        .and_then(|e| e.job_id);
                } else {
                    state.detail_scroll.scroll_top();
                    state.preload_selected_content();
                    ensure_active_data_loaded(state, loader);
                }
            }
        }
    }
}

/// Move the underlying panel's list cursor while typing inside `Overlay::Filter`.
fn move_filter_selection(state: &mut AppState, panel: crate::action::Panel, delta: isize) {
    let len = state.current_list_len(panel);
    if len == 0 {
        state.list_states.get_mut(panel).select(None);
        return;
    }
    let cur = state.list_states.get(panel).selected().unwrap_or(0) as isize;
    let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
    state.list_states.get_mut(panel).select(Some(next));
    state.detail_scroll.scroll_top();
    state.preload_selected_content();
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
