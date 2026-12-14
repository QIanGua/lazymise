use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};
use unicode_width::UnicodeWidthStr;

use crate::action::{Domain, Panel};
use crate::app::keymap::{KeyScope, help_entries, palette_items};
use crate::app::overlay::{compute_jump_hints, filtered_profile_candidates};
use crate::app::state::{
    AppState, ArgField, ArgFieldKind, ArgsFocus, ConfirmAction, EnvFormFocus, EnvFormMode,
    GenerateItem, GenerateKind, InstallScope, MenuItem, Overlay, RegistryStep, StatsScope,
    TextInput,
};
use crate::model::fuzzy::fuzzy_match;
use crate::stats::{CounterEntry, ScopeStats, ascii_bar};
use crate::ui::layout::LayoutMap;
use crate::ui::theme::{self, glyphs};
use crate::ui::widgets::{
    highlighted_truncated_spans, pad_display_width, render_scrollbar, shorten_path,
    text_input_spans, truncate_display,
};

/// Render the active modal overlay (if any) with Clear background, adaptive sizing, and LayoutMap registration.
pub fn render(frame: &mut Frame, state: &AppState, layout_map: &mut LayoutMap) {
    match &state.overlay {
        Overlay::None => {}
        Overlay::JumpHints { prefix } => {
            render_jump_hints(frame, state, *prefix, layout_map);
        }
        Overlay::UsageStats { scope, scroll } => {
            render_usage_stats_modal(frame, state, *scope, *scroll, layout_map);
        }
        Overlay::Help { query, selected } => {
            render_help_modal(frame, state, query, *selected, layout_map);
        }
        Overlay::Filter { panel, input } => {
            render_filter_bar(frame, state, *panel, input, layout_map);
        }
        Overlay::ContextMenu {
            title,
            items,
            selected,
        } => {
            render_context_menu(frame, title, items, *selected, layout_map);
        }
        Overlay::CommandPalette { query, selected } => {
            render_command_palette(frame, state, query, *selected, layout_map);
        }
        Overlay::ProfileSwitcher {
            candidates,
            input,
            selected,
        } => {
            render_profile_switcher(frame, state, candidates, input, *selected, layout_map);
        }
        Overlay::Confirm {
            title,
            detail,
            command_preview,
            action,
        } => {
            render_confirm_modal(frame, title, detail, command_preview, action, layout_map);
        }
        Overlay::TaskArgsForm {
            task_name,
            background,
            force,
            fields,
            extra_args,
            recent_args,
            focus,
        } => {
            render_task_args_form(
                frame,
                state,
                task_name,
                *background,
                *force,
                fields,
                extra_args,
                recent_args,
                *focus,
                layout_map,
            );
        }
        Overlay::RegistryPicker { step } => {
            render_registry_picker(frame, state, step, layout_map);
        }
        Overlay::EnvSetForm {
            mode,
            value,
            sensitive_value,
            target_files,
            target_idx,
            focus,
            ..
        } => {
            render_env_set_form(
                frame,
                state,
                mode,
                value,
                *sensitive_value,
                target_files,
                *target_idx,
                *focus,
                layout_map,
            );
        }
        Overlay::GenerateMenu { items, selected } => {
            render_generate_menu(frame, state, items, *selected, layout_map);
        }
        Overlay::TemplateScaffold { .. } => {
            render_template_scaffold(frame, state, layout_map);
        }
    }
}

/// Compute a centered modal rect clamped cleanly inside `area` (never overflows even at 40x10).
fn centered_rect(area: Rect, preferred_w: u16, preferred_h: u16) -> Rect {
    let max_w = area.width.saturating_sub(2).max(1);
    let max_h = area.height.saturating_sub(2).max(1);
    let w = preferred_w.min(max_w);
    let h = preferred_h.min(max_h);
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    Rect::new(x, y, w, h)
}

fn modal_block(title: &str, footer: &str, border_style: ratatui::style::Style) -> Block<'static> {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title_top(Line::from(vec![
            Span::styled(" ", theme::muted()),
            Span::styled(title.to_string(), theme::label()),
            Span::styled(" ", theme::muted()),
        ]));
    if !footer.is_empty() {
        block = block.title_bottom(
            Line::from(vec![
                Span::styled(" ", theme::muted()),
                Span::styled(footer.to_string(), theme::muted()),
                Span::styled(" ", theme::muted()),
            ])
            .centered(),
        );
    }
    block
}

fn scope_badge(scope: KeyScope) -> (&'static str, ratatui::style::Style) {
    match scope {
        KeyScope::Global => ("GLOBAL", theme::accent()),
        KeyScope::Panel(Panel::Tasks) => ("TASKS ", theme::success()),
        KeyScope::Panel(Panel::Tools) => ("TOOLS ", theme::warning()),
        KeyScope::Panel(Panel::Env) => ("ENV   ", theme::purple()),
        KeyScope::Panel(Panel::Config) => ("CONFIG", theme::accent()),
        KeyScope::Panel(Panel::Jobs) => ("JOBS  ", theme::muted()),
    }
}

fn render_jump_hints(
    frame: &mut Frame,
    state: &AppState,
    prefix: Option<char>,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let hints = compute_jump_hints(state, layout_map);
    let badge_style = theme::jump_hint();

    for hint in hints {
        if !hint.visible
            || !hint.matches_prefix(prefix)
            || hint.row >= area.y.saturating_add(area.height)
        {
            continue;
        }
        let max_x = area.x.saturating_add(area.width);
        if hint.col >= max_x {
            continue;
        }
        let avail_w = max_x.saturating_sub(hint.col);

        // Compact non-overlapping badges:
        // - Sidebar rows: 2 cells (`g ` or `mg`), fitting inside the 2-cell status-glyph column without eating names!
        // - Panels (`[2]`): `[2]` overlaid cleanly on `[2]` (no double brackets)
        // - Sub-views / Env: `[a]` or `a`
        let text = match (prefix, hint.second, hint.target) {
            (Some(_), Some(q), _) => format!("{q} "),
            (None, Some(q), _) => format!("{}{q}", hint.first),
            (None, None, crate::app::state::JumpTarget::ListRow { .. }) => {
                format!("{} ", hint.first)
            }
            (None, None, _) if avail_w >= 3 => format!("[{}]", hint.first),
            (None, None, _) => hint.first.to_string(),
            (Some(_), None, _) => continue,
        };
        let w = (text.len() as u16).min(avail_w);
        let badge_rect = Rect::new(hint.col, hint.row, w, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, badge_style))),
            badge_rect,
        );
    }

    // Render a crisp Jump Mode status banner over the footer bar
    let banner_rect = if layout_map.footer.width > 0 && layout_map.footer.height > 0 {
        layout_map.footer
    } else {
        Rect::new(
            area.x,
            area.y.saturating_add(area.height.saturating_sub(1)),
            area.width,
            1,
        )
    };
    layout_map.overlay_area = Some(banner_rect);
    frame.render_widget(Clear, banner_rect);

    let line = if let Some(p) = prefix {
        Line::from(vec![
            Span::styled(format!(" ; JUMP [{p}_] "), badge_style),
            Span::styled(" press 2nd letter to jump  ", theme::primary()),
            Span::styled("Bksp", theme::label()),
            Span::styled(":back  ", theme::muted()),
            Span::styled("Esc", theme::label()),
            Span::styled(":cancel", theme::muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled(" ; JUMP ", badge_style),
            Span::styled(" ", theme::muted()),
            Span::styled("asdf", theme::label()),
            Span::styled(":sub-view  ", theme::muted()),
            Span::styled("1-5", theme::label()),
            Span::styled(":panel  ", theme::muted()),
            Span::styled("e", theme::label()),
            Span::styled(":env  ", theme::muted()),
            Span::styled("labels", theme::label()),
            Span::styled(":row (1–2 keys)  ", theme::muted()),
            Span::styled("Esc", theme::label()),
            Span::styled(":cancel", theme::muted()),
        ])
    };
    frame.render_widget(Paragraph::new(line).style(theme::surface_bg()), banner_rect);
}

