use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::action::{Action, FocusArea, Panel};
use crate::app::overlay::handle_overlay_key;
use crate::app::reducer::{PanelTarget, apply_action, move_panel_selection, row_target};
use crate::app::state::{AppState, ArgsFocus, DOUBLE_CLICK_WINDOW, Overlay};
use crate::mise::loader::MiseLoader;
use crate::runner::BackgroundRunner;
use crate::ui::layout::{HitTarget, LayoutMap};

pub(super) struct ListClick {
    at: Instant,
    position: (u16, u16),
    area: FocusArea,
    target: PanelTarget,
}

/// Handle mouse click, double-click, and hover wheel scroll using `LayoutMap`.
pub fn handle_mouse(
    state: &mut AppState,
    ev: MouseEvent,
    layout: &LayoutMap,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) {
    if !matches!(state.overlay, Overlay::None) {
        state.last_click = None;
        if matches!(
            state.overlay,
            Overlay::Invalidated(_) | Overlay::InvalidatedEnv(_)
        ) {
            return;
        }
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(ov_rect) = layout.overlay_area
                    && !LayoutMap::contains(ov_rect, ev.column, ev.row)
                {
                    state.overlay = Overlay::None;
                    state.dirty = true;
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let (up, down) = match &state.overlay {
                    Overlay::TaskArgsForm { fields, focus, .. } => {
                        if fields.is_empty() || matches!(focus, ArgsFocus::History(_)) {
                            return;
                        }
                        (KeyCode::BackTab, KeyCode::Tab)
                    }
                    _ => (KeyCode::Up, KeyCode::Down),
                };
                let code = if ev.kind == MouseEventKind::ScrollDown {
                    down
                } else {
                    up
                };
                handle_overlay_key(
                    state,
                    KeyEvent::new(code, KeyModifiers::NONE),
                    layout,
                    loader,
                    runner,
                );
            }
            _ => {}
        }
        return;
    }

    match ev.kind {
        MouseEventKind::ScrollDown => {
            handle_wheel(state, ev.column, ev.row, 3, layout, loader, runner);
        }
        MouseEventKind::ScrollUp => {
            handle_wheel(state, ev.column, ev.row, -3, layout, loader, runner);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            handle_left_click(state, ev.column, ev.row, layout, loader, runner);
        }
        _ => {}
    }
}

fn handle_wheel(
    state: &mut AppState,
    col: u16,
    row: u16,
    delta: isize,
    layout: &LayoutMap,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) {
    let target = layout.hovered_focus(col, row).unwrap_or(state.focus);
    match target {
        FocusArea::Main => {
            state.detail_scroll.scroll_by(delta);
            state.dirty = true;
        }
        FocusArea::Log => {
            move_panel_selection(state, Panel::Jobs, delta.signum(), loader);
            state.dirty = true;
        }
        FocusArea::Sidebar => {
            // Find which sidebar panel is hovered
            let hovered_panel = layout
                .sidebar_panels
                .iter()
                .find(|(_, outer, _)| LayoutMap::contains(*outer, col, row))
                .map(|(p, _, _)| *p)
                .unwrap_or(state.active_panel);
            if hovered_panel != state.active_panel {
                apply_action(state, Action::FocusPanel(hovered_panel), loader, runner);
            }
            move_panel_selection(state, hovered_panel, delta.signum(), loader);
            state.dirty = true;
        }
    }
}

fn handle_left_click(
    state: &mut AppState,
    col: u16,
    row: u16,
    layout: &LayoutMap,
    loader: &MiseLoader,
    runner: &BackgroundRunner,
) {
    let previous = state.last_click.take();
    let matching_row_target =
        |state: &AppState, panel: Panel, index: usize| -> Option<PanelTarget> {
            let target = row_target(state, panel, index)?;
            let drawn = layout.drawn_row_target(col, row)?;
            (*drawn == target).then_some(target)
        };
    let double_click = |state: &mut AppState, target: PanelTarget| {
        let now = Instant::now();
        let matched = previous.is_some_and(|click| {
            click.position == (col, row)
                && click.area == state.focus
                && click.target == target
                && now.saturating_duration_since(click.at) <= DOUBLE_CLICK_WINDOW
        });
        state.last_click = Some(ListClick {
            at: now,
            position: (col, row),
            area: state.focus,
            target,
        });
        matched
    };

    let list_offset = layout
        .sidebar_panels
        .iter()
        .find(|(_, _, inner)| LayoutMap::contains(*inner, col, row))
        .map_or(0, |(panel, _, _)| state.list_states.get(*panel).offset());

    let Some(hit) = layout.hit_test(col, row, list_offset) else {
        return;
    };

    match hit {
        HitTarget::Overlay => {}
        HitTarget::HeaderProfile => {
            apply_action(state, Action::OpenProfileSwitcher, loader, runner);
        }
        HitTarget::HeaderPanel(panel) => {
            apply_action(state, Action::FocusPanel(panel), loader, runner);
        }
        HitTarget::MainSubTab(idx) => {
            apply_action(state, Action::SelectSubView(idx), loader, runner);
        }
        HitTarget::MainBody => {
            state.focus = FocusArea::Main;
            state.dirty = true;
        }
        HitTarget::SidebarPanel { panel, row_index } => {
            if let Some(idx) = row_index {
                let Some(target) = matching_row_target(state, panel, idx) else {
                    return;
                };
                if state.active_panel != panel || state.focus != FocusArea::Sidebar {
                    apply_action(state, Action::FocusPanel(panel), loader, runner);
                }
                state.focus = FocusArea::Sidebar;
                state.list_states.get_mut(panel).select(Some(idx));
                if panel == Panel::Jobs {
                    state.selected_job_id = state
                        .selected_command_log_entry()
                        .and_then(|entry| entry.job_id);
                }
                state.detail_scroll.scroll_top();
                state.preload_selected_content();
                crate::app::reducer::ensure_active_data_loaded(state, loader);
                if double_click(state, target) {
                    let dbl_action = match panel {
                        Panel::Tasks => Action::TaskRunBackground,
                        Panel::Tools => Action::ToolUpgradeSelected,
                        Panel::Env => Action::EnvToggleReveal,
                        Panel::Config => Action::ConfigEditSelected,
                        Panel::Jobs => Action::JobInspect,
                    };
                    apply_action(state, dbl_action, loader, runner);
                }
            } else if state.active_panel != panel || state.focus != FocusArea::Sidebar {
                apply_action(state, Action::FocusPanel(panel), loader, runner);
            }
            state.dirty = true;
        }
        HitTarget::LogDrawer { row_index } => {
            if let Some(idx) = row_index {
                let offset = state.list_states.jobs.offset();
                let target_idx = offset + idx;
                let Some(target) = matching_row_target(state, Panel::Jobs, target_idx) else {
                    return;
                };
                state.focus = FocusArea::Log;
                state.list_states.jobs.select(Some(target_idx));
                if let Some(entry) = state.selected_command_log_entry() {
                    state.selected_job_id = entry.job_id;
                }
                if double_click(state, target) {
                    apply_action(state, Action::JobInspect, loader, runner);
                }
            } else {
                state.focus = FocusArea::Log;
            }
            state.dirty = true;
        }
    }
}
