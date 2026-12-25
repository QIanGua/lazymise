pub mod keymap;
pub mod mouse;
pub mod overlay;
pub mod reducer;
pub mod state;

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use crate::action::{Panel, ProfileSpec};
use crate::app::keymap::{PendingChord, resolve};
use crate::app::state::AppState;
use crate::events::AppEvent;
use crate::mise::loader::MiseLoader;
use crate::runner::BackgroundRunner;
use crate::ui::layout::LayoutMap;

pub use state::{AppState as State, ForegroundRequest, Overlay};

/// Top-level application coordinator owning `AppState`, `MiseLoader`, `BackgroundRunner`, and `LayoutMap`.
pub struct App {
    pub state: AppState,
    pub loader: MiseLoader,
    pub runner: BackgroundRunner,
    pub layout_map: LayoutMap,
    chord: PendingChord,
}

impl App {
    /// Construct the application and immediately launch non-blocking Tier-1 hot reload
    /// (+ background Tier-2 warmup) so first frame renders in <10ms.
    pub fn new(
        workdir: PathBuf,
        profile: ProfileSpec,
        initial_panel: Panel,
        tx: Sender<AppEvent>,
    ) -> Self {
        let loader = MiseLoader::new(workdir.clone(), tx.clone());
        let runner = BackgroundRunner::new(tx);
        let mut state = AppState::new(workdir, profile, initial_panel);
        reducer::trigger_hot_reload(&mut state, &loader, true);
        Self {
            state,
            loader,
            runner,
            layout_map: LayoutMap::default(),
            chord: PendingChord::None,
        }
    }

    pub fn handle_batch(&mut self, first: AppEvent, rx: &std::sync::mpsc::Receiver<AppEvent>) {
        for event in std::iter::once(first).chain(rx.try_iter()) {
            let confirming = matches!(self.state.overlay, Overlay::Confirm { .. });
            let resized = matches!(event, AppEvent::Resize(..));
            self.handle_event(event);
            if self.state.is_exiting()
                || self.state.pending_foreground().is_some()
                || ((!confirming || resized)
                    && matches!(self.state.overlay, Overlay::Confirm { .. }))
            {
                break;
            }
        }
    }

    pub fn handle_event(&mut self, ev: AppEvent) {
        if self.state.is_exiting()
            || (self.state.pending_foreground().is_some()
                && matches!(ev, AppEvent::Key(_) | AppEvent::Mouse(_)))
        {
            return;
        }
        if !matches!(self.state.overlay, Overlay::Confirm { .. })
            || matches!(ev, AppEvent::Resize(..))
        {
            self.layout_map.confirmation_visible = false;
        }
        match ev {
            AppEvent::Key(key) => {
                if overlay::handle_overlay_key(
                    &mut self.state,
                    key,
                    &self.layout_map,
                    &self.loader,
                    &self.runner,
                ) {
                    return;
                }
                if let Some(action) = resolve(key, &self.state, &mut self.chord) {
                    reducer::apply_action(&mut self.state, action, &self.loader, &self.runner);
                }
            }
            AppEvent::Mouse(m) => {
                mouse::handle_mouse(
                    &mut self.state,
                    m,
                    &self.layout_map,
                    &self.loader,
                    &self.runner,
                );
            }
            AppEvent::Resize(_, _) => {
                self.layout_map.list_rows.clear();
                self.state.last_click = None;
                self.state.dirty = true;
            }
            AppEvent::Tick => {
                self.state.tick_count = self.state.tick_count.wrapping_add(1);
                if self.state.prune_expired_toasts()
                    || !self.state.revealed_env_keys.is_empty()
                    || self.state.has_active_animations()
                {
                    self.state.dirty = true;
                }
            }
            AppEvent::MiseData(ev) => {
                reducer::apply_mise_event(&mut self.state, ev, &self.loader);
            }
            AppEvent::Runner(ev) => {
                reducer::apply_runner_event(&mut self.state, ev, &self.loader);
            }
        }
    }