fn render_usage_stats_modal(
    frame: &mut Frame,
    state: &AppState,
    scope: StatsScope,
    scroll: u16,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let modal = centered_rect(area, 88, 26);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let store = state.stats.effective_store();
    let proj_key = state.stats.project_key();
    let proj_events = store
        .projects
        .get(proj_key)
        .map(|s| s.total_events)
        .unwrap_or(0);

    let block = modal_block(
        "Usage Frequency Stats (`lazymise stats`)",
        state
            .stats
            .persistence_warning()
            .unwrap_or("Tab/1-3: scope  j/k: scroll  c: reset scope  Esc: close"),
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 4 || inner.width < 16 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let tab_style = |active: bool| {
        if active {
            theme::label().add_modifier(Modifier::REVERSED)
        } else {
            theme::muted()
        }
    };
    let tabs_line = Line::from(vec![
        Span::styled(
            format!(" [1] Global ({}) ", store.global.total_events),
            tab_style(scope == StatsScope::Global),
        ),
        Span::styled(" │ ", theme::subtle()),
        Span::styled(
            format!(" [2] This Project ({proj_events}) "),
            tab_style(scope == StatsScope::CurrentProject),
        ),
        Span::styled(" │ ", theme::subtle()),
        Span::styled(
            format!(" [3] Projects ({}) ", store.projects.len()),
            tab_style(scope == StatsScope::Projects),
        ),
    ]);
    frame.render_widget(Paragraph::new(tabs_line), chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(chunks[1].width as usize),
            theme::subtle(),
        ))),
        chunks[1],
    );

    let body = chunks[2];
    let max_w = body.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    match scope {
        StatsScope::Global => {
            if store.global.total_events == 0 {
                lines.push(Line::from(Span::styled(
                    "  No usage events recorded yet. Interact with lazymise to see top mise features.",
                    theme::muted(),
                )));
            } else {
                append_stats_scope_lines(&mut lines, &store.global, max_w, 8);
            }
        }
        StatsScope::CurrentProject => {
            lines.push(Line::from(vec![
                Span::styled("  Project: ", theme::muted()),
                Span::styled(
                    shorten_path(proj_key, max_w.saturating_sub(11)),
                    theme::accent().add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::from(""));
            if let Some(proj_stats) = store.projects.get(proj_key) {
                append_stats_scope_lines(&mut lines, proj_stats, max_w, 8);
            } else {
                lines.push(Line::from(Span::styled(
                    "  No usage events recorded for this project yet.",
                    theme::muted(),
                )));
            }
        }
        StatsScope::Projects => {
            let ranked = store.sorted_projects(20);
            if ranked.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No per-project stats recorded yet.",
                    theme::muted(),
                )));
            } else {
                let max_ev = ranked
                    .first()
                    .map(|(_, s)| s.total_events)
                    .unwrap_or(1)
                    .max(1);
                lines.push(Line::from(Span::styled(
                    "  PROJECTS BY ACTIVITY",
                    theme::label(),
                )));
                for (proj, stats) in ranked {
                    let bar = ascii_bar(stats.total_events, max_ev, 10);
                    let is_cur = proj == proj_key;
                    let top_feats: Vec<String> = stats
                        .top_mise_features(3)
                        .into_iter()
                        .map(|(k, v)| format!("{k}({})", v.count))
                        .collect();
                    let feat_str = if top_feats.is_empty() {
                        String::new()
                    } else {
                        format!("  {}", top_feats.join(", "))
                    };
                    let path_budget = max_w.saturating_sub(22 + feat_str.len().min(28)).max(12);
                    lines.push(Line::from(vec![
                        Span::styled(if is_cur { "▸ " } else { "  " }, theme::label()),
                        Span::styled(bar, theme::accent()),
                        Span::styled(format!(" {:>4}  ", stats.total_events), theme::warning()),
                        Span::styled(
                            shorten_path(&proj, path_budget),
                            if is_cur {
                                theme::primary().add_modifier(Modifier::BOLD)
                            } else {
                                theme::primary()
                            },
                        ),
                        Span::styled(truncate_display(&feat_str, 28), theme::muted()),
                    ]));
                }
            }
        }
    }

    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(body.height as usize) as u16;
    layout_map.usage_max_scroll = max_scroll;
    let clamped_scroll = scroll.min(max_scroll);
    frame.render_widget(Paragraph::new(lines).scroll((clamped_scroll, 0)), body);
    render_scrollbar(
        frame,
        modal,
        total_lines,
        body.height as usize,
        clamped_scroll as usize,
        true,
    );
}

fn append_stats_scope_lines(
    lines: &mut Vec<Line<'static>>,
    scope: &ScopeStats,
    max_w: usize,
    limit: usize,
) {
    append_stats_section_lines(
        lines,
        "TOP MISE FEATURES",
        &scope.top_mise_features(limit),
        scope.mise_total(),
        max_w,
    );
    lines.push(Line::from(""));
    append_stats_section_lines(
        lines,
        "TOP TASKS",
        &scope.top_tasks(limit),
        scope.tasks_total(),
        max_w,
    );
    lines.push(Line::from(""));
    append_stats_section_lines(
        lines,
        "TOP UI WORKFLOWS",
        &scope.top_ui_actions(limit),
        scope.ui_total(),
        max_w,
    );
}

fn append_stats_section_lines(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    rows: &[(String, CounterEntry)],
    total: u64,
    max_w: usize,
) {
    lines.push(Line::from(vec![
        Span::styled(format!("  {title} "), theme::label()),
        Span::styled(format!("(total: {total})"), theme::muted()),
    ]));
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("    (none yet)", theme::muted())));
        return;
    }
    let max_count = rows.first().map(|(_, e)| e.count).unwrap_or(1).max(1);
    let name_w = max_w.saturating_sub(36).clamp(12, 26);
    let bar_w = max_w.saturating_sub(name_w + 18).clamp(8, 18);
    for (name, entry) in rows {
        let bar = ascii_bar(entry.count, max_count, bar_w);
        let pct = if total > 0 {
            (entry.count as f64 * 100.0) / (total as f64)
        } else {
            0.0
        };
        lines.push(Line::from(vec![
            Span::raw("    "),
            Span::styled(pad_display_width(name, name_w), theme::primary()),
            Span::raw(" "),
            Span::styled(bar, theme::accent()),
            Span::styled(format!(" {:>4}", entry.count), theme::warning()),
            Span::styled(format!(" ({:>4.1}%)", pct), theme::muted()),
        ]));
    }
}

fn render_help_modal(
    frame: &mut Frame,
    state: &AppState,
    query: &TextInput,
    selected: usize,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let modal = centered_rect(area, 86, 26);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    // Uses the exact same `help_entries` order as `app/overlay.rs` for 100% index alignment.
    let entries = help_entries(state, &query.value);
    let block = modal_block(
        &format!("? Keybindings Help ({} shown)", entries.len()),
        "Enter: run selected  ↑/↓: move  PgUp/PgDn: page  type: search  Esc: close",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let mut search_spans = vec![Span::styled("Search: ", theme::label())];
    search_spans.extend(text_input_spans(
        query,
        "type to fuzzy-filter keybindings…",
        true,
        chunks[0].width.saturating_sub(9) as usize,
    ));
    frame.render_widget(Paragraph::new(Line::from(search_spans)), chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(chunks[1].width as usize),
            theme::subtle(),
        ))),
        chunks[1],
    );

    let list_area = chunks[2];
    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No keybindings match your query.",
                theme::muted(),
            ))),
            list_area,
        );
        return;
    }

    let needle = query.value.trim();
    let desc_budget = (list_area.width as usize).saturating_sub(32).max(8);
    let items: Vec<ListItem<'static>> = entries
        .iter()
        .map(|b| {
            let (slabel, sstyle) = scope_badge(b.scope);
            let desc_indices = if needle.is_empty() {
                Vec::new()
            } else {
                fuzzy_match(needle, b.description)
                    .map(|m| m.matched_indices)
                    .unwrap_or_default()
            };
            let mut spans = vec![
                Span::styled(format!("[{slabel}] "), sstyle),
                Span::styled(format!(" {:<8} ", b.key_display), theme::key_cap()),
                Span::styled(
                    format!(" {} ", pad_display_width(b.label, 9)),
                    theme::primary(),
                ),
            ];
            spans.extend(highlighted_truncated_spans(
                b.description,
                &desc_indices,
                theme::muted(),
                desc_budget,
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let total = items.len();
    let clamped_sel = selected.min(total.saturating_sub(1));
    let mut ls = ListState::default();
    ls.select(Some(clamped_sel));
    frame.render_stateful_widget(
        List::new(items).highlight_style(theme::selected(true)),
        list_area,
        &mut ls,
    );
    render_scrollbar(
        frame,
        modal,
        total,
        list_area.height as usize,
        ls.offset(),
        true,
    );
}

fn render_filter_bar(
    frame: &mut Frame,
    state: &AppState,
    panel: Panel,
    input: &TextInput,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let bar_h: u16 = if area.height >= 12 { 3 } else { 1 };
    let y = if bar_h == 3 {
        area.y.saturating_add(area.height.saturating_sub(4))
    } else {
        area.y.saturating_add(area.height.saturating_sub(1))
    };
    let bar_w = area.width.saturating_sub(2).max(1);
    let rect = Rect::new(area.x.saturating_add(1), y, bar_w, bar_h);
    layout_map.overlay_area = Some(rect);
    frame.render_widget(Clear, rect);

    let count = state.current_list_len(panel);
    let prefix = format!("/ [{}] ", panel.short_title());
    let suffix = format!("  ({count} items • ↑/↓: move  Enter: apply  Esc: clear)");
    let budget = (rect.width as usize)
        .saturating_sub(UnicodeWidthStr::width(prefix.as_str()) + 4)
        .max(6);

    let mut spans = vec![Span::styled(prefix, theme::label())];
    spans.extend(text_input_spans(input, "fuzzy filter…", true, budget));
    if rect.width >= 60 {
        spans.push(Span::styled(suffix, theme::muted()));
    }

    if bar_h == 3 {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme::border(true))
            .title_top(Line::from(vec![Span::styled(
                " Fuzzy Filter ",
                theme::label(),
            )]));
        frame.render_widget(Paragraph::new(Line::from(spans)).block(block), rect);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(theme::surface_bg()),
            rect,
        );
    }
}

fn render_context_menu(
    frame: &mut Frame,
    title: &str,
    items: &[MenuItem],
    selected: usize,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let desired_h = (items.len() as u16 + 6).clamp(8, 22);
    let modal = centered_rect(area, 76, desired_h);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let block = modal_block(
        title,
        "Enter / key: run  j/k: move  Esc: close",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let has_preview = inner.height >= 4;
    let (list_area, preview_area) = if has_preview {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(inner);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(chunks[1].width as usize),
                theme::subtle(),
            ))),
            chunks[1],
        );
        (chunks[0], Some(chunks[2]))
    } else {
        (inner, None)
    };

    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No context actions available for current selection.",
                theme::muted(),
            ))),
            list_area,
        );
        return;
    }

    let desc_budget = (list_area.width as usize).saturating_sub(34).max(8);
    let rows: Vec<ListItem<'static>> = items
        .iter()
        .map(|item| {
            let key_pill = if item.key_hint.is_empty() {
                "  ·  ".to_string()
            } else {
                format!(" {:<5} ", item.key_hint)
            };
            ListItem::new(Line::from(vec![
                Span::styled(key_pill, theme::key_cap()),
                Span::styled(" ", theme::muted()),
                Span::styled(
                    format!("{} ", pad_display_width(&item.label, 24)),
                    theme::primary().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate_display(&item.description, desc_budget),
                    theme::muted(),
                ),
            ]))
        })
        .collect();

    let clamped = selected.min(items.len().saturating_sub(1));
    let mut ls = ListState::default();
    ls.select(Some(clamped));
    frame.render_stateful_widget(
        List::new(rows).highlight_style(theme::selected(true)),
        list_area,
        &mut ls,
    );

    if let Some(pa) = preview_area {
        let preview = items
            .get(clamped)
            .and_then(|i| i.command_preview.as_deref())
            .unwrap_or("(in-app action)");
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("$ ", theme::accent()),
                Span::styled(
                    truncate_display(preview, pa.width.saturating_sub(3) as usize),
                    theme::warning(),
                ),
            ])),
            pa,
        );
    }
}

fn render_command_palette(
    frame: &mut Frame,
    state: &AppState,
    query: &TextInput,
    selected: usize,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let modal = centered_rect(area, 82, 24);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    // Uses the exact same `palette_items` order as `app/overlay.rs` for 100% index alignment.
    let items_data = palette_items(state, &query.value);
    let block = modal_block(
        &format!(": Command Palette ({})", items_data.len()),
        "Enter: execute  ↑/↓ or Ctrl-n/p: move  Esc: close",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let has_preview = inner.height >= 6;
    let chunks = if has_preview {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(inner)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner)
    };

    let mut prompt_spans = vec![Span::styled(": ", theme::label())];
    prompt_spans.extend(text_input_spans(
        query,
        "type any action, panel, or mise command…",
        true,
        chunks[0].width.saturating_sub(3) as usize,
    ));
    frame.render_widget(Paragraph::new(Line::from(prompt_spans)), chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(chunks[1].width as usize),
            theme::subtle(),
        ))),
        chunks[1],
    );

    let list_area = chunks[2];
    if items_data.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No commands matched.",
                theme::muted(),
            ))),
            list_area,
        );
        return;
    }

    let needle = query.value.trim();
    let desc_budget = (list_area.width as usize).saturating_sub(36).max(8);
    let rows: Vec<ListItem<'static>> = items_data
        .iter()
        .map(|item| {
            let label_indices = if needle.is_empty() {
                Vec::new()
            } else {
                fuzzy_match(needle, &item.label)
                    .map(|m| m.matched_indices)
                    .unwrap_or_default()
            };
            let key_tag = if item.key_hint.is_empty() {
                "  ·  ".to_string()
            } else {
                format!(" {:<6} ", item.key_hint)
            };
            let mut spans = vec![Span::styled(key_tag, theme::key_cap()), Span::raw(" ")];
            spans.extend(highlighted_truncated_spans(
                &item.label,
                &label_indices,
                theme::primary().add_modifier(Modifier::BOLD),
                24,
            ));
            let label_w = UnicodeWidthStr::width(truncate_display(&item.label, 24).as_str());
            if label_w < 24 {
                spans.push(Span::raw(" ".repeat(24 - label_w)));
            }
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                truncate_display(&item.description, desc_budget),
                theme::muted(),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let total = rows.len();
    let clamped = selected.min(total.saturating_sub(1));
    let mut ls = ListState::default();
    ls.select(Some(clamped));
    frame.render_stateful_widget(
        List::new(rows).highlight_style(theme::selected(true)),
        list_area,
        &mut ls,
    );
    render_scrollbar(
        frame,
        modal,
        total,
        list_area.height as usize,
        ls.offset(),
        true,
    );

    if has_preview {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(chunks[3].width as usize),
                theme::subtle(),
            ))),
            chunks[3],
        );
        let preview = items_data
            .get(clamped)
            .and_then(|i| i.command_preview.as_deref())
            .unwrap_or("(in-app action)");
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("$ ", theme::accent()),
                Span::styled(
                    truncate_display(preview, chunks[4].width.saturating_sub(3) as usize),
                    theme::warning(),
                ),
            ])),
            chunks[4],
        );
    }
}