    pub fn record_foreground_result(
        &mut self,
        req: &ForegroundRequest,
        code: i32,
        duration_ms: u128,
        reload_after: bool,
    ) {
        let job_id = self.runner.allocate_job_id();
        self.state
            .record_foreground_result(req, code, duration_ms, job_id);
        if let ForegroundRequest::RunTask { name, .. } | ForegroundRequest::WatchTask { name } = req
        {
            reducer::invalidate_history(&mut self.state, &self.loader, name);
        }
        if reload_after {
            reducer::trigger_hot_reload(&mut self.state, &self.loader, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use pretty_assertions::assert_eq;
    use ratatui::layout::Rect;

    use super::*;
    use crate::action::{
        Action, Domain, EnvFilter, FocusArea, LogPanelMode, ScreenMode, TaskSubView, ToastLevel,
        ToolScope,
    };
    use crate::app::state::RegistryStep;
    use crate::events::{
        CommandLogEntry, CommandSource, JobId, JobRecord, JobStatus, MiseDataEvent, MisePayload,
    };
    use crate::mise::schema::{EnvExtendedEntry, MiseTask, MiseToolEntry, RegistryEntry};

    fn test_app() -> (App, mpsc::Receiver<AppEvent>) {
        let (tx, rx) = mpsc::channel();
        let workdir = std::env::current_exe().unwrap().join("offline");
        let loader = MiseLoader::new(workdir.clone(), tx.clone());
        let runner = BackgroundRunner::new(tx);
        let mut state = AppState::new(workdir, None, Panel::Tasks);
        state.generation = loader.next_generation();
        state
            .domain_states
            .finish(Domain::Tasks, None, state.generation, None);
        let app = App {
            state,
            loader,
            runner,
            layout_map: LayoutMap::default(),
            chord: PendingChord::None,
        };
        (app, rx)
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // isolated filesystem fixture
    fn scaffold_validation_updates_on_input_and_rechecks_before_launch() {
        let root = std::env::temp_dir().join(format!(
            "lazymise-scaffold-validation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let (mut app, _rx) = test_app();
        app.state.workdir = root.clone();
        app.state.templates = vec![crate::model::template::WorkspaceTemplate {
            name: "rust-cli".into(),
            path: root.join("template"),
            files: vec!["Cargo.toml".into()],
            mise_toml_preview: String::new(),
        }];
        let local = MiseTask {
            name: "new".into(),
            ..Default::default()
        };
        assert!(!reducer::should_open_template_scaffold(&app.state, &local));
        app.state
            .domain_states
            .finish(Domain::Templates, None, app.state.generation, None);
        app.state.tasks.push(MiseTask {
            global: true,
            ..local
        });
        reducer::open_template_scaffold(&mut app.state, None, true, false);
        for ch in "created-later".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        assert!(matches!(
            &app.state.overlay,
            Overlay::TemplateScaffold { validation: Ok(path), .. }
                if path == &root.join("created-later")
        ));
        // Another process creates the destination after the last input event.
        std::fs::create_dir(root.join("created-later")).unwrap();
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::TemplateScaffold {
                validation: Err("Target directory already exists"),
                ..
            }
        ));
        assert!(app.state.jobs.is_empty());
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Char('x')));
        assert!(matches!(
            &app.state.overlay,
            Overlay::TemplateScaffold { validation: Ok(path), .. }
                if path == &root.join("created-laterx")
        ));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(320, 40)).unwrap();
        terminal
            .draw(|f| crate::ui::render(f, &mut app.state, &mut app.layout_map))
            .unwrap();
        assert!(app.layout_map.confirmation_visible);
        std::fs::create_dir(root.join("created-laterx")).unwrap();
        app.handle_event(key(KeyCode::Char('y')));
        assert!(matches!(app.state.overlay, Overlay::None));
        assert!(app.state.jobs.is_empty());
        assert!(app.state.pending_foreground().is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("missing"), root.join("dangling")).unwrap();
            assert!(reducer::validate_scaffold_project_name(&root, "dangling").is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn request_log(app: &App, domain: Domain, target: &str) -> CommandLogEntry {
        let state::DomainLoadState::Loading {
            request_id: Some(id),
            ..
        } = *app.state.domain_states.get_target(domain, Some(target))
        else {
            panic!("no active request for {target}")
        };
        CommandLogEntry {
            id,
            timestamp: std::time::SystemTime::now(),
            source: CommandSource::Internal,
            command: format!("{domain} {target}"),
            job_id: None,
            status: JobStatus::Success { duration_ms: 1 },
            summary: None,
        }
    }

    fn supersede(app: &mut App, domain: Domain, target: &str) -> CommandLogEntry {
        let old = request_log(app, domain, target);
        app.state.domain_states.invalidate(domain, Some(target));
        reducer::request_target(&mut app.state, &app.loader, domain, target);
        assert_ne!(old.id, request_log(app, domain, target).id);
        old
    }

    fn key(code: KeyCode) -> AppEvent {
        AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> AppEvent {
        AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    #[test]
    fn menu_space_confirms_lock_and_reshim_only_in_their_panels() {
        for (panel, action, command) in [
            (Panel::Tools, Action::ToolLockApply, "lock"),
            (Panel::Config, Action::ConfigDoctorReshim, "reshim"),
        ] {
            let (mut app, _rx) = test_app();
            app.state.active_panel = panel;
            app.handle_event(key(KeyCode::Char(' ')));
            assert!(matches!(app.state.overlay, Overlay::None));
            app.handle_event(key(KeyCode::Char('x')));
            let Overlay::ContextMenu { items, .. } = &app.state.overlay else {
                panic!("expected menu");
            };
            assert_eq!(
                items
                    .iter()
                    .find(|item| item.action == action)
                    .unwrap()
                    .key_hint,
                "Space"
            );
            app.handle_event(key(KeyCode::Char(' ')));
            let Overlay::Confirm {
                action: state::ConfirmAction::MiseCommand { args, .. },
                ..
            } = &app.state.overlay
            else {
                panic!("expected confirmation");
            };
            assert_eq!(args.as_slice(), &[command]);
            app.handle_event(key(KeyCode::Esc));

            app.state.focus = FocusArea::Log;
            app.handle_event(key(KeyCode::Char('x')));
            app.handle_event(key(KeyCode::Char(' ')));
            assert!(matches!(app.state.overlay, Overlay::ContextMenu { .. }));
        }
    }

    #[test]
    fn help_runs_last_task_action_when_jobs_owns_its_key() {
        for (panel, focus) in [
            (Panel::Jobs, FocusArea::Main),
            (Panel::Tasks, FocusArea::Log),
        ] {
            let (mut app, _rx) = test_app();
            app.state.active_panel = panel;
            app.state.focus = focus;
            let query = "re-run last executed task";
            app.handle_event(key(KeyCode::Char('?')));
            for ch in query.chars() {
                app.handle_event(key(KeyCode::Char(ch)));
            }
            let entries = keymap::help_entries(&app.state, query);
            assert_eq!(entries[0].action, Action::RerunLastTask);
            assert!(entries[0].key_display.is_empty());
            app.handle_event(key(KeyCode::Enter));
            assert_eq!(
                app.state.active_toast().unwrap().message,
                "No previous task to re-run"
            );
        }
    }

    #[test]
    fn jobs_menu_shortcuts_work_with_another_row_selected() {
        let (mut app, _rx) = test_app();
        app.state.active_panel = Panel::Jobs;
        app.handle_event(key(KeyCode::Char('x')));
        app.handle_event(key(KeyCode::Down));
        let Overlay::ContextMenu {
            items, selected, ..
        } = &app.state.overlay
        else {
            panic!("expected Jobs menu");
        };
        assert_eq!(items[*selected].action, Action::JobKillSelected);
        let hint = |action| {
            &items
                .iter()
                .find(|item| item.action == action)
                .unwrap()
                .key_hint
        };
        assert!(hint(Action::JobInspect).is_empty());
        let toggle_key = hint(Action::ToggleInternalCommands)
            .parse::<char>()
            .unwrap();
        let was_visible = app.state.show_internal_commands;
        app.handle_event(key(KeyCode::Char(toggle_key)));
        assert_eq!(app.state.show_internal_commands, !was_visible);

        app.handle_event(key(KeyCode::Char('x')));
        app.handle_event(key(KeyCode::Down));
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(
            app.state.active_toast().unwrap().message,
            "No running background job to kill"
        );
    }

    #[test]
    fn panel_switching_zoom_and_per_panel_filter_isolation() {
        let (mut app, _rx) = test_app();

        // Populate Tasks and Tools via MiseDataEvent
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![
                MiseTask {
                    name: "build".into(),
                    ..Default::default()
                },
                MiseTask {
                    name: "test".into(),
                    ..Default::default()
                },
            ]),
            log_entry: None,
        }));

        let mut tools_map = BTreeMap::new();
        tools_map.insert(
            "rust".into(),
            vec![MiseToolEntry {
                version: "1.90.0".into(),
                installed: true,
                active: true,
                ..Default::default()
            }],
        );
        tools_map.insert(
            "node".into(),
            vec![MiseToolEntry {
                version: "22.1.0".into(),
                installed: true,
                active: true,
                ..Default::default()
            }],
        );
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Tools,
            payload: MisePayload::Tools(tools_map),
            log_entry: None,
        }));

        // Apply filter on Tasks panel (`/` -> "bu" -> Enter)
        app.handle_event(key(KeyCode::Char('/')));
        app.handle_event(key(KeyCode::Char('b')));
        app.handle_event(key(KeyCode::Char('u')));
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.state.filters.tasks, "bu");
        assert_eq!(app.state.filters.tools, "");

        // Switch to Tools (`2`) — Tools filter must stay isolated & unfiltered
        app.handle_event(key(KeyCode::Char('2')));
        assert_eq!(app.state.active_panel, Panel::Tools);
        assert_eq!(app.state.tools_vm.rows.len(), 2);

        // Cycle zoom modes: Normal -> Half -> Full -> Half -> Normal
        assert_eq!(app.state.screen_mode, ScreenMode::Normal);
        app.handle_event(key(KeyCode::Char('+')));
        assert_eq!(app.state.screen_mode, ScreenMode::Half);
        app.handle_event(key(KeyCode::Char('+')));
        assert_eq!(app.state.screen_mode, ScreenMode::Full);
        app.handle_event(key(KeyCode::Char('_')));
        assert_eq!(app.state.screen_mode, ScreenMode::Half);

        // Toggle Command Log drawer (`@`): Compact -> Expanded -> Hidden
        assert_eq!(app.state.log_mode, LogPanelMode::Compact);
        app.handle_event(key(KeyCode::Char('@')));
        assert_eq!(app.state.log_mode, LogPanelMode::Expanded);
        app.handle_event(key(KeyCode::Char('@')));
        assert_eq!(app.state.log_mode, LogPanelMode::Hidden);
    }

    #[test]
    fn drops_stale_generation_mise_events_and_enforces_scroll_bounds() {
        let (mut app, _rx) = test_app();
        app.state.generation = 5;

        // Stale event (gen=4) must be dropped
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 4,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![MiseTask {
                name: "stale".into(),
                ..Default::default()
            }]),
            log_entry: None,
        }));
        assert!(app.state.tasks.is_empty());

        // Bounded detail scroll never overflows past max_offset
        app.state.focus = FocusArea::Main;
        app.state.detail_scroll.content_len = 30;
        app.state.detail_scroll.viewport_height = 10;
        app.handle_event(key(KeyCode::Char('G')));
        assert_eq!(app.state.detail_scroll.offset, 20);
        app.handle_event(key(KeyCode::Char('j')));
        assert_eq!(app.state.detail_scroll.offset, 20);
        app.handle_event(key(KeyCode::Home));
        assert_eq!(app.state.detail_scroll.offset, 0);
    }

    #[test]
    fn env_secret_reveal_auto_remasks_after_ttl() {
        let (mut app, _rx) = test_app();
        let mut ext = BTreeMap::new();
        ext.insert(
            "API_TOKEN".into(),
            EnvExtendedEntry {
                value: "super-secret".into(),
                source: Some(app.state.workdir.join("mise.toml").display().to_string()),
                tool: None,
            },
        );
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Env,
            payload: MisePayload::Env {
                extended: ext,
                redacted_keys: Default::default(),
                paths: vec![],
                vars: Default::default(),
            },
            log_entry: None,
        }));

        app.handle_event(key(KeyCode::Char('3')));
        assert!(!app.state.is_env_revealed("API_TOKEN"));
        app.handle_event(key(KeyCode::Char('S')));
        assert!(app.state.is_env_revealed("API_TOKEN"));

        app.state.toasts.clear();
        app.state.dirty = false;
        assert!(
            matches!(app.state.wakeup_schedule(), state::WakeupSchedule::Deadline(at) if at <= Instant::now() + Duration::from_secs(1))
        );
        app.handle_event(AppEvent::Tick);
        assert!(app.state.dirty);

        // Simulate 30s expiration
        app.state
            .revealed_env_keys
            .insert("API_TOKEN".into(), Instant::now() - Duration::from_secs(1));
        app.handle_event(AppEvent::Tick);
        assert!(!app.state.is_env_revealed("API_TOKEN"));

        // Cycle env filter
        app.handle_event(key(KeyCode::Char('f')));
        assert_eq!(app.state.env_filter, EnvFilter::Project);
    }

    #[test]
    fn quit_guards_running_jobs_and_double_ctrl_c_forces_quit() {
        let (mut app, _rx) = test_app();
        app.state.jobs.insert(
            JobId(1),
            JobRecord {
                id: JobId(1),
                label: "task:dev".into(),
                task_name: Some("dev".into()),
                task_replay: None,
                command_display: "mise run dev".into(),
                pid: None,
                started_at: Instant::now(),
                status: JobStatus::Running,
                lines: vec![],
            },
        );

        // `q` opens Confirm instead of quitting immediately
        app.handle_event(key(KeyCode::Char('q')));
        assert!(!app.state.is_exiting());
        assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));

        // Cancel confirm
        app.handle_event(key(KeyCode::Esc));
        assert!(matches!(app.state.overlay, Overlay::None));

        // First Ctrl-C arms force quit with warning toast
        app.handle_event(ctrl('c'));
        assert!(!app.state.is_exiting());
        assert!(app.state.is_force_quit_armed());
        assert_eq!(
            app.state.active_toast().map(|t| t.level),
            Some(ToastLevel::Warning)
        );

        // Second Ctrl-C exits
        app.handle_event(ctrl('c'));
        assert!(app.state.is_exiting());
    }

    #[test]
    fn overlays_help_registry_and_profile_switcher_flow() {
        let (mut app, _rx) = test_app();
        app.state.registry = vec![RegistryEntry {
            short: "ripgrep".into(),
            backends: vec!["aqua:BurntSushi/ripgrep".into()],
            bins: vec!["rg".into()],
            description: Some("Fast search".into()),
            aliases: vec!["rg".into()],
        }];

        // Open Help (`?`), filter for "zoom", press Enter -> triggers ZoomIn
        app.handle_event(key(KeyCode::Char('?')));
        for ch in "zoom".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::None));
        assert_eq!(app.state.screen_mode, ScreenMode::Half);

        // Open Registry Picker on Tools (`2` -> `a`), search "rg", press Enter -> PickVersion
        app.handle_event(key(KeyCode::Char('2')));
        app.handle_event(key(KeyCode::Char('a')));
        app.handle_event(key(KeyCode::Char('r')));
        app.handle_event(key(KeyCode::Char('g')));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::RegistryPicker {
                step: RegistryStep::PickVersion { ref tool, .. },
                ..
            } if tool == "ripgrep"
        ));

        app.handle_event(key(KeyCode::Enter));
        let old = supersede(&mut app, Domain::ToolVersions, "ripgrep");
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::ToolVersions,
            payload: MisePayload::ToolVersions {
                tool_name: "ripgrep".into(),
                versions: vec!["14".into()],
            },
            log_entry: Some(request_log(&app, Domain::ToolVersions, "ripgrep")),
        }));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::ToolVersions,
            payload: MisePayload::ToolVersions {
                tool_name: "ripgrep".into(),
                versions: vec!["13".into()],
            },
            log_entry: Some(old),
        }));
        app.handle_event(key(KeyCode::Esc));
        assert!(matches!(&app.state.overlay, Overlay::RegistryPicker {
            step: RegistryStep::PickVersion {versions, ..}
        } if versions.as_slice() == ["latest", "14"]));
        assert!(!app.state.is_domain_loading(Domain::ToolVersions));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::RegistryPicker {
                step: RegistryStep::PickScope { .. },
                ..
            }
        ));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::Confirm { ref command_preview, .. } if command_preview.contains("mise use ripgrep@latest")
        ));
        app.handle_event(key(KeyCode::Esc));

        // Profile Switcher (`E`) -> type "prod" -> Enter
        app.handle_event(key(KeyCode::Char('E')));
        for ch in "prod".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.state.profile.as_deref(), Some("prod"));
    }

    #[test]
    fn mouse_click_subtab_and_hover_wheel_scroll() {
        let (mut app, _rx) = test_app();
        app.state.detail_scroll.content_len = 50;
        app.state.detail_scroll.viewport_height = 10;
        app.layout_map.main_area = Rect::new(40, 2, 60, 20);
        app.layout_map.main_subtabs =
            vec![(0, Rect::new(41, 2, 8, 1)), (1, Rect::new(50, 2, 8, 1))];

        // Hover scroll over Main scrolls detail_scroll even while Sidebar is focused!
        assert_eq!(app.state.focus, FocusArea::Sidebar);
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 55,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.state.detail_scroll.offset, 3);
        assert_eq!(app.state.focus, FocusArea::Sidebar);

        // Clicking sub-tab 1 switches TaskSubView to Output and focuses Main
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 52,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.state.task_subview, TaskSubView::Output);
        assert_eq!(app.state.focus, FocusArea::Main);

        // Verify ToolScope cycling via direct action
        reducer::apply_action(
            &mut app.state,
            Action::ToolCycleScope,
            &app.loader,
            &app.runner,
        );
        assert_eq!(app.state.tool_scope, ToolScope::Active);
    }

    #[test]
    fn unicode_text_input_env_set_form_and_command_palette_work() {
        let (mut app, _rx) = test_app();

        // Unicode TextInput editing (insert, move left, backspace, delete word)
        let mut ti = crate::app::state::TextInput::new("你好 world");
        ti.move_left();
        ti.insert_char('!');
        assert_eq!(ti.value, "你好 worl!d");
        ti.move_end();
        ti.delete_word_back();
        assert_eq!(ti.value, "你好 ");

        // Command Palette (`:`) -> search "doctor" -> Enter switches to Config Doctor subview
        app.handle_event(key(KeyCode::Char(':')));
        for ch in "doctor".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::None));
        assert_eq!(
            app.state.config_subview,
            crate::action::ConfigSubView::Doctor
        );

        app.state.domain_states.finish(Domain::Env, None, 1, None);
        // EnvSetForm (`3` -> `a` -> type key, Tab, type val, Enter -> Confirm `mise set --file mise.toml FOO=bar`)
        app.handle_event(key(KeyCode::Char('3')));
        app.handle_event(key(KeyCode::Char('a')));
        for ch in "FOO".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Tab));
        for ch in "bar".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::Confirm { ref command_preview, .. } if command_preview == "mise set --file mise.toml FOO=bar"
        ));
    }

    #[test]
    fn runner_events_update_jobs_command_log_and_auto_follow() {
        let (mut app, _rx) = test_app();
        app.state.detail_scroll.viewport_height = 5;
        app.state.active_panel = Panel::Jobs;
        app.state.selected_job_id = Some(JobId(9));
        app.state.jobs.insert(
            JobId(9),
            JobRecord {
                id: JobId(9),
                label: "task:test".into(),
                task_name: Some("test".into()),
                task_replay: None,
                command_display: "mise run test".into(),
                pid: None,
                started_at: Instant::now(),
                status: JobStatus::Running,
                lines: vec![],
            },
        );
        app.state.command_log.record(
            crate::events::CommandSource::User,
            "mise run test",
            Some(JobId(9)),
            JobStatus::Running,
            None,
        );

        for i in 0..10 {
            app.handle_event(AppEvent::Runner(crate::events::RunnerEvent::Output {
                job_id: JobId(9),
                line: crate::events::JobOutputLine {
                    text: format!("line {i}"),
                    is_stderr: false,
                },
                overwrite_last: false,
            }));
        }
        assert!(app.state.detail_scroll.offset > 0);

        app.state.task_history_cache.insert("test".into(), vec![]);
        app.handle_event(AppEvent::Runner(crate::events::RunnerEvent::Finished {
            job_id: JobId(9),
            exit_code: 0,
            duration_ms: 250,
            killed: false,
        }));
        assert!(!app.state.task_history_cache.contains_key("test"));
        app.handle_event(AppEvent::Runner(crate::events::RunnerEvent::Terminating {
            job_id: JobId(9),
        }));
        assert_eq!(
            app.state.jobs[&JobId(9)].status,
            JobStatus::Success { duration_ms: 250 }
        );
        assert_eq!(
            app.state
                .command_log
                .find_by_job(JobId(9))
                .map(|e| &e.status),
            Some(&JobStatus::Success { duration_ms: 250 })
        );
    }

    #[test]
    fn verifier_fixes_mouse_offset_palette_task_jump_secret_masking_and_daemons() {
        let (mut app, _rx) = test_app();

        // 1. Mouse click on Tasks sidebar while active_panel == Panel::Jobs uses tasks offset, not jobs offset
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![
                MiseTask {
                    name: "alpha".into(),
                    ..Default::default()
                },
                MiseTask {
                    name: "exp:deploy".into(),
                    description: "Deploy experiment".into(),
                    ..Default::default()
                },
            ]),
            log_entry: None,
        }));
        app.state.active_panel = Panel::Jobs;
        *app.state.list_states.jobs.offset_mut() = 7;
        *app.state.list_states.tasks.offset_mut() = 0;
        let inner = Rect::new(1, 2, 33, 8);
        app.layout_map.sidebar_panels = vec![(Panel::Tasks, Rect::new(0, 1, 35, 10), inner)];
        app.layout_map
            .register_list(&app.state, Panel::Tasks, inner);
        // Clicking row y=3 (inner offset 1) should select task_rows[1] ("alpha"), NOT clamped to end via jobs offset 7
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.state.active_panel, Panel::Tasks);
        assert_eq!(app.state.list_states.tasks.selected(), Some(1));

        // 2. Command Palette jumps to a collapsed task from another panel
        app.state.collapsed_groups.insert("exp".into());
        app.state.rebuild_task_rows();
        app.handle_event(key(KeyCode::Char('2'))); // switch to Tools
        app.handle_event(key(KeyCode::Char(':')));
        for ch in "deploy".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.state.active_panel, Panel::Tasks);
        assert_eq!(
            app.state.selected_task().map(|t| t.name.as_str()),
            Some("exp:deploy")
        );

        // 3. Env editing a masked secret does NOT prefill plaintext, and Confirm + safe command redact it
        let mut ext = BTreeMap::new();
        ext.insert(
            "API_TOKEN".into(),
            EnvExtendedEntry {
                value: "super-secret-value".into(),
                source: Some(app.state.workdir.join("mise.toml").display().to_string()),
                tool: None,
            },
        );
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Env,
            payload: MisePayload::Env {
                extended: ext,
                redacted_keys: Default::default(),
                paths: vec![],
                vars: Default::default(),
            },
            log_entry: None,
        }));
        app.handle_event(key(KeyCode::Char('3')));
        app.handle_event(key(KeyCode::Char('e')));
        if let Overlay::EnvSetForm { ref value, .. } = app.state.overlay {
            assert_eq!(value.value, "");
        } else {
            panic!("expected EnvSetForm overlay");
        }
        for ch in "new-secret".chars() {
            app.handle_event(key(KeyCode::Char(ch)));
        }
        app.handle_event(key(KeyCode::Enter));
        if let Overlay::Confirm {
            ref command_preview,
            ..
        } = app.state.overlay
        {
            assert!(!command_preview.contains("new-secret"));
            assert!(command_preview.contains("API_TOKEN=••••••••"));
        } else {
            panic!("expected Confirm overlay");
        }
        app.handle_event(key(KeyCode::Esc));

        // 4. TaskToggleHidden bumps generation cleanly
        let gen_before = app.state.generation;
        app.handle_event(key(KeyCode::Char('1')));
        app.handle_event(key(KeyCode::Char('H')));
        assert!(app.state.generation > gen_before);

        // 5. Config -> Services moves selected_daemon_idx and treats "active" as running
        app.state
            .domain_states
            .finish(Domain::Daemons, None, app.state.generation, None);
        app.state.config_vm.daemons = vec![
            crate::mise::schema::DaemonEntry {
                name: "postgres".into(),
                status: "active".into(),
                ..Default::default()
            },
            crate::mise::schema::DaemonEntry {
                name: "redis".into(),
                status: "stopped".into(),
                ..Default::default()
            },
        ];
        app.state.active_panel = Panel::Config;
        app.state.config_subview = crate::action::ConfigSubView::Services;
        app.state.focus = FocusArea::Main;
        assert_eq!(app.state.selected_daemon_idx, 0);
        app.handle_event(key(KeyCode::Char('j')));
        assert_eq!(app.state.selected_daemon_idx, 1);
        app.handle_event(key(KeyCode::Char('k')));
        assert_eq!(app.state.selected_daemon_idx, 0);
        app.handle_event(key(KeyCode::Char('s')));
        if let Overlay::Confirm {
            ref command_preview,
            ..
        } = app.state.overlay
        {
            assert!(command_preview.contains("daemons stop postgres"));
        } else {
            panic!("expected Confirm overlay for active daemon stop");
        }
    }

    #[test]
    fn interactive_and_raw_tasks_hand_off_to_foreground_tty() {
        let (mut app, _rx) = test_app();
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![
                MiseTask {
                    name: "dev".into(),
                    interactive: true,
                    ..Default::default()
                },
                MiseTask {
                    name: "repl".into(),
                    raw: true,
                    ..Default::default()
                },
            ]),
            log_entry: None,
        }));

        // Pressing Enter or `f` on an `interactive = true` task must hand off to foreground TTY
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.pending_foreground(),
            Some(ForegroundRequest::RunTask { name, force: false, .. }) if name == "dev"
        ));
        assert_eq!(app.state.running_jobs_count(), 0);
        app.state.take_foreground_request();

        app.handle_event(key(KeyCode::Char('f')));
        assert!(matches!(
            app.state.pending_foreground(),
            Some(ForegroundRequest::RunTask { name, force: true, .. }) if name == "dev"
        ));
        assert_eq!(app.state.running_jobs_count(), 0);
        app.state.take_foreground_request();

        // `raw = true` tasks also hand off to foreground TTY instead of hanging in background
        app.state.list_states.tasks.select(Some(2));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.pending_foreground(),
            Some(ForegroundRequest::RunTask { name, .. }) if name == "repl"
        ));
        assert_eq!(app.state.running_jobs_count(), 0);
    }

    #[test]
    fn domain_load_state_allows_retry_after_failure_and_recovers_stale_inflight() {
        let (mut app, _rx) = test_app();

        // 1. Outdated starts Idle -> needs_fetch == true
        assert!(app.state.domain_states.needs_fetch(Domain::Outdated, 1));
        app.state.domain_states.mark_loading(Domain::Outdated, 1);
        assert!(app.state.is_domain_loading(Domain::Outdated));
        assert!(!app.state.domain_states.needs_fetch(Domain::Outdated, 1));

        // 2. Failure transitions to Failed { error } and keeps needs_fetch == true (no retry lockout!)
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Outdated,
            payload: MisePayload::Error {
                target: None,
                message: "network offline".into(),
            },
            log_entry: None,
        }));
        assert!(!app.state.is_domain_loading(Domain::Outdated));
        assert_eq!(
            app.state.domain_error(Domain::Outdated),
            Some("network offline")
        );
        assert!(app.state.domain_states.needs_fetch(Domain::Outdated, 1));

        // 3. Stale in-flight Tier-2 loading reverts to Idle when generation advances
        app.state.domain_states.mark_loading(Domain::Doctor, 1);
        assert!(app.state.is_domain_loading(Domain::Doctor));
        app.state.domain_states.reset_all();
        assert!(!app.state.is_domain_loading(Domain::Doctor));
        assert!(app.state.domain_states.needs_fetch(Domain::Doctor, 2));

        // 4. Ready clears error and satisfies needs_fetch
        app.state.domain_states.mark_loading(Domain::Outdated, 2);
        app.state.generation = 2;
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 2,
            domain: Domain::Outdated,
            payload: MisePayload::Outdated(Default::default()),
            log_entry: None,
        }));
        assert_eq!(app.state.domain_error(Domain::Outdated), None);
        assert!(!app.state.domain_states.needs_fetch(Domain::Outdated, 2));
    }

    #[test]
    fn wakeup_schedule_distinguishes_idle_deadline_and_animate() {
        use crate::app::state::WakeupSchedule;

        let (mut app, _rx) = test_app();
        // Clean idle state -> 0% CPU Idle
        assert_eq!(app.state.wakeup_schedule(), WakeupSchedule::Idle);

        // Toast or secret reveal -> exact Deadline (NOT 10Hz Animate!)
        app.state.push_toast(ToastLevel::Info, "Saved");
        assert!(matches!(
            app.state.wakeup_schedule(),
            WakeupSchedule::Deadline(_)
        ));
        assert!(!app.state.has_active_animations());

        // Active loading domain -> Animate (10Hz spinner)
        app.state.domain_states.mark_loading(Domain::Outdated, 1);
        assert_eq!(app.state.wakeup_schedule(), WakeupSchedule::Animate);
        assert!(app.state.has_active_animations());
    }

    #[test]
    fn review_usage_only_tasks_wait_for_required_fields_in_output() {
        let (mut app, _rx) = test_app();
        app.state.task_subview = TaskSubView::Output;
        app.state.tasks = vec![MiseTask {
            name: "deploy".into(),
            usage: "arg \"<target>\"".into(),
            ..Default::default()
        }];
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        for code in [KeyCode::Enter, KeyCode::Char('f'), KeyCode::Char('T')] {
            app.handle_event(key(code));
            assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
            app.handle_event(key(KeyCode::Enter));
            assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
            app.handle_event(key(KeyCode::Esc));
        }
        app.handle_event(key(KeyCode::Char('T')));
        let log = request_log(&app, Domain::TaskInfo, "deploy");
        let task = serde_json::from_value(serde_json::json!({
            "name":"deploy","usage_spec":{"cmd":{"args":[{"name":"target","required":true}]}}
        }))
        .unwrap();
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::TaskInfo,
            payload: MisePayload::TaskInfo {
                task_name: "deploy".into(),
                task: Box::new(task),
            },
            log_entry: Some(log),
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Char('x')));
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(app.state.pending_foreground(),Some(ForegroundRequest::RunTask {name,args,..}) if name == "deploy" && args == &["x"])
        );
    }

    #[test]
    fn async_task_info_hydration_preserves_extra_args_focus_when_user_typed() {
        use crate::app::state::{ArgsFocus, TextInput};
        use crate::mise::schema::{TaskUsageSpec, UsageArg, UsageCmd};

        let (mut app, _rx) = test_app();
        app.state.tasks.push(MiseTask {
            name: "deploy".into(),
            ..Default::default()
        });
        app.state.overlay = Overlay::TaskArgsForm {
            task_name: "deploy".into(),
            background: true,
            force: false,
            fields: Vec::new(),
            extra_args: TextInput::new("--dry-run"),
            recent_args: Vec::new(),
            focus: ArgsFocus::ExtraArgs,
        };

        reducer::request_target(&mut app.state, &app.loader, Domain::TaskInfo, "deploy");
        let old = supersede(&mut app, Domain::TaskInfo, "deploy");
        // Late TaskInfo arrives after user already typed in extra_args -> focus must stay on ExtraArgs
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskInfo,
            payload: MisePayload::TaskInfo {
                task_name: "deploy".into(),
                task: Box::new(MiseTask {
                    name: "deploy".into(),
                    usage_spec: Some(TaskUsageSpec {
                        cmd: UsageCmd {
                            args: vec![UsageArg {
                                name: "env".into(),
                                required: true,
                                ..Default::default()
                            }],
                            flags: vec![],
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            },
            log_entry: Some(request_log(&app, Domain::TaskInfo, "deploy")),
        }));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskInfo,
            payload: MisePayload::TaskInfo {
                task_name: "deploy".into(),
                task: Box::default(),
            },
            log_entry: Some(old),
        }));
        assert!(app.state.task_info_cache["deploy"].usage_spec.is_some());
        assert!(matches!(
            app.state
                .domain_states
                .get_target(Domain::TaskInfo, Some("deploy")),
            state::DomainLoadState::Ready { .. }
        ));

        assert!(matches!(
            app.state.overlay,
            Overlay::TaskArgsForm {
                ref fields,
                focus: ArgsFocus::ExtraArgs,
                ..
            } if fields.len() == 1
        ));
    }

    #[test]
    fn review_task_history_targets_recall_and_exit() {
        use crate::mise::schema::TaskHistoryEntry;
        let (mut app, _rx) = test_app();
        app.state.domain_states.finish(Domain::Env, None, 1, None);
        app.state.tasks = ["first", "second"]
            .map(|name| MiseTask {
                name: name.into(),
                interactive: true,
                ..Default::default()
            })
            .into();
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(2));
        for name in ["first", "second"] {
            reducer::request_target(&mut app.state, &app.loader, Domain::TaskHistory, name);
        }
        let old = supersede(&mut app, Domain::TaskHistory, "second");
        app.state.show_internal_commands = true;
        app.state.command_log.record(
            CommandSource::User,
            "mise run second",
            Some(JobId(99)),
            JobStatus::Running,
            None,
        );
        app.state.list_states.jobs.select(Some(0));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskHistory,
            payload: MisePayload::Error {
                target: Some("second".into()),
                message: "obsolete".into(),
            },
            log_entry: Some(old.clone()),
        }));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskHistory,
            payload: MisePayload::Error {
                target: Some("first".into()),
                message: "failed".into(),
            },
            log_entry: Some(request_log(&app, Domain::TaskHistory, "first")),
        }));
        assert!(app.state.is_domain_loading(Domain::TaskHistory));
        assert_eq!(app.state.domain_states.loading_count(), 1);
        assert!(app.state.domain_error(Domain::TaskHistory).is_none());
        let args: Vec<String> = ["--message", "hello world", "", "don't", r#"a\b"c"#]
            .map(String::from)
            .into();
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskHistory,
            payload: MisePayload::TaskHistory {
                task_name: "second".into(),
                entries: vec![TaskHistoryEntry {
                    args: args.clone(),
                    ..Default::default()
                }],
            },
            log_entry: Some(request_log(&app, Domain::TaskHistory, "second")),
        }));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskHistory,
            payload: MisePayload::TaskHistory {
                task_name: "second".into(),
                entries: vec![],
            },
            log_entry: Some(old.clone()),
        }));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskHistory,
            payload: MisePayload::Error {
                target: Some("second".into()),
                message: "obsolete".into(),
            },
            log_entry: Some(old),
        }));
        assert_eq!(app.state.command_log.len(), 3);
        assert_eq!(
            app.state.selected_command_log_entry().unwrap().job_id,
            Some(JobId(99))
        );
        assert!(matches!(
            app.state
                .domain_states
                .get_target(Domain::TaskHistory, Some("second")),
            state::DomainLoadState::Ready { .. }
        ));
        app.handle_event(key(KeyCode::Char('A')));
        app.handle_event(key(KeyCode::Up));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskInfo,
            payload: MisePayload::TaskInfo {
                task_name: "second".into(),
                task: Box::new(app.state.tasks[1].clone()),
            },
            log_entry: Some(request_log(&app, Domain::TaskInfo, "second")),
        }));
        app.handle_event(key(KeyCode::Enter));
        let req = app.state.take_foreground_request().unwrap();
        assert!(matches!(&req, ForegroundRequest::RunTask {args: actual, ..} if actual == &args));
        app.record_foreground_result(&req, 0, 42, false);
        assert!(!app.state.task_history_cache.contains_key("second"));
        app.handle_event(key(KeyCode::Char('q')));
        app.handle_event(key(KeyCode::Char('T')));
        assert!(app.state.is_exiting());
        assert!(app.state.pending_foreground().is_none());
    }

    #[test]
    fn review_task_details_must_match_the_list_in_both_orders() {
        let listed = MiseTask {
            name: "ship".into(),
            source: "a.toml".into(),
            file: Some("ship.sh".into()),
            interactive: true,
            ..Default::default()
        };
        for conflicting in [
            MiseTask {
                name: "other".into(),
                ..listed.clone()
            },
            MiseTask {
                global: true,
                ..listed.clone()
            },
            MiseTask {
                source: "b.toml".into(),
                ..listed.clone()
            },
            MiseTask {
                file: Some("other.sh".into()),
                ..listed.clone()
            },
        ] {
            for details_first in [false, true] {
                let (mut app, _rx) = test_app();
                app.state.tasks.push(listed.clone());
                app.state.rebuild_task_rows();
                app.state.list_states.tasks.select(Some(1));
                app.handle_event(key(KeyCode::Char('A')));
                app.handle_event(key(KeyCode::Char('x')));
                let info = if details_first { &listed } else { &conflicting };
                app.handle_event(AppEvent::MiseData(MiseDataEvent {
                    generation: 1,
                    domain: Domain::TaskInfo,
                    log_entry: Some(request_log(&app, Domain::TaskInfo, "ship")),
                    payload: MisePayload::TaskInfo {
                        task_name: "ship".into(),
                        task: Box::new(info.clone()),
                    },
                }));
                if details_first {
                    assert!(app.state.task_info_cache.contains_key("ship"));
                    app.handle_event(AppEvent::MiseData(MiseDataEvent {
                        generation: 1,
                        domain: Domain::Tasks,
                        log_entry: None,
                        payload: MisePayload::Tasks(vec![conflicting.clone()]),
                    }));
                }
                app.handle_event(key(KeyCode::Enter));
                assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
                assert!(!app.state.task_info_cache.contains_key("ship"));
                assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
            }
        }
    }

    #[test]
    fn review_empty_usage_cannot_skip_pending_or_failed_details() {
        let (mut app, _rx) = test_app();
        let task = MiseTask {
            name: "ship".into(),
            interactive: true,
            ..Default::default()
        };
        app.state.tasks.push(task.clone());
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Char('A')));
        app.handle_event(key(KeyCode::Esc));
        let original = request_log(&app, Domain::TaskInfo, "ship");
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
        app.handle_event(key(KeyCode::Esc));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskInfo,
            log_entry: Some(original),
            payload: MisePayload::Error {
                target: Some("ship".into()),
                message: "unavailable".into(),
            },
        }));
        app.state.last_task = Some(super::state::LastTask {
            name: "ship".into(),
            replay: Some(crate::events::TaskReplay {
                args: Some(Vec::new()),
                profile: None,
                background: false,
                force: false,
                scaffold: false,
            }),
        });
        app.handle_event(key(KeyCode::Char('r')));
        assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::TaskInfo,
            log_entry: Some(request_log(&app, Domain::TaskInfo, "ship")),
            payload: MisePayload::TaskInfo {
                task_name: "ship".into(),
                task: Box::new(task),
            },
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(app.state.pending_foreground(),Some(ForegroundRequest::RunTask { name, args, .. }) if name == "ship" && args.is_empty())
        );
    }

    #[test]
    fn review_history_is_complete_in_both_arrival_orders() {
        use crate::mise::schema::{TaskHistoryEntry, TaskUsageSpec, UsageArg, UsageCmd};
        for history_first in [false, true] {
            let (mut app, _rx) = test_app();
            app.state.domain_states.finish(Domain::Env, None, 1, None);
            let mut task = MiseTask {
                name: "ship".into(),
                interactive: true,
                ..Default::default()
            };
            app.state.tasks.push(task.clone());
            app.state.rebuild_task_rows();
            app.state.list_states.tasks.select(Some(1));
            app.handle_event(key(KeyCode::Char('A')));
            task.usage_spec = Some(TaskUsageSpec {
                cmd: UsageCmd {
                    args: vec![UsageArg {
                        name: "env".into(),
                        default: Some("prod".into()),
                        required: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            });
            let info = AppEvent::MiseData(MiseDataEvent {
                generation: 1,
                domain: Domain::TaskInfo,
                log_entry: Some(request_log(&app, Domain::TaskInfo, "ship")),
                payload: MisePayload::TaskInfo {
                    task_name: "ship".into(),
                    task: Box::new(task),
                },
            });
            if !history_first {
                app.handle_event(info.clone());
            }
            app.handle_event(AppEvent::MiseData(MiseDataEvent {
                generation: 1,
                domain: Domain::TaskHistory,
                log_entry: Some(request_log(&app, Domain::TaskHistory, "ship")),
                payload: MisePayload::TaskHistory {
                    task_name: "ship".into(),
                    entries: vec![TaskHistoryEntry {
                        args: vec!["staging".into()],
                        ..Default::default()
                    }],
                },
            }));
            app.handle_event(key(KeyCode::Up));
            if history_first {
                app.handle_event(info);
            }
            app.handle_event(key(KeyCode::Char('2')));
            reducer::invalidate_history(&mut app.state, &app.loader, "ship");
            let (tx, rx) = mpsc::channel();
            tx.send(key(KeyCode::Char('E'))).unwrap();
            app.handle_batch(key(KeyCode::Enter), &rx);
            assert!(rx.try_recv().is_ok());
            app.handle_event(key(KeyCode::Char('E')));
            assert!(matches!(app.state.overlay, Overlay::None));
            assert!(
                matches!(app.state.take_foreground_request(), Some(ForegroundRequest::RunTask {args, ..}) if args == ["staging2"])
            );
        }
    }

    #[test]
    fn review_new_routes_through_templates_after_definition_arrives() {
        for recalled in [false, true] {
            let (mut app, _rx) = test_app();
            app.state.domain_states.finish(Domain::Env, None, 1, None);
            let task = MiseTask {
                name: "new".into(),
                global: true,
                usage: "new [args]".into(),
                ..Default::default()
            };
            app.state.tasks.push(task.clone());
            app.state.templates.push(crate::model::WorkspaceTemplate {
                name: "rust".into(),
                path: app.state.workdir.clone(),
                files: vec![],
                mise_toml_preview: String::new(),
            });
            app.state
                .domain_states
                .finish(Domain::Templates, None, 1, None);
            app.state.task_history_cache.insert(
                "new".into(),
                vec![crate::mise::schema::TaskHistoryEntry {
                    args: vec!["old".into()],
                    ..Default::default()
                }],
            );
            app.state.collapsed_groups.remove("[global]");
            app.state.rebuild_task_rows();
            app.state.list_states.tasks.select(Some(1));
            assert_eq!(app.state.selected_task().unwrap().name, "new");
            app.handle_event(key(KeyCode::Char('T')));
            app.handle_event(key(if recalled {
                KeyCode::Up
            } else {
                KeyCode::Char('x')
            }));
            app.handle_event(AppEvent::MiseData(MiseDataEvent {
                generation: 1,
                domain: Domain::TaskInfo,
                payload: MisePayload::TaskInfo {
                    task_name: "new".into(),
                    task: Box::new(task),
                },
                log_entry: Some(request_log(&app, Domain::TaskInfo, "new")),
            }));
            app.handle_event(key(KeyCode::Enter));
            assert!(matches!(
                app.state.overlay,
                Overlay::TemplateScaffold { .. }
            ));
            assert!(app.state.pending_foreground().is_none() && app.state.jobs.is_empty());
        }
    }

    #[test]
    fn required_choice_starts_at_first_then_cycles_and_handles_no_choices() {
        use state::{ArgField, ArgFieldKind, ArgsFocus, TextInput};

        let (mut app, _rx) = test_app();
        for (code, second) in [
            (KeyCode::Right, 1),
            (KeyCode::Char(' '), 1),
            (KeyCode::Left, 2),
        ] {
            for choices in [vec![], vec!["prod".into(), "dev".into(), "test".into()]] {
                let empty = choices.is_empty();
                app.state.overlay = Overlay::TaskArgsForm {
                    task_name: "ship".into(),
                    background: false,
                    force: false,
                    fields: vec![ArgField {
                        name: "region".into(),
                        flag: None,
                        help: String::new(),
                        required: true,
                        kind: ArgFieldKind::Choice {
                            choices,
                            selected: None,
                        },
                        edited: false,
                        input: TextInput::default(),
                    }],
                    extra_args: TextInput::default(),
                    recent_args: vec![],
                    focus: ArgsFocus::Field(0),
                };
                for index in [0, second] {
                    app.handle_event(key(code));
                    let Overlay::TaskArgsForm { fields, .. } = &app.state.overlay else {
                        panic!("task arguments form should stay open");
                    };
                    let ArgFieldKind::Choice { selected, .. } = &fields[0].kind else {
                        panic!("expected a choice field");
                    };
                    assert_eq!(*selected, (!empty).then_some(index));
                    assert_eq!(fields[0].edited, !empty);
                }
            }
        }
    }

    #[test]
    fn task_args_wheel_cycles_fields_without_recalling_or_clearing_args() {
        use MouseEventKind::{ScrollDown, ScrollUp};
        use state::{ArgField, ArgFieldKind, ArgsFocus, TextInput};

        let wheel = |kind| {
            AppEvent::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        let (mut app, _rx) = test_app();
        for recent_args in [vec![], vec!["previous".into()]] {
            app.state.overlay = Overlay::TaskArgsForm {
                task_name: "ship".into(),
                background: false,
                force: false,
                fields: ["region", "channel"]
                    .map(|name| ArgField {
                        name: name.into(),
                        flag: None,
                        help: String::new(),
                        required: false,
                        kind: ArgFieldKind::Text,
                        edited: false,
                        input: TextInput::default(),
                    })
                    .into(),
                extra_args: TextInput::new("draft"),
                recent_args,
                focus: ArgsFocus::Field(0),
            };
            for (kind, expected) in [
                (ScrollUp, ArgsFocus::ExtraArgs),
                (ScrollUp, ArgsFocus::Field(1)),
                (ScrollUp, ArgsFocus::Field(0)),
                (ScrollDown, ArgsFocus::Field(1)),
                (ScrollDown, ArgsFocus::ExtraArgs),
                (ScrollDown, ArgsFocus::Field(0)),
            ] {
                app.handle_event(wheel(kind));
                assert!(matches!(
                    &app.state.overlay,
                    Overlay::TaskArgsForm { extra_args, focus, .. }
                        if *focus == expected && extra_args.value == "draft"
                ));
            }
        }
        app.handle_event(key(KeyCode::Up));
        for kind in [ScrollUp, ScrollDown] {
            app.handle_event(wheel(kind));
            assert!(matches!(
                &app.state.overlay,
                Overlay::TaskArgsForm { extra_args, focus: ArgsFocus::History(Some(0)), .. }
                    if extra_args.value == "previous"
            ));
        }
    }

    #[test]
    fn task_args_wheel_preserves_draft_and_keyboard_recalls_history() {
        use state::{ArgsFocus, TextInput};

        let (mut app, _rx) = test_app();
        app.state.overlay = Overlay::TaskArgsForm {
            task_name: "ship".into(),
            background: false,
            force: false,
            fields: vec![],
            extra_args: TextInput::new("draft"),
            recent_args: vec!["previous".into()],
            focus: ArgsFocus::ExtraArgs,
        };
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(matches!(
                &app.state.overlay,
                Overlay::TaskArgsForm { extra_args, focus: ArgsFocus::ExtraArgs, .. }
                    if extra_args.value == "draft"
            ));
        }
        app.handle_event(key(KeyCode::Up));
        assert!(matches!(
            &app.state.overlay,
            Overlay::TaskArgsForm { extra_args, focus: ArgsFocus::History(Some(0)), .. }
                if extra_args.value == "previous"
        ));
    }

    #[test]
    fn profile_switcher_enter_without_a_selected_candidate_keeps_it_open() {
        use state::TextInput;

        let (mut app, _rx) = test_app();
        app.state.overlay = Overlay::ProfileSwitcher {
            candidates: vec!["default".into(), "dev".into()],
            input: TextInput::new("zzz"),
            selected: 1,
        };
        app.state.dirty = false;

        app.handle_event(key(KeyCode::Enter));

        assert!(matches!(
            &app.state.overlay,
            Overlay::ProfileSwitcher { candidates, input, selected: 1 }
                if candidates == &["default", "dev"] && input.value == "zzz"
        ));
        assert!(app.state.dirty);
        assert_eq!(app.state.profile, None);
    }

    #[test]
    fn review_optional_choices_can_be_left_unset() {
        use crate::mise::schema::{TaskUsageSpec, UsageArg, UsageCmd, UsageFlag};
        let (mut app, _rx) = test_app();
        let choice = UsageArg {
            name: "region".into(),
            choices: vec!["prod".into(), "dev".into()],
            ..Default::default()
        };
        app.state.tasks = vec![MiseTask {
            name: "ship".into(),
            interactive: true,
            usage_spec: Some(TaskUsageSpec {
                cmd: UsageCmd {
                    args: vec![
                        choice.clone(),
                        UsageArg {
                            name: "channel".into(),
                            ..choice.clone()
                        },
                    ],
                    flags: vec![UsageFlag {
                        long: vec!["target".into()],
                        arg: Some(Box::new(choice)),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        }];
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Char('A')));
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(app.state.take_foreground_request(), Some(ForegroundRequest::RunTask {args, ..}) if args.is_empty())
        );
        app.handle_event(key(KeyCode::Char('A')));
        for code in [KeyCode::Tab, KeyCode::Right, KeyCode::Enter] {
            app.handle_event(key(code));
        }
        assert!(app.state.pending_foreground().is_none());
        assert!(matches!(
            app.state.overlay,
            Overlay::TaskArgsForm {
                focus: state::ArgsFocus::Field(0),
                ..
            }
        ));
        app.handle_event(key(KeyCode::Esc));
        app.handle_event(key(KeyCode::Char('A')));
        for code in [
            KeyCode::Tab,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Tab,
            KeyCode::Char(' '),
            KeyCode::Enter,
        ] {
            app.handle_event(key(code));
        }
        assert!(
            matches!(app.state.take_foreground_request(), Some(ForegroundRequest::RunTask {args, ..}) if args == ["--target", "prod"])
        );
    }

    #[test]
    fn review_env_edit_preserves_parent_path_and_requires_unknown_target() {
        let (mut app, _rx) = test_app();
        app.state.active_panel = Panel::Env;
        app.state.workdir = "/repo/sub".into();
        app.state.profile = Some("prod".into());
        app.state.domain_states.finish(Domain::Env, None, 1, None);
        for source in [Some("/repo/mise.prod.toml".to_string()), None] {
            app.state.env_vm.raw_extended.insert(
                "COLOR".into(),
                EnvExtendedEntry {
                    source: source.clone(),
                    value: "blue".into(),
                    tool: None,
                },
            );
            app.state.rebuild_env();
            app.handle_event(key(KeyCode::Char('e')));
            app.handle_event(key(KeyCode::Enter));
            if source.is_some() {
                assert!(matches!(&app.state.overlay, Overlay::Confirm {
                    command_preview, ..
                } if command_preview == "mise -E prod set --file /repo/mise.prod.toml COLOR=blue"));
            } else {
                assert!(matches!(
                    app.state.overlay,
                    Overlay::EnvSetForm {
                        target_idx: None,
                        ..
                    }
                ));
                app.handle_event(ctrl('t'));
                app.handle_event(key(KeyCode::Enter));
                assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
            }
            app.handle_event(key(KeyCode::Esc));
        }
    }

    #[test]
    fn review_refresh_reconciles_edited_fields_and_negated_flags() {
        let (mut app, _rx) = test_app();
        let mut task: MiseTask = serde_json::from_value(serde_json::json!({
            "name":"deploy","interactive":true,
            "usage_spec":{"cmd":{"args":[{"name":"region","required":true}],
            "flags":[{"name":"cache","long":"cache","default":true,"negate":"--no-cache"},
            {"name":"format","long":"format","default":true}]}}
        }))
        .unwrap();
        app.state.tasks.push(task.clone());
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Char('A')));
        for code in [
            KeyCode::Char('x'),
            KeyCode::Tab,
            KeyCode::Left,
            KeyCode::Tab,
            KeyCode::Char(' '),
        ] {
            app.handle_event(key(code));
        }
        reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
        app.handle_event(key(KeyCode::Enter));
        assert!(app.state.pending_foreground().is_none());
        task.usage_spec
            .as_mut()
            .unwrap()
            .cmd
            .args
            .push(crate::mise::schema::UsageArg {
                name: "tier".into(),
                required: true,
                ..Default::default()
            });
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::TaskInfo,
            log_entry: Some(request_log(&app, Domain::TaskInfo, "deploy")),
            payload: MisePayload::TaskInfo {
                task_name: "deploy".into(),
                task: Box::new(task.clone()),
            },
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Char('y')));
        app.handle_event(key(KeyCode::Enter));
        assert!(app.state.pending_foreground().is_none());
        assert!(app.state.last_task.is_none());
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::Tasks,
            log_entry: None,
            payload: MisePayload::Tasks(vec![task]),
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(app.state.take_foreground_request(),Some(ForegroundRequest::RunTask{args,..}) if args==["x","y","--no-cache","--format"])
        );
    }

    #[test]
    fn review_changed_fields_cannot_replace_edits_with_defaults() {
        use serde_json::json;
        for (old, new) in [
            (
                json!({"name":"target","long":"target","arg":{"choices":["staging","prod"]}}),
                json!([{"name":"target","long":"target","arg":{"choices":["prod"],"default":"prod"}}]),
            ),
            (
                json!({"name":"cache","long":"cache","default":true,"negate":"--no-cache"}),
                json!([{"name":"cache","long":"cache","default":true}]),
            ),
            (json!({"name":"region","long":"region","arg":{}}), json!([])),
            (
                json!({"name":"region","long":"region","arg":{}}),
                json!([{"name":"region","long":"region"}]),
            ),
            (
                json!({"name":"region","long":"region","arg":{}}),
                json!([{"name":"area","long":"area","arg":{}}]),
            ),
        ] {
            let (mut app, _rx) = test_app();
            let make_task = |flags| {
                serde_json::from_value::<MiseTask>(json!({
                    "name":"deploy","interactive":true,"usage_spec":{"cmd":{"flags":flags}}
                }))
                .unwrap()
            };
            app.state.tasks.push(make_task(json!([old])));
            app.state.rebuild_task_rows();
            app.state.list_states.tasks.select(Some(1));
            for code in [KeyCode::Char('A'), KeyCode::Right, KeyCode::Char('x')] {
                app.handle_event(key(code));
            }
            reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
            let task = make_task(new);
            for (domain, payload, log_entry) in [
                (Domain::Tasks, MisePayload::Tasks(vec![task.clone()]), None),
                (
                    Domain::TaskInfo,
                    MisePayload::TaskInfo {
                        task_name: "deploy".into(),
                        task: Box::new(task),
                    },
                    Some(request_log(&app, Domain::TaskInfo, "deploy")),
                ),
            ] {
                app.handle_event(AppEvent::MiseData(MiseDataEvent {
                    generation: app.state.generation,
                    domain,
                    payload,
                    log_entry,
                }));
            }
            app.handle_event(key(KeyCode::Enter));
            assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
            assert!(app.state.pending_foreground().is_none() && app.state.jobs.is_empty());
        }
    }

    #[test]
    fn review_generate_waits_for_global_new_definition_and_checks_source() {
        for required in [false, true] {
            let (mut app, _rx) = test_app();
            app.state.active_panel = Panel::Config;
            let mut task = MiseTask {
                name: "new".into(),
                global: true,
                usage: "new [args]".into(),
                source: "global.toml".into(),
                ..Default::default()
            };
            app.state.tasks.push(task.clone());
            app.state.templates.push(crate::model::WorkspaceTemplate {
                name: "rust".into(),
                path: app.state.workdir.clone(),
                files: vec![],
                mise_toml_preview: String::new(),
            });
            app.state
                .domain_states
                .finish(Domain::Templates, None, 1, None);
            for code in [KeyCode::Char('g'), KeyCode::Up, KeyCode::Enter] {
                app.handle_event(key(code));
            }
            assert!(matches!(app.state.overlay, Overlay::GenerateMenu { .. }));
            let mut detail = task.clone();
            if required {
                detail.usage_spec = Some(
                    serde_json::from_value(
                        serde_json::json!({"cmd":{"args":[{"name":"dest","required":true}]}}),
                    )
                    .unwrap(),
                );
            }
            app.handle_event(AppEvent::MiseData(MiseDataEvent {
                generation: 1,
                domain: Domain::TaskInfo,
                log_entry: Some(request_log(&app, Domain::TaskInfo, "new")),
                payload: MisePayload::TaskInfo {
                    task_name: "new".into(),
                    task: Box::new(detail),
                },
            }));
            app.handle_event(key(KeyCode::Enter));
            if required {
                assert!(!matches!(
                    app.state.overlay,
                    Overlay::TemplateScaffold { .. } | Overlay::Confirm { .. }
                ));
            } else {
                assert!(matches!(
                    app.state.overlay,
                    Overlay::TemplateScaffold { .. }
                ));
                task.source = "other.toml".into();
                app.handle_event(AppEvent::MiseData(MiseDataEvent {
                    generation: 1,
                    domain: Domain::Tasks,
                    log_entry: None,
                    payload: MisePayload::Tasks(vec![task]),
                }));
                app.handle_event(key(KeyCode::Enter));
                assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
            }
            assert!(app.state.pending_foreground().is_none() && app.state.jobs.is_empty());
        }
    }

    #[test]
    fn review_completed_run_invalidates_only_inflight_embedded_history() {
        let (mut app, _rx) = test_app();
        let task = MiseTask {
            name: "ship".into(),
            history: Some(crate::mise::schema::TaskHistorySummary {
                runs: 17,
                ..Default::default()
            }),
            ..Default::default()
        };
        app.state.domain_states.mark_loading(Domain::Tasks, 1);
        reducer::request_target(&mut app.state, &app.loader, Domain::TaskInfo, "ship");
        app.record_foreground_result(
            &ForegroundRequest::RunTask {
                name: "ship".into(),
                args: vec![],
                force: false,
                scaffold: false,
            },
            0,
            15,
            false,
        );
        let info = |app: &App| {
            AppEvent::MiseData(MiseDataEvent {
                generation: 1,
                domain: Domain::TaskInfo,
                log_entry: Some(request_log(app, Domain::TaskInfo, "ship")),
                payload: MisePayload::TaskInfo {
                    task_name: "ship".into(),
                    task: Box::new(task.clone()),
                },
            })
        };
        app.handle_event(info(&app));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: 1,
            domain: Domain::Tasks,
            log_entry: None,
            payload: MisePayload::Tasks(vec![
                task.clone(),
                MiseTask {
                    name: "test".into(),
                    ..task.clone()
                },
            ]),
        }));
        assert!(app.state.tasks[0].history.is_none());
        assert!(app.state.selected_task().unwrap().history.is_none());
        assert!(app.state.task_info_cache["ship"].history.is_none());
        assert_eq!(app.state.tasks[1].history.as_ref().unwrap().runs, 17);
        reducer::request_target(&mut app.state, &app.loader, Domain::TaskInfo, "ship");
        app.handle_event(info(&app));
        assert_eq!(
            app.state.task_info_cache["ship"]
                .history
                .as_ref()
                .unwrap()
                .runs,
            17
        );
    }

    #[test]
    fn review_version_refresh_uses_the_highlighted_match() {
        let (mut app, _rx) = test_app();
        app.state.overlay = Overlay::RegistryPicker {
            step: RegistryStep::PickVersion {
                tool: "node".into(),
                query: state::TextInput::new("2"),
                selected: 3,
                versions: ["latest", "24", "23", "22", "21"].map(String::from).into(),
            },
        };
        reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::ToolVersions,
            log_entry: Some(request_log(&app, Domain::ToolVersions, "node")),
            payload: MisePayload::ToolVersions {
                tool_name: "node".into(),
                versions: vec!["22".into()],
            },
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(&app.state.overlay,Overlay::RegistryPicker{step:RegistryStep::PickScope{version,..}} if version=="22")
        );
    }
}