fn render_profile_switcher(
    frame: &mut Frame,
    state: &AppState,
    candidates: &[String],
    input: &TextInput,
    selected: usize,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let modal = centered_rect(area, 64, 16);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let current = state.profile.as_deref().unwrap_or("default");
    let block = modal_block(
        &format!("E Switch MISE_ENV Profile (current: {current})"),
        "↑/↓: pick  type: filter/custom  Enter: apply  Esc: cancel",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let mut in_spans = vec![Span::styled(
        "MISE_ENV=",
        theme::warning().add_modifier(Modifier::BOLD),
    )];
    in_spans.extend(text_input_spans(
        input,
        "type to filter profiles or enter custom…",
        true,
        chunks[0].width.saturating_sub(10) as usize,
    ));
    frame.render_widget(Paragraph::new(Line::from(in_spans)), chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(chunks[1].width as usize),
            theme::subtle(),
        ))),
        chunks[1],
    );

    // Filter `candidates` in exact order used by `app/overlay.rs`.
    let filtered = filtered_profile_candidates(candidates, &input.value);
    let name_budget = (chunks[2].width as usize).saturating_sub(14).max(8);
    let items: Vec<ListItem<'static>> = filtered
        .iter()
        .map(|(cand, indices)| {
            let is_cur = (cand == "default" && state.profile.is_none())
                || state.profile.as_deref() == Some(cand.as_str());
            let marker = if is_cur { glyphs::OK } else { " " };
            let mut spans = vec![Span::styled(format!(" {marker} "), theme::success())];
            spans.extend(highlighted_truncated_spans(
                cand,
                indices,
                theme::primary().add_modifier(Modifier::BOLD),
                name_budget,
            ));
            let name_w = UnicodeWidthStr::width(truncate_display(cand, name_budget).as_str());
            if name_w < name_budget {
                spans.push(Span::raw(" ".repeat(name_budget - name_w)));
            }
            if is_cur {
                spans.push(Span::styled("  (active)", theme::success()));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    if items.is_empty() {
        let trimmed = input.value.trim();
        let msg = if trimmed.is_empty() {
            "Type a profile name and press Enter.".to_string()
        } else {
            format!("  Press Enter to apply custom profile `{trimmed}`.")
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, theme::accent()))),
            chunks[2],
        );
        return;
    }

    let clamped = selected.min(items.len().saturating_sub(1));
    let mut ls = ListState::default();
    ls.select(Some(clamped));
    frame.render_stateful_widget(
        List::new(items).highlight_style(theme::selected(true)),
        chunks[2],
        &mut ls,
    );
}

fn render_confirm_modal(
    frame: &mut Frame,
    title: &str,
    detail: &str,
    command_preview: &str,
    action: &ConfirmAction,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let is_destructive = matches!(action, ConfirmAction::QuitWithRunningJobs)
        || command_preview.contains("prune")
        || command_preview.contains("uninstall")
        || command_preview.contains("unuse")
        || command_preview.contains("unset")
        || command_preview.contains("untrust");

    let (border_style, modal_title) = if is_destructive {
        (
            theme::danger(),
            format!("{} DANGER — {title}", glyphs::WARN),
        )
    } else {
        (theme::warning(), format!("Confirm — {title}"))
    };

    let width = detail
        .width()
        .max(command_preview.width() + 3)
        .saturating_add(2)
        .clamp(74, u16::MAX as usize) as u16;
    let available = centered_rect(area, width, area.height);
    let inner_width = usize::from(available.width.saturating_sub(2));
    let mut lines = Vec::new();
    let mut wrap = |text: &str, style| {
        let mut line = String::new();
        let mut used = 0;
        for ch in text.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch == '\n' || used + w > inner_width {
                lines.push(Line::styled(std::mem::take(&mut line), style));
                used = 0;
            }
            if ch != '\n' {
                line.push(ch);
                used += w;
            }
        }
        lines.push(Line::styled(line, style));
    };
    wrap(detail, theme::primary());
    if !command_preview.is_empty() {
        wrap("", theme::muted());
        wrap(
            "Exact command to execute:",
            theme::muted().add_modifier(Modifier::BOLD),
        );
        wrap(
            &format!(" $ {command_preview}"),
            theme::warning().add_modifier(Modifier::BOLD),
        );
    }
    let visible = lines.len() + 2 <= usize::from(available.height)
        && lines.iter().all(|line| line.width() <= inner_width);
    let modal = centered_rect(
        area,
        width,
        (lines.len().saturating_add(2)).clamp(12, u16::MAX as usize) as u16,
    );
    layout_map.overlay_area = Some(modal);
    layout_map.confirmation_visible = visible;
    frame.render_widget(Clear, modal);
    let footer = if visible {
        "[Enter / y] Confirm   [Esc / n] Cancel"
    } else {
        "[Esc / n] Cancel"
    };
    let block = modal_block(&modal_title, footer, border_style);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if visible {
        frame.render_widget(Paragraph::new(lines), inner);
    } else {
        frame.render_widget(
            Paragraph::new("Enlarge terminal to confirm")
                .style(theme::warning())
                .wrap(Wrap { trim: true }),
            inner,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_task_args_form(
    frame: &mut Frame,
    state: &AppState,
    task_name: &str,
    background: bool,
    force: bool,
    fields: &[ArgField],
    extra_args: &TextInput,
    recent_args: &[String],
    focus: ArgsFocus,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let definition = state
        .domain_states
        .get_target(Domain::TaskInfo, Some(task_name));
    let preview = focus
        .build_args(fields, &extra_args.value, definition)
        .and_then(|args| {
            if state.current_task(task_name).is_none() {
                Err((focus, "Waiting for current task list".into()))
            } else {
                Ok(state.format_mise_command(&state.task_display_args(task_name, &args, force)))
            }
        });
    let fields = focus.active_fields(fields, &extra_args.value);
    let desired_h = (fields.len() as u16 * 2 + 13).clamp(13, 26);
    let modal = centered_rect(area, 80, desired_h);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let tty = state.task_requires_tty(task_name);
    let mode_tag = if background && !tty { "BG" } else { "FG" };
    let force_tag = if force { " --force" } else { "" };
    let mode_hint = if tty { "TTY required" } else { "Ctrl-b: bg/fg" };
    let controls = if recent_args.is_empty() {
        "Space/←→: toggle"
    } else {
        "↑/↓: history"
    };
    let footer = format!("Tab: fields  {controls}  {mode_hint}  Ctrl-f: force  Enter: run");
    let block = modal_block(
        &format!("Run Task `{task_name}` [{mode_tag}{force_tag}]"),
        &footer,
        theme::border(true),
    );
    let mut inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    if let Err((_, err)) = &preview {
        frame.render_widget(
            Line::styled(truncate_display(err, inner.width as usize), theme::danger()),
            Rect { height: 1, ..inner },
        );
        inner.y += 1;
        inner.height -= 1;
    }
    let mut lines = Vec::new();
    if let Some(err) = state
        .domain_states
        .get_target(Domain::TaskHistory, Some(task_name))
        .error()
    {
        lines.push(Line::styled(
            format!("History failed: {err}"),
            theme::danger(),
        ));
    }
    let task_desc = state
        .task_info_cache
        .get(task_name)
        .or_else(|| state.tasks.iter().find(|t| t.name == task_name))
        .map(|t| t.description.trim())
        .filter(|d| !d.is_empty());
    if let Some(desc) = task_desc {
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                truncate_display(desc, inner.width.saturating_sub(3) as usize)
            ),
            theme::muted(),
        )));
        lines.push(Line::from(""));
    }
    let val_budget = (inner.width as usize).saturating_sub(24).max(8);

    let focused_line = lines.len()
        + match focus {
            ArgsFocus::Field(idx) => idx.min(fields.len()),
            _ => fields.len(),
        };
    for (idx, field) in fields.iter().enumerate() {
        let is_focused = focus == ArgsFocus::Field(idx);
        let req = if field.required { "*" } else { " " };
        let label = field.flag.as_deref().unwrap_or(&field.name);
        let mut row_spans = vec![
            Span::styled(
                if is_focused { "▸ " } else { "  " },
                if is_focused {
                    theme::label()
                } else {
                    theme::muted()
                },
            ),
            Span::styled(
                format!("{}{:<16} ", req, truncate_display(label, 16)),
                if field.required {
                    theme::warning().add_modifier(Modifier::BOLD)
                } else {
                    theme::accent()
                },
            ),
        ];
        let sensitive = state.sensitive_arg_key(&field.name)
            || field.flag.as_ref().is_some_and(|flag| {
                state.sensitive_task_args(task_name, std::slice::from_ref(flag))
            });
        match &field.kind {
            ArgFieldKind::Choice {
                selected: Some(_), ..
            } if sensitive => row_spans.push(Span::styled("••••••••", theme::warning())),
            ArgFieldKind::Text if sensitive && !field.input.value.is_empty() => {
                row_spans.push(Span::styled("[••••••••]", theme::warning()))
            }
            ArgFieldKind::Bool {
                enabled,
                default_on,
                negate,
            } => {
                let (box_str, box_style) = if *enabled {
                    ("[✓] enabled", theme::success().add_modifier(Modifier::BOLD))
                } else {
                    ("[ ] off", theme::muted())
                };
                row_spans.push(Span::styled(
                    box_str,
                    if is_focused {
                        box_style.add_modifier(Modifier::UNDERLINED)
                    } else {
                        box_style
                    },
                ));
                if *default_on && negate.is_none() {
                    row_spans.push(Span::styled("  (fixed)", theme::muted()));
                } else if is_focused {
                    row_spans.push(Span::styled("  (Space to toggle)", theme::muted()));
                }
            }
            ArgFieldKind::Choice { choices, selected } => {
                let cur = selected
                    .and_then(|i| choices.get(i))
                    .map(String::as_str)
                    .unwrap_or("(none)");
                row_spans.push(Span::styled(
                    format!("◀ {cur} ▶"),
                    if is_focused {
                        theme::warning().add_modifier(Modifier::BOLD)
                    } else {
                        theme::primary()
                    },
                ));
                if let Some(selected) = selected {
                    row_spans.push(Span::styled(
                        format!("  ({}/{})", selected + 1, choices.len()),
                        theme::muted(),
                    ));
                }
            }
            ArgFieldKind::Text => {
                row_spans.push(Span::styled("[", theme::subtle()));
                row_spans.extend(text_input_spans(
                    &field.input,
                    if sensitive || field.help.is_empty() {
                        "value"
                    } else {
                        &field.help
                    },
                    is_focused,
                    val_budget,
                ));
                row_spans.push(Span::styled("]", theme::subtle()));
            }
        }
        lines.push(Line::from(row_spans));
    }

    let extra_focused = !matches!(focus, ArgsFocus::Field(_));
    let mut extra_spans = vec![
        Span::styled(
            if extra_focused { "▸ " } else { "  " },
            if extra_focused {
                theme::label()
            } else {
                theme::muted()
            },
        ),
        Span::styled(
            format!(
                " {:<16} ",
                if matches!(focus, ArgsFocus::History(_)) {
                    "Full args"
                } else {
                    "Extra args"
                }
            ),
            theme::primary(),
        ),
        Span::styled("[", theme::subtle()),
    ];
    if !extra_args.value.is_empty()
        && (definition.is_loading()
            || definition.error().is_some()
            || !crate::runner::split_shell_words(&extra_args.value)
                .is_ok_and(|args| !state.sensitive_task_args(task_name, &args)))
    {
        extra_spans.push(Span::styled("••••••••", theme::warning()));
    } else {
        extra_spans.extend(text_input_spans(
            extra_args,
            if extra_focused && !recent_args.is_empty() {
                "type args or press ↑/↓ to recall recent…"
            } else {
                "optional extra CLI args…"
            },
            extra_focused,
            val_budget,
        ));
    }
    extra_spans.push(Span::styled("]", theme::subtle()));
    lines.push(Line::from(extra_spans));

    // Contextual help for the focused field
    if let ArgsFocus::Field(idx) = focus
        && let Some(field) = fields.get(idx)
        && !field.help.is_empty()
        && !state.sensitive_arg_key(&field.name)
    {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("  ℹ ", theme::accent()),
            Span::styled(
                truncate_display(&field.help, inner.width.saturating_sub(5) as usize),
                theme::muted(),
            ),
        ]));
    }
    if let Ok(command) = preview {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("  $ ", theme::accent()),
            Span::styled(command, theme::warning()),
        ]));
    }
    let mut start = focused_line.saturating_sub(inner.height.saturating_sub(1) as usize);
    if let Some(wide) = lines[start..focused_line]
        .iter()
        .rposition(|line| line.width() > inner.width as usize)
    {
        start += wide + 1;
    }
    if lines[focused_line].width() > inner.width as usize {
        start = focused_line;
    }
    frame.render_widget(
        Paragraph::new(lines.split_off(start)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn render_registry_picker(
    frame: &mut Frame,
    state: &AppState,
    step: &RegistryStep,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let preferred_h = if matches!(step, RegistryStep::PickScope { .. }) {
        10
    } else {
        26
    };
    let modal = centered_rect(area, 86, preferred_h);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    match step {
        RegistryStep::SearchTool { query, selected } => {
            let selected = *selected;
            let total_reg = if !state.tools_vm.registry.is_empty() {
                state.tools_vm.registry.len()
            } else {
                state.registry.len()
            };
            let matches = state.filtered_registry(&query.value);
            let loading = state.is_domain_loading(Domain::Registry);

            let title = if loading && total_reg == 0 {
                format!("{} Add Tool — Loading Mise Registry…", state.spinner_char())
            } else {
                format!(
                    "a Mise Registry ({}/{} tools) — Step 1/3",
                    matches.len(),
                    total_reg
                )
            };
            let block = modal_block(
                &title,
                "Enter: versions  ↑/↓: move  PgUp/Dn: page  type: search  Esc: close",
                theme::border(true),
            );
            let inner = block.inner(modal);
            frame.render_widget(block, modal);
            if inner.height < 3 || inner.width < 12 {
                return;
            }

            let has_detail = inner.height >= 7;
            let chunks = if has_detail {
                Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(1),
                        Constraint::Length(1),
                        Constraint::Min(1),
                        Constraint::Length(1),
                        Constraint::Length(2),
                    ])
                    .split(inner)
            } else {
                Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(1),
                        Constraint::Length(1),
                        Constraint::Min(1),
                    ])
                    .split(inner)
            };

            let mut search_spans = vec![Span::styled("Search: ", theme::label())];
            search_spans.extend(text_input_spans(
                query,
                "name, alias, binary, backend, or description…",
                true,
                chunks[0].width.saturating_sub(9) as usize,
            ));
            frame.render_widget(Paragraph::new(Line::from(search_spans)), chunks[0]);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "─".repeat(chunks[1].width as usize),
                    theme::subtle(),
                ))),
                chunks[1],
            );

            let list_area = chunks[2];
            if let Some(err) = state.domain_error(Domain::Registry) {
                frame.render_widget(
                    Paragraph::new(format!("Registry failed: {err}"))
                        .style(theme::danger())
                        .wrap(Wrap { trim: true }),
                    list_area,
                );
                return;
            }
            if matches.is_empty() {
                let msg = if loading {
                    format!("{} Fetching `mise registry --json`…", state.spinner_char())
                } else {
                    "No registry tools matched your query.".to_string()
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(msg, theme::muted()))),
                    list_area,
                );
                return;
            }

            let total = matches.len();
            let clamped = selected.min(total.saturating_sub(1));
            let window_start = clamped.saturating_sub(50);
            let window_end = (window_start + 150).min(total);
            let slice = &matches[window_start..window_end];

            let w = list_area.width as usize;
            let items: Vec<ListItem<'static>> = slice
                .iter()
                .map(|m| {
                    let backend = m.entry.backends.first().map(String::as_str).unwrap_or("");
                    let is_installed = state
                        .tools_vm
                        .raw_tools
                        .get(&m.entry.short)
                        .is_some_and(|entries| entries.iter().any(|e| e.installed));
                    let backend_budget = (w / 2).clamp(12, 32);
                    let short_budget = w.saturating_sub(backend_budget + 18).clamp(10, 22);
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(highlighted_truncated_spans(
                        &m.entry.short,
                        &m.match_indices,
                        theme::primary().add_modifier(Modifier::BOLD),
                        short_budget,
                    ));
                    let short_w = UnicodeWidthStr::width(
                        truncate_display(&m.entry.short, short_budget).as_str(),
                    );
                    if short_w < short_budget {
                        spans.push(Span::raw(" ".repeat(short_budget - short_w)));
                    }
                    spans.push(Span::styled("  ", theme::muted()));
                    spans.push(Span::styled(
                        truncate_display(backend, backend_budget),
                        theme::purple(),
                    ));
                    if is_installed {
                        spans.push(Span::styled(
                            format!("  {} installed", glyphs::OK),
                            theme::success(),
                        ));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect();

            let mut ls = ListState::default();
            ls.select(Some(clamped.saturating_sub(window_start)));
            frame.render_stateful_widget(
                List::new(items).highlight_style(theme::selected(true)),
                list_area,
                &mut ls,
            );
            render_scrollbar(
                frame,
                modal,
                total,
                list_area.height as usize,
                clamped,
                true,
            );

            if has_detail {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "─".repeat(chunks[3].width as usize),
                        theme::subtle(),
                    ))),
                    chunks[3],
                );
                if let Some(sel_match) = matches.get(clamped) {
                    let e = &sel_match.entry;
                    let desc = e.description.as_deref().unwrap_or("(no description)");
                    let mut extra = Vec::new();
                    if !e.aliases.is_empty() {
                        extra.push(format!("aliases: {}", e.aliases.join(", ")));
                    }
                    if !e.bins.is_empty() {
                        extra.push(format!("bins: {}", e.bins.join(", ")));
                    }
                    let detail_lines = vec![
                        Line::from(vec![
                            Span::styled(format!("{} ", e.short), theme::label()),
                            Span::styled(
                                truncate_display(
                                    desc,
                                    chunks[4].width.saturating_sub(e.short.len() as u16 + 2)
                                        as usize,
                                ),
                                theme::primary(),
                            ),
                        ]),
                        Line::from(Span::styled(
                            truncate_display(&extra.join("  •  "), chunks[4].width as usize),
                            theme::muted(),
                        )),
                    ];
                    frame.render_widget(Paragraph::new(detail_lines), chunks[4]);
                }
            }
        }
        RegistryStep::PickVersion {
            tool,
            query,
            selected,
            versions,
        } => {
            let loading = state.is_domain_loading(Domain::ToolVersions);
            let selected = *selected;
            let block = modal_block(
                &format!(
                    "Add `{tool}` — Step 2/3: Pick Version{}",
                    if loading { " (loading…)" } else { "" }
                ),
                "Enter: scope  ↑/↓: move  PgUp/Dn: page  type: filter  Esc: back",
                theme::border(true),
            );
            let inner = block.inner(modal);
            frame.render_widget(block, modal);
            if inner.height < 2 || inner.width < 10 {
                return;
            }

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Min(1),
                ])
                .split(inner);

            let mut filter_spans = vec![Span::styled("Version: ", theme::label())];
            filter_spans.extend(text_input_spans(
                query,
                "filter versions or enter custom tag…",
                true,
                chunks[0].width.saturating_sub(10) as usize,
            ));
            frame.render_widget(Paragraph::new(Line::from(filter_spans)), chunks[0]);
            let divider = if let Some(err) = state.domain_error(Domain::ToolVersions) {
                Line::styled(format!("Versions failed: {err}"), theme::danger())
            } else {
                Line::styled("─".repeat(chunks[1].width as usize), theme::subtle())
            };
            frame.render_widget(Paragraph::new(divider), chunks[1]);

            // Match `app/overlay.rs` filtering 1:1.
            let needle = query.value.trim();
            let filtered: Vec<&String> = if needle.is_empty() {
                versions.iter().collect()
            } else {
                versions.iter().filter(|v| v.contains(needle)).collect()
            };

            if filtered.is_empty() {
                let msg = if loading {
                    format!(
                        "  {} Fetching available versions via `mise ls-remote {tool}`…",
                        state.spinner_char()
                    )
                } else {
                    format!("  Press Enter to use custom version `{needle}`.")
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(msg, theme::accent()))),
                    chunks[2],
                );
                return;
            }

            let total = filtered.len();
            let clamped = selected.min(total.saturating_sub(1));
            let window_start = clamped.saturating_sub(50);
            let window_end = (window_start + 150).min(total);
            let existing_entries = state.tools_vm.raw_tools.get(tool);
            let items: Vec<ListItem<'static>> = filtered[window_start..window_end]
                .iter()
                .map(|v| {
                    let style = if v.as_str() == "latest" {
                        theme::success().add_modifier(Modifier::BOLD)
                    } else {
                        theme::primary()
                    };
                    let mut spans = vec![Span::raw("  "), Span::styled((*v).clone(), style)];
                    if let Some(entries) = existing_entries
                        && let Some(entry) = entries.iter().find(|e| e.version == **v)
                    {
                        if entry.active {
                            spans.push(Span::styled("  ★ active", theme::success()));
                        } else if entry.installed {
                            spans.push(Span::styled(
                                format!("  {} installed", glyphs::OK),
                                theme::muted(),
                            ));
                        }
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect();

            let mut ls = ListState::default();
            ls.select(Some(clamped.saturating_sub(window_start)));
            frame.render_stateful_widget(
                List::new(items).highlight_style(theme::selected(true)),
                chunks[2],
                &mut ls,
            );
            render_scrollbar(
                frame,
                modal,
                total,
                chunks[2].height as usize,
                clamped,
                true,
            );
        }
        RegistryStep::PickScope {
            tool,
            version,
            scope,
            ..
        } => {
            let version_error = state
                .domain_error(Domain::ToolVersions)
                .map(|err| format!("Versions failed: {err}"));
            let block = modal_block(
                &format!("Add `{tool}@{version}` — Step 3/3: Target Scope"),
                version_error
                    .as_deref()
                    .unwrap_or("Enter / 1 / 2: confirm  ↑/↓: move  Esc: back to version"),
                theme::border(true),
            );
            let inner = block.inner(modal);
            frame.render_widget(block, modal);
            if inner.height == 0 || inner.width == 0 {
                return;
            }

            let project_cfg =
                shorten_path(&state.workdir.join("mise.toml").display().to_string(), 34);
            let options = [
                (
                    "[1]",
                    format!("Project ({project_cfg})"),
                    format!("mise use {tool}@{version}"),
                ),
                (
                    "[2]",
                    "Global (~/.config/mise/config.toml)".to_string(),
                    format!("mise use -g {tool}@{version}"),
                ),
            ];
            let items: Vec<ListItem<'static>> = options
                .iter()
                .map(|(num, label, cmd)| {
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" {num} "), theme::key_cap()),
                        Span::styled(
                            format!(" {} ", pad_display_width(label, 38)),
                            theme::primary().add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("$ {cmd}"), theme::warning()),
                    ]))
                })
                .collect();

            let clamped = match scope {
                InstallScope::Project => 0,
                InstallScope::Global => 1,
            };
            let mut ls = ListState::default();
            ls.select(Some(clamped));
            frame.render_stateful_widget(
                List::new(items).highlight_style(theme::selected(true)),
                inner,
                &mut ls,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_env_set_form(
    frame: &mut Frame,
    state: &AppState,
    mode: &EnvFormMode,
    value: &TextInput,
    sensitive_value: bool,
    target_files: &[String],
    target_idx: Option<usize>,
    focus: EnvFormFocus,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let modal = centered_rect(area, 72, 13);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let title = if mode.is_edit() {
        "Edit Environment Variable (`mise set`)"
    } else {
        "Add Environment Variable (`mise set`)"
    };
    let block = modal_block(
        title,
        "Tab: fields  Ctrl-t: target  Enter: apply  Esc: cancel",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 3 || inner.width < 12 {
        return;
    }

    let val_budget = (inner.width as usize).saturating_sub(18).max(8);
    let target = target_idx.and_then(|i| target_files.get(i));
    let target_file = target.map(String::as_str).unwrap_or("Select a file");
    let key_str = mode.key_str().trim();
    let sensitive = sensitive_value || state.env_vm.is_sensitive(key_str);

    let mut key_row = vec![
        Span::styled(
            if focus == EnvFormFocus::Key {
                "▸ "
            } else {
                "  "
            },
            theme::label(),
        ),
        Span::styled(format!("{:<10} ", "KEY"), theme::accent()),
    ];
    match mode {
        EnvFormMode::Edit { fixed_key } => {
            key_row.push(Span::styled(
                fixed_key.clone(),
                theme::primary().add_modifier(Modifier::BOLD),
            ));
            key_row.push(Span::styled("  (locked)", theme::muted()));
        }
        EnvFormMode::Create { key } => {
            key_row.push(Span::styled("[", theme::subtle()));
            key_row.extend(text_input_spans(
                key,
                "ENV_VAR_NAME",
                focus == EnvFormFocus::Key,
                val_budget,
            ));
            key_row.push(Span::styled("]", theme::subtle()));
        }
    }

    let mut val_row = vec![
        Span::styled(
            if focus == EnvFormFocus::Value {
                "▸ "
            } else {
                "  "
            },
            theme::label(),
        ),
        Span::styled(format!("{:<10} ", "VALUE"), theme::accent()),
        Span::styled("[", theme::subtle()),
    ];
    if !value.value.is_empty()
        && (!state.env_ready()
            || (sensitive && (!mode.is_edit() || !state.is_env_revealed(key_str))))
    {
        val_row.push(Span::styled("••••••••", theme::muted()));
    } else {
        val_row.extend(text_input_spans(
            value,
            "value",
            focus == EnvFormFocus::Value,
            val_budget,
        ));
    }
    val_row.push(Span::styled("]", theme::subtle()));

    let target_row = Line::from(vec![
        Span::styled(
            if focus == EnvFormFocus::TargetFile {
                "▸ "
            } else {
                "  "
            },
            theme::label(),
        ),
        Span::styled(format!("{:<10} ", "TARGET"), theme::accent()),
        Span::styled(
            format!("◀ {target_file} ▶"),
            if focus == EnvFormFocus::TargetFile {
                theme::warning().add_modifier(Modifier::BOLD)
            } else {
                theme::primary()
            },
        ),
        Span::styled("  (Ctrl-t)", theme::muted()),
    ]);

    let mut lines = vec![Line::from(key_row), Line::from(val_row), target_row];
    if let Some(err) = state.domain_error(Domain::Env) {
        lines.push(Line::styled(format!("Env failed: {err}"), theme::danger()));
    } else if !state.env_ready() {
        lines.push(Line::from(Span::styled(
            "  Redaction data unavailable. Wait or reload before saving.",
            theme::warning(),
        )));
    } else if sensitive {
        lines.push(Line::from(Span::styled(
            format!("  {} Sensitive key · Target: {target_file}", glyphs::LOCK),
            theme::warning(),
        )));
    }

    if state.env_ready()
        && let Some(target) = target
    {
        let cmd_preview =
            state.format_mise_command_safe(&mode.set_args(target, &value.value), sensitive);
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("  $ ", theme::accent()),
            Span::styled(cmd_preview, theme::warning()),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_generate_menu(
    frame: &mut Frame,
    state: &AppState,
    items: &[GenerateItem],
    selected: usize,
    layout_map: &mut LayoutMap,
) {
    let area = frame.area();
    let desired_h = (items.len() as u16 + 8).clamp(11, 24);
    let modal = centered_rect(area, 82, desired_h);
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let block = modal_block(
        "g Generate & Scaffold (`mise generate` + Templates)",
        "Enter: select  j/k or ↑/↓: move  Esc: close",
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let (list_area, preview_area) = if inner.height >= 5 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(2),
            ])
            .split(inner);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(chunks[1].width as usize),
                theme::subtle(),
            ))),
            chunks[1],
        );
        (chunks[0], Some(chunks[2]))
    } else {
        (inner, None)
    };

    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No generators or workspace templates available.",
                theme::muted(),
            ))),
            list_area,
        );
        return;
    }

    let desc_budget = (list_area.width as usize).saturating_sub(32).max(8);
    let rows: Vec<ListItem<'static>> = items
        .iter()
        .map(|item| {
            let label_style = match item.kind {
                GenerateKind::WorkspaceTemplate { .. } => {
                    theme::accent().add_modifier(Modifier::BOLD)
                }
                GenerateKind::MiseGenerate { .. } => theme::primary().add_modifier(Modifier::BOLD),
            };
            ListItem::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    format!("{} ", pad_display_width(&item.label, 26)),
                    label_style,
                ),
                Span::styled(
                    truncate_display(&item.description, desc_budget),
                    theme::muted(),
                ),
            ]))
        })
        .collect();

    let clamped = selected.min(items.len().saturating_sub(1));
    let mut ls = ListState::default();
    ls.select(Some(clamped));
    frame.render_stateful_widget(
        List::new(rows).highlight_style(theme::selected(true)),
        list_area,
        &mut ls,
    );

    if let Some(pa) = preview_area
        && let Some(item) = items.get(clamped)
    {
        let mut preview_lines = Vec::new();
        if let GenerateKind::WorkspaceTemplate { template_name } = &item.kind
            && let Some(tpl) = state.templates.iter().find(|t| &t.name == template_name)
        {
            let summary = tpl.top_level_summary();
            let display = if summary.is_empty() {
                "(empty template)".to_string()
            } else {
                summary
            };
            preview_lines.push(Line::from(vec![
                Span::styled("Creates: ", theme::accent()),
                Span::styled(
                    truncate_display(&display, pa.width.saturating_sub(10) as usize),
                    theme::primary(),
                ),
            ]));
        } else {
            let target_hint = generate_target_output_hint(&item.label);
            preview_lines.push(Line::from(vec![
                Span::styled("Outputs: ", theme::accent()),
                Span::styled(
                    truncate_display(target_hint, pa.width.saturating_sub(10) as usize),
                    theme::primary(),
                ),
            ]));
        }
        preview_lines.push(Line::from(vec![
            Span::styled("$ ", theme::accent()),
            Span::styled(
                truncate_display(&item.command_preview, pa.width.saturating_sub(3) as usize),
                theme::warning(),
            ),
        ]));
        frame.render_widget(Paragraph::new(preview_lines), pa);
    }
}

fn generate_target_output_hint(label: &str) -> &'static str {
    if label.contains("config") {
        "mise.toml"
    } else if label.contains("devcontainer") {
        ".devcontainer/devcontainer.json"
    } else if label.contains("github-action") {
        ".github/workflows/ (CI workflow)"
    } else if label.contains("git-pre-commit") {
        ".git/hooks/pre-commit"
    } else if label.contains("task-docs") {
        "Markdown task docs (stdout / README)"
    } else if label.contains("task-stubs") {
        "bin/ executable task stubs"
    } else if label.contains("tool-stub") {
        "lazy tool stub script"
    } else {
        "project scaffold files"
    }
}

fn render_template_scaffold(frame: &mut Frame, state: &AppState, layout_map: &mut LayoutMap) {
    let Overlay::TemplateScaffold {
        selected_template,
        project_name,
        validation,
        background,
        force,
        return_to_generate,
    } = &state.overlay
    else {
        return;
    };
    let (selected_template, background, return_to_generate) =
        (*selected_template, *background, *return_to_generate);
    let area = frame.area();
    let modal = centered_rect(
        area,
        88u16.saturating_add(state.workdir.as_os_str().len() as u16),
        22,
    );
    layout_map.overlay_area = Some(modal);
    frame.render_widget(Clear, modal);

    let tty = state.task_requires_tty("new");
    let mode_tag = if background && !tty { "BG" } else { "FG" };
    let mode_hint = if tty { "TTY required" } else { "Ctrl-b: bg/fg" };
    let esc_label = if return_to_generate { "back" } else { "cancel" };
    let block = modal_block(
        &format!("New Workspace from Template [{mode_tag}]"),
        &format!("↑/↓: template  {mode_hint}  Enter: review  Esc: {esc_label}"),
        theme::border(true),
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.height < 5 || inner.width < 16 {
        return;
    }

    let Some(tpl) = state.templates.get(selected_template) else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No templates found in $MISE_TEMPLATES_DIR or ~/.config/mise/templates.",
                theme::muted(),
            ))),
            inner,
        );
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),    // template selector + live project root tree
            Constraint::Length(1), // divider
            Constraint::Length(1), // project name input
            Constraint::Length(1), // target path & live validation
            Constraint::Length(1), // command preview
        ])
        .split(inner);

    // Top section: side-by-side Template list + Project Root Tree on wide modals, list-only on narrow
    if chunks[0].width >= 54 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(34),
                Constraint::Length(1),
                Constraint::Percentage(66),
            ])
            .split(chunks[0]);

        render_template_list(frame, &state.templates, selected_template, cols[0]);
        let sep_lines: Vec<Line<'static>> = (0..cols[1].height)
            .map(|_| Line::from(Span::styled("│", theme::subtle())))
            .collect();
        frame.render_widget(Paragraph::new(sep_lines), cols[1]);
        render_template_preview(frame, tpl, project_name.value.trim(), cols[2]);
    } else {
        render_template_list(frame, &state.templates, selected_template, chunks[0]);
    }

    // Divider
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(chunks[1].width as usize),
            theme::subtle(),
        ))),
        chunks[1],
    );

    // Project Name input (always ready for typing)
    let input_budget = (chunks[2].width as usize).saturating_sub(18).max(8);
    let mut name_spans = vec![
        Span::styled("▸ ", theme::label()),
        Span::styled(
            "Project name ",
            theme::accent().add_modifier(Modifier::BOLD),
        ),
        Span::styled("[", theme::subtle()),
    ];
    name_spans.extend(text_input_spans(
        project_name,
        "my-project",
        true,
        input_budget,
    ));
    name_spans.push(Span::styled("]", theme::subtle()));
    frame.render_widget(Paragraph::new(Line::from(name_spans)), chunks[2]);

    // Target directory + instant validation
    let trimmed = project_name.value.trim();
    let target_line = if trimmed.is_empty() {
        let preview_path = state.workdir.join("<project-name>");
        Line::from(vec![
            Span::styled("  · Target  ", theme::muted()),
            Span::styled(
                shorten_path(
                    &preview_path.display().to_string(),
                    chunks[3].width.saturating_sub(13) as usize,
                ),
                theme::muted(),
            ),
        ])
    } else {
        match validation {
            Ok(target_path) => Line::from(vec![
                Span::styled(format!("  {} Ready   ", glyphs::OK), theme::success()),
                Span::styled(
                    shorten_path(
                        &target_path.display().to_string(),
                        chunks[3].width.saturating_sub(13) as usize,
                    ),
                    theme::primary(),
                ),
            ]),
            Err(reason) => Line::from(vec![
                Span::styled(format!("  {} ", glyphs::WARN), theme::warning()),
                Span::styled(
                    truncate_display(reason, chunks[3].width.saturating_sub(5) as usize),
                    theme::warning(),
                ),
            ]),
        }
    };
    frame.render_widget(Paragraph::new(target_line), chunks[3]);

    // Live command preview
    let name_arg = if trimmed.is_empty() {
        "<project-name>"
    } else {
        trimmed
    };
    let cmd = state.scaffold_command(&tpl.name, name_arg, *force);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("  $ ", theme::accent()),
            Span::styled(
                truncate_display(&cmd, chunks[4].width.saturating_sub(5) as usize),
                theme::warning(),
            ),
        ])),
        chunks[4],
    );
}

fn render_template_list(
    frame: &mut Frame,
    templates: &[crate::model::template::WorkspaceTemplate],
    selected: usize,
    area: Rect,
) {
    if area.height == 0 || area.width < 6 {
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" TEMPLATES ", theme::label()),
            Span::styled(format!("({})", templates.len()), theme::muted()),
        ])),
        chunks[0],
    );

    let name_budget = (chunks[1].width as usize).saturating_sub(11).max(6);
    let rows: Vec<ListItem<'static>> = templates
        .iter()
        .enumerate()
        .map(|(idx, tpl)| {
            let marker = if idx == selected { "▸ " } else { "  " };
            let count_tag = format!(" ({})", tpl.files.len());
            ListItem::new(Line::from(vec![
                Span::styled(
                    marker,
                    if idx == selected {
                        theme::label()
                    } else {
                        theme::muted()
                    },
                ),
                Span::styled(
                    truncate_display(&tpl.name, name_budget),
                    theme::primary().add_modifier(Modifier::BOLD),
                ),
                Span::styled(count_tag, theme::muted()),
            ]))
        })
        .collect();

    let mut ls = ListState::default();
    ls.select(Some(selected));
    frame.render_stateful_widget(
        List::new(rows).highlight_style(theme::selected(true)),
        chunks[1],
        &mut ls,
    );
}

fn render_template_preview(
    frame: &mut Frame,
    tpl: &crate::model::template::WorkspaceTemplate,
    project_name: &str,
    area: Rect,
) {
    if area.height == 0 || area.width < 8 {
        return;
    }
    let max_w = area.width.saturating_sub(2) as usize;
    let root_label = if project_name.is_empty() {
        "<project-name>/".to_string()
    } else {
        format!("{project_name}/")
    };

    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!(
                " {}",
                truncate_display(&root_label, max_w.saturating_sub(14))
            ),
            theme::label(),
        ),
        Span::styled(format!("  ({})", tpl.name), theme::muted()),
    ]));

    let tree_lines = tpl.render_tree_lines();
    let available = area.height.saturating_sub(1) as usize;
    if tree_lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "   (empty template)",
            theme::muted(),
        )));
    } else {
        let show_overflow = tree_lines.len() > available && available >= 2;
        let visible_count = if show_overflow {
            available - 1
        } else {
            available.min(tree_lines.len())
        };
        for (entry, is_dir) in tree_lines.iter().take(visible_count) {
            let style = if *is_dir {
                theme::accent().add_modifier(Modifier::BOLD)
            } else {
                theme::primary()
            };
            lines.push(Line::from(Span::styled(
                format!(" {}", truncate_display(entry, max_w)),
                style,
            )));
        }
        if show_overflow {
            let remaining = tree_lines.len() - visible_count;
            lines.push(Line::from(Span::styled(
                format!(" … +{remaining} more"),
                theme::muted(),
            )));
        }
    }

    frame.render_widget(Paragraph::new(lines), area);
}
