use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use unicode_width::UnicodeWidthStr;

use lazymise::action::{
    ConfigSubView, Domain, EnvFilter, EnvSubView, FocusArea, LogPanelMode, Panel, ScreenMode,
    TaskSubView, ToastLevel, ToolScope, ToolSubView,
};
use lazymise::app::keymap::PendingChord;
use lazymise::app::state::{
    EnvFormFocus, EnvFormMode, InstallScope, LastTask, Overlay, RegistryStep,
};
use lazymise::app::{App, ForegroundRequest};
use lazymise::cli::Cli;
use lazymise::events::{
    AppEvent, CommandLogEntry, CommandSource, JobId, JobOutputLine, JobRecord, JobStatus,
    MiseDataEvent, MisePayload, RunnerEvent,
};
use lazymise::mise::schema::{
    AuditReport, ConfigExplainItem, ConfigFileEntry, DaemonEntry, DepEntry, DoctorReport,
    DoctorShell, EnvExtendedEntry, MiseTask, MiseToolEntry, MiseToolSource, OutdatedEntry,
    RegistryEntry, SettingEntry, TaskCacheConfig, TaskHistoryEntry, TaskHistorySummary,
    TaskUsageSpec, ToolDetail, TrustEntry, UsageArg, UsageCmd, UsageFlag, Vulnerability,
};
use lazymise::model::template::WorkspaceTemplate;
use lazymise::ui;
use lazymise::ui::layout::LayoutMap;
use lazymise::ui::theme::{ColorCapability, Palette, detect_color_capability_from};

#[allow(clippy::disallowed_methods)]
fn run_isolated() -> bool {
    use std::{fs, process::Command};
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    if std::env::var("LAZYMISE_E2E_CHILD").as_deref() == Ok(test) {
        assert_eq!(
            PathBuf::from(std::env::var_os("PATH").unwrap()),
            std::env::current_dir().unwrap()
        );
        return false;
    }
    static NEXT_DIR_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = NEXT_DIR_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "lm-{}-{}-{}",
        std::process::id(),
        seq,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let root = dir.canonicalize().unwrap();
    let script = root.join("mise");
    fs::write(
        &script,
        r#"#!/bin/sh
case " $* " in
    *" run long "*|*" run build "*|*" install "*) echo "ready $*"; PATH=/bin:/usr/bin; exec sleep 10 ;;
    *" set --file "*) for arg in "$@"; do last=$arg; done; printf '%s\n' "$last" > saved-env ;;
    *" audit --json "*) echo audit >> audits; exit 7 ;;
    *" -E bad-config config ls "*) echo 'mise.toml:3: API_TOKEN="private-fixture"' >&2; exit 9 ;;
    *" -E bad-json config ls "*) echo '"API_TOKEN=private-fixture"' ;;
    *" -E bad-env env --json-extended "*|*" -E bad-path env --paths "*|*" -E bad-redacted env --redacted "*) echo "API_TOKEN=private-fixture" >&2; exit 9 ;;
    *" -E bad-output env --redacted "*) echo '"API_TOKEN=private-fixture"' ;;
    *" -E bad-"*" env --paths "*) exit 0 ;;
    *" -E bad-"*) echo '{}' ;;
    *" -E partial vars --json "*) echo "API_TOKEN=private-fixture" >&2; exit 7 ;;
    *" -E partial trust --show "*) echo "API_TOKEN=private-fixture" >&2; exit 7 ;;
    *" -E partial config ls "*) printf '[]\n' ;;
    *" -E partial env --paths "*) exit 0 ;;
    *" -E partial env "*) printf '{}\n' ;;
    *" tasks info replay --json "*) echo '{"name":"replay"}' ;;
    *" tasks info new --json "*) echo '{"name":"new","source":"global.toml"}' ;;
    *" run replay -- --password "*) exit 0 ;;
    *" run replay "*|*" run --force replay "*)
        { pwd -P; printf '%s\n' "$@"; } >> calls
        for arg in "$@"; do
            case "$arg" in
                --ignored) exit 101 ;;
                --other) exit 7 ;;
            esac
        done
        ;;
    *" run "*) { pwd -P; printf '%s\n' "$@"; } >> calls ;;
    *" -E empty deps --list "*) echo 'No deps providers found' ;;
    *" -E empty "*"env --redacted"*) printf '{}\n' ;;
    *" -E empty "*) printf '[]\n' ;;
    *" env --json-extended "*) read -r pair < saved-env || exit 7; printf '{"%s":{"value":"%s"}}\n' "${pair%%=*}" "${pair#*=}" ;;
    *" env --redacted "*|*" vars --json "*) [ -f saved-env ] || exit 7; printf '{}\n' ;;
    *" env --paths "*) [ -f saved-env ] || exit 7 ;;
    *) exit 7 ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .current_dir(&root)
        .env_clear()
        .env("LAZYMISE_E2E_CHILD", test)
        .env("PATH", &root)
        .env("HOME", &root)
        .env("TMPDIR", &root)
        .env("EDITOR", "code --wait")
        .env("LAZYMISE_STATS_PATH", root.join("usage.json"))
        .env("LAZYMISE_NO_STATS", "0")
        .output()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(output.status.success(), "{output:?}");
    true
}

fn assert_run(app: &App, rx: &mpsc::Receiver<AppEvent>, task: &str, expected: &[&str]) {
    assert_run_with_status(app, rx, task, expected, 0);
}

#[allow(clippy::disallowed_methods)]
fn assert_run_with_status(
    app: &App,
    rx: &mpsc::Receiver<AppEvent>,
    task: &str,
    expected: &[&str],
    expected_exit: i32,
) {
    let id = app.state.latest_task_job[task];
    loop {
        if let AppEvent::Runner(RunnerEvent::Finished {
            job_id,
            exit_code,
            killed,
            ..
        }) = rx.recv_timeout(Duration::from_secs(5)).unwrap()
            && job_id == id
        {
            assert_eq!((exit_code, killed), (expected_exit, false));
            break;
        }
    }
    let cwd = app.state.workdir.to_str().unwrap();
    let mut invocation = vec![cwd, "-C", cwd];
    invocation.extend_from_slice(expected);
    let calls = std::fs::read_to_string("calls").unwrap();
    assert_eq!(calls.lines().collect::<Vec<_>>(), invocation);
    std::fs::remove_file("calls").unwrap();
}

fn make_offline_app(initial_panel: Panel) -> (App, mpsc::Receiver<AppEvent>) {
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(std::env::current_dir().unwrap(), None, initial_panel, tx);
    app.state
        .stats
        .enable_persistence(lazymise::stats::default_stats_path().unwrap())
        .unwrap();
    let next = app.loader.next_generation();
    app.state.generation = next;
    app.state.domain_states.clear_loading();
    app.state.toasts.clear();
    (app, rx)
}

fn key(code: KeyCode) -> AppEvent {
    AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> AppEvent {
    AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn send_str(app: &mut App, s: &str) {
    for ch in s.chars() {
        app.handle_event(key(KeyCode::Char(ch)));
    }
}

fn click(col: u16, row: u16) -> AppEvent {
    AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn wheel_down(col: u16, row: u16) -> AppEvent {
    AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn render_frame(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| ui::render(frame, &mut app.state, &mut app.layout_map))
        .unwrap();
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        let mut x = 0u16;
        while x < width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            let step = UnicodeWidthStr::width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        out.push('\n');
    }
    out
}

fn seed_full_workspace(app: &mut App) {
    let gen_id = app.state.generation;
    let workdir = app.state.workdir.clone();

    // 1. Tasks (including Chinese/Emoji, hidden, monorepo, and usage_spec)
    let tasks = vec![
        MiseTask {
            name: "check".into(),
            description: "Run tidy, tests, and clippy".into(),
            tags: vec!["ci".into()],
            cache: Some(TaskCacheConfig::Bool(true)),
            depends: vec![json!("tidy"), json!("test")],
            run: vec!["cargo test && cargo clippy".into()],
            history: Some(TaskHistorySummary {
                task: "check".into(),
                runs: 8,
                failures: 0,
                median_ms: Some(920),
                last_ms: Some(850),
                last_status: Some("ok".into()),
                last_started_at: Some("2026-11-26T10:00:00Z".into()),
            }),
            ..Default::default()
        },
        MiseTask {
            name: "deploy".into(),
            description: "Deploy service with required target".into(),
            run: vec!["echo deploying".into()],
            usage: "arg \"<env>\" help=\"Target env\"".into(),
            usage_spec: Some(TaskUsageSpec {
                name: "deploy".into(),
                bin: "deploy".into(),
                cmd: UsageCmd {
                    args: vec![UsageArg {
                        name: "env".into(),
                        usage: "<env>".into(),
                        help: Some("Target environment".into()),
                        required: true,
                        var: false,
                        default: None,
                        choices: vec![],
                    }],
                    flags: vec![UsageFlag {
                        name: "dry-run".into(),
                        usage: "--dry-run".into(),
                        help: Some("Dry run mode".into()),
                        long: vec!["dry-run".into()],
                        short: vec!["n".into()],
                        required: false,
                        arg: None,
                        negate: None,
                        default: None,
                    }],
                    help: None,
                    examples: vec![],
                },
            }),
            ..Default::default()
        },
        MiseTask {
            name: "exp:中文构建🚀".into(),
            description: "宽字符测试任务".into(),
            run: vec!["echo 你好世界".into()],
            ..Default::default()
        },
        MiseTask {
            name: "_secret_clean".into(),
            description: "Hidden cleanup task".into(),
            hide: true,
            run: vec!["rm -rf tmp".into()],
            ..Default::default()
        },
        MiseTask {
            name: "//packages/web:dev".into(),
            description: "Monorepo web dev server".into(),
            run: vec!["npm run dev".into()],
            ..Default::default()
        },
    ];
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(tasks),
        log_entry: Some(CommandLogEntry {
            id: 1,
            timestamp: std::time::SystemTime::now(),
            source: CommandSource::Internal,
            command: "mise tasks ls --json".into(),
            job_id: None,
            status: JobStatus::Success { duration_ms: 18 },
            summary: Some("5 tasks".into()),
        }),
    }));

    app.state.task_deps_cache.insert(
        "check".into(),
        vec!["check".into(), "├─ tidy".into(), "└─ test".into()],
    );
    app.state.task_history_cache.insert(
        "check".into(),
        vec![TaskHistoryEntry {
            task: "check".into(),
            args: vec![],
            started_at: "2026-11-26 10:00:00".into(),
            duration_ms: 850,
            status: "ok".into(),
            exit_code: Some(0),
        }],
    );

    // 2. Tools + Outdated + Audit + Registry + LockDryRun + ToolDetail
    let mut raw_tools = BTreeMap::new();
    raw_tools.insert(
        "rust".into(),
        vec![MiseToolEntry {
            version: "1.90.0".into(),
            requested_version: Some("stable".into()),
            source: Some(MiseToolSource {
                kind: Some("mise.toml".into()),
                path: Some(workdir.join("mise.toml").display().to_string()),
            }),
            installed: true,
            active: true,
            ..Default::default()
        }],
    );
    raw_tools.insert(
        "node".into(),
        vec![MiseToolEntry {
            version: "22.1.0".into(),
            requested_version: Some("22".into()),
            source: Some(MiseToolSource {
                kind: Some("mise.toml".into()),
                path: Some(workdir.join("mise.toml").display().to_string()),
            }),
            installed: true,
            active: true,
            ..Default::default()
        }],
    );
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Tools,
        payload: MisePayload::Tools(raw_tools),
        log_entry: None,
    }));

    let mut outdated = BTreeMap::new();
    outdated.insert(
        "node".into(),
        OutdatedEntry {
            name: "node".into(),
            requested: Some("22".into()),
            current: Some("22.1.0".into()),
            latest: "22.14.0".into(),
            release_url: Some("https://nodejs.org/en/blog".into()),
            ..Default::default()
        },
    );
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Outdated,
        payload: MisePayload::Outdated(outdated),
        log_entry: None,
    }));

    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Audit,
        payload: MisePayload::Audit(AuditReport {
            vulnerabilities: vec![Vulnerability {
                tool: "node".into(),
                version: "22.1.0".into(),
                id: "CVE-2026-9999".into(),
                severity: Some("HIGH".into()),
                summary: "Demo vulnerability".into(),
                fixed: vec!["22.14.0".into()],
                ..Default::default()
            }],
            unchecked: vec![],
        }),
        log_entry: None,
    }));

    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Registry,
        payload: MisePayload::Registry(vec![
            RegistryEntry {
                short: "ripgrep".into(),
                backends: vec!["aqua:BurntSushi/ripgrep".into()],
                bins: vec!["rg".into()],
                description: Some("Fast search tool".into()),
                aliases: vec!["rg".into()],
            },
            RegistryEntry {
                short: "fd".into(),
                backends: vec!["aqua:sharkdp/fd".into()],
                bins: vec!["fd".into()],
                description: Some("Simple fast alternative to find".into()),
                aliases: vec![],
            },
        ]),
        log_entry: None,
    }));

    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::LockDryRun,
        payload: MisePayload::LockDryRun("+ [tools.node]\n+ version = \"22.1.0\"".into()),
        log_entry: None,
    }));
    app.state.tools_vm.details_cache.insert(
        "node".into(),
        ToolDetail {
            backend: Some("core:node".into()),
            description: Some("Node.js JavaScript runtime".into()),
            url: Some("https://nodejs.org".into()),
            ..Default::default()
        },
    );

    // 3. Env (normal + sensitive + officially redacted + PATH + vars)
    let mut env_ext = BTreeMap::new();
    env_ext.insert(
        "OUT_DIR".into(),
        EnvExtendedEntry {
            value: "/tmp/outputs".into(),
            source: Some(workdir.join("mise.toml").display().to_string()),
            tool: None,
        },
    );
    env_ext.insert(
        "API_TOKEN".into(),
        EnvExtendedEntry {
            value: "secret-token-xyz".into(),
            source: Some(workdir.join("mise.local.toml").display().to_string()),
            tool: None,
        },
    );
    let mut redacted = BTreeSet::new();
    redacted.insert("API_TOKEN".into());
    let mut vars = BTreeMap::new();
    vars.insert("project".into(), json!("lazymise"));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Env,
        payload: MisePayload::Env {
            extended: env_ext,
            redacted_keys: redacted,
            paths: vec!["/usr/bin".into(), "/nonexistent-lazymise-path".into()],
            vars,
        },
        log_entry: None,
    }));

    // 4. Config + Trust + Explain + Doctor + Settings + Daemons + Deps + Templates
    let cfg_path = workdir.join("mise.toml").display().to_string();
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Config,
        payload: MisePayload::Config {
            files: vec![ConfigFileEntry {
                path: cfg_path.clone(),
                tools: vec!["rust".into(), "node".into()],
                is_override: false,
            }],
            trust: vec![TrustEntry {
                path: cfg_path,
                trusted: true,
                raw_status: "trusted".into(),
            }],
        },
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::ConfigExplain,
        payload: MisePayload::ConfigExplain(vec![ConfigExplainItem {
            key: "legacy_flag".into(),
            line: 2,
            deprecated: true,
            known: true,
            suggestion: Some("tools".into()),
            ..Default::default()
        }]),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Doctor,
        payload: MisePayload::Doctor(Box::new(DoctorReport {
            activated: true,
            version: "2026.11.13".into(),
            shell: Some(DoctorShell {
                name: "zsh".into(),
                version: "5.9".into(),
            }),
            warnings: vec!["Sample warning".into()],
            errors: vec![],
            shims_on_path: true,
            ..Default::default()
        })),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Settings,
        payload: MisePayload::Settings(vec![SettingEntry {
            key: "experimental".into(),
            value: json!(true),
            kind: "bool".into(),
            description: "Enable experimental features".into(),
            source: None,
        }]),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Daemons,
        payload: MisePayload::Daemons(vec![DaemonEntry {
            name: "postgres".into(),
            status: "running".into(),
            pid: Some(12345),
            url: Some("postgres://localhost:5432".into()),
            ..Default::default()
        }]),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Deps,
        payload: MisePayload::Deps(vec![DepEntry {
            name: "cargo".into(),
            status: "fresh".into(),
            detail: "Cargo.lock synced".into(),
        }]),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Templates,
        payload: MisePayload::Templates(vec![WorkspaceTemplate {
            name: "rust-cli".into(),
            path: PathBuf::from("/tmp/templates/rust-cli"),
            files: vec!["mise.toml".into(), "Cargo.toml".into()],
            mise_toml_preview: "[tools]\nrust = \"stable\"\n".into(),
        }]),
        log_entry: None,
    }));

    // Clear startup toasts from Audit so subsequent assertions are deterministic
    app.state.toasts.clear();
}

#[test]
fn e2e_five_panels_subviews_zoom_narrow_and_cjk_render() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);

    // Wide 140x40 render on Tasks
    let frame_tasks = render_frame(&mut app, 140, 40);
    assert!(frame_tasks.contains("lazymise"));
    assert!(frame_tasks.contains("[1] TASKS"));
    assert!(frame_tasks.contains("[2] TOOLS"));
    assert!(frame_tasks.contains("[3] ENV"));
    assert!(frame_tasks.contains("[4] CONFIG & HEALTH"));
    assert!(frame_tasks.contains("[5] COMMAND LOG & JOBS"));
    assert!(frame_tasks.contains("中文构建"));
    assert!(!app.layout_map.is_narrow);

    // Switch through Tasks sub-views via `]` / `[`
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.task_subview, TaskSubView::Output);
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.task_subview, TaskSubView::Deps);
    let deps_frame = render_frame(&mut app, 140, 40);
    assert!(deps_frame.contains("tidy"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.task_subview, TaskSubView::History);
    let hist_frame = render_frame(&mut app, 140, 40);
    assert!(hist_frame.contains("RECENT EXECUTIONS"));

    // Tools panel (`2`): Scope cycle + Outdated/Audit/Lock subviews
    app.handle_event(key(KeyCode::Char('2')));
    assert_eq!(app.state.active_panel, Panel::Tools);
    let tools_frame = render_frame(&mut app, 140, 40);
    assert!(tools_frame.contains("node"));
    assert!(tools_frame.contains("22.14.0"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.tool_subview, ToolSubView::Outdated);
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.tool_subview, ToolSubView::Audit);
    let audit_frame = render_frame(&mut app, 140, 40);
    assert!(audit_frame.contains("CVE-2026-9999"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.tool_subview, ToolSubView::Lock);
    let lock_frame = render_frame(&mut app, 140, 40);
    assert!(lock_frame.contains("[tools.node]"));
    app.handle_event(key(KeyCode::Char('f')));
    assert_eq!(app.state.tool_scope, ToolScope::Active);

    // Env panel (`3`): secret masked by default, `S` reveals with 30s countdown, `PATH` and `Vars`
    app.handle_event(key(KeyCode::Char('3')));
    assert_eq!(app.state.active_panel, Panel::Env);
    // Select API_TOKEN (sorted alphabetically first)
    let env_masked = render_frame(&mut app, 140, 40);
    assert!(env_masked.contains("API_TOKEN"));
    assert!(!env_masked.contains("secret-token-xyz"));
    app.handle_event(key(KeyCode::Char('S')));
    let env_revealed = render_frame(&mut app, 140, 40);
    assert!(env_revealed.contains("secret-token-xyz"));
    assert!(env_revealed.contains("REVEALED"));
    // Expire reveal via Tick -> re-masks automatically
    app.state
        .revealed_env_keys
        .insert("API_TOKEN".into(), Instant::now() - Duration::from_secs(1));
    app.handle_event(AppEvent::Tick);
    assert!(!app.state.is_env_revealed("API_TOKEN"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.env_subview, EnvSubView::Paths);
    let paths_frame = render_frame(&mut app, 140, 40);
    assert!(paths_frame.contains("MISSING"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.env_subview, EnvSubView::Vars);
    let vars_frame = render_frame(&mut app, 140, 40);
    assert!(vars_frame.contains("lazymise"));
    app.handle_event(key(KeyCode::Char('f')));
    assert_eq!(app.state.env_filter, EnvFilter::Project);

    // Config panel (`4`): File & Explain, Doctor, Settings, Daemons & Deps
    app.handle_event(key(KeyCode::Char('4')));
    assert_eq!(app.state.active_panel, Panel::Config);
    let cfg_frame = render_frame(&mut app, 140, 40);
    assert!(cfg_frame.contains("DEPRECATED"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.config_subview, ConfigSubView::Doctor);
    let doc_frame = render_frame(&mut app, 140, 40);
    assert!(doc_frame.contains("Sample warning"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.config_subview, ConfigSubView::Settings);
    let set_frame = render_frame(&mut app, 140, 40);
    assert!(set_frame.contains("experimental"));
    app.handle_event(key(KeyCode::Char(']')));
    assert_eq!(app.state.config_subview, ConfigSubView::Services);
    let svc_frame = render_frame(&mut app, 140, 40);
    assert!(svc_frame.contains("postgres"));
    assert!(svc_frame.contains("cargo"));

    // Zoom cycle `+` / `_` and Log drawer `@`
    app.handle_event(key(KeyCode::Char('+')));
    assert_eq!(app.state.screen_mode, ScreenMode::Half);
    assert!(render_frame(&mut app, 140, 40).contains("ZOOM:HALF"));
    app.handle_event(key(KeyCode::Char('+')));
    assert_eq!(app.state.screen_mode, ScreenMode::Full);
    assert!(render_frame(&mut app, 140, 40).contains("ZOOM:FULL"));
    app.handle_event(key(KeyCode::Char('_')));
    app.handle_event(key(KeyCode::Char('_')));
    assert_eq!(app.state.screen_mode, ScreenMode::Normal);

    app.handle_event(key(KeyCode::Char('@')));
    assert_eq!(app.state.log_mode, LogPanelMode::Expanded);
    app.handle_event(key(KeyCode::Char('@')));
    assert_eq!(app.state.log_mode, LogPanelMode::Hidden);
    app.handle_event(key(KeyCode::Char('@')));
    assert_eq!(app.state.log_mode, LogPanelMode::Compact);

    // Narrow 80x24 degradation and tiny 40x10 safety
    let narrow = render_frame(&mut app, 80, 24);
    assert!(app.layout_map.is_narrow);
    assert!(narrow.contains("LIST ←→ detail"));
    assert_eq!(app.layout_map.header_panels.len(), 5);

    let tiny = render_frame(&mut app, 40, 10);
    assert!(tiny.contains("[1]"));
}

#[test]
#[allow(clippy::disallowed_methods)]
fn e2e_overlays_help_context_palette_registry_args_env_and_generate() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);

    // 1. `?` Help search + Enter executes action directly
    app.handle_event(key(KeyCode::Char('?')));
    send_str(&mut app, "zoom");
    let help_frame = render_frame(&mut app, 140, 40);
    assert!(help_frame.contains("Keybindings Help"));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::None));
    assert_eq!(app.state.screen_mode, ScreenMode::Half);
    app.handle_event(key(KeyCode::Char('_')));

    // 2. `x` Context Menu -> shortcut key or Enter
    app.handle_event(key(KeyCode::Char('x')));
    let menu_frame = render_frame(&mut app, 140, 40);
    assert!(menu_frame.contains("TASKS ACTIONS"));
    app.handle_event(key(KeyCode::Char('H')));
    assert!(app.state.show_hidden_tasks);

    // 3. `:` / `Ctrl-p` Command Palette
    app.handle_event(ctrl('p'));
    send_str(&mut app, "doctor");
    let pal_frame = render_frame(&mut app, 140, 40);
    assert!(pal_frame.contains("Command Palette"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.state.active_panel, Panel::Config);
    assert_eq!(app.state.config_subview, ConfigSubView::Doctor);

    // 4. `E` MISE_ENV Profile Switcher
    app.handle_event(key(KeyCode::Char('E')));
    send_str(&mut app, "staging,local");
    let prof_frame = render_frame(&mut app, 140, 40);
    assert!(prof_frame.contains("staging,local"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.state.profile.as_deref(), Some("staging,local"));
    // Re-seed under the newly bumped generation
    seed_full_workspace(&mut app);

    // 5. Tools `a` Registry 3-step search -> version -> scope -> Confirm command preview
    app.handle_event(key(KeyCode::Char('2')));
    app.handle_event(key(KeyCode::Char('a')));
    send_str(&mut app, "rg");
    let reg_frame = render_frame(&mut app, 140, 40);
    assert!(reg_frame.contains("ripgrep"));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::RegistryPicker {
            step: RegistryStep::PickVersion { .. },
            ..
        }
    ));
    // Simulate async `mise ls-remote ripgrep` arrival
    let gen_id = app.state.generation;
    let lazymise::app::state::DomainLoadState::Loading {
        request_id: Some(id),
        ..
    } = *app
        .state
        .domain_states
        .get_target(Domain::ToolVersions, Some("ripgrep"))
    else {
        panic!("missing version request")
    };
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::ToolVersions,
        payload: MisePayload::ToolVersions {
            tool_name: "ripgrep".into(),
            versions: vec!["14.0.0".into(), "14.1.1".into()],
        },
        log_entry: Some(CommandLogEntry {
            id,
            timestamp: std::time::SystemTime::now(),
            source: CommandSource::Internal,
            command: "mise ls-remote ripgrep".into(),
            job_id: None,
            status: JobStatus::Success { duration_ms: 1 },
            summary: None,
        }),
    }));
    let ver_frame = render_frame(&mut app, 140, 40);
    assert!(ver_frame.contains("14.1.1"));
    app.handle_event(key(KeyCode::Down)); // pick 14.1.1
    app.handle_event(key(KeyCode::Enter)); // -> PickScope
    app.handle_event(key(KeyCode::Down)); // pick Global (-g)
    app.handle_event(key(KeyCode::Enter)); // -> Confirm
    let confirm_frame = render_frame(&mut app, 140, 40);
    assert!(confirm_frame.contains("mise -E staging,local use -g ripgrep@14.1.1"));
    app.handle_event(key(KeyCode::Esc));

    // 6. Tasks `A` usage_spec form validation & command building
    app.handle_event(key(KeyCode::Char('1')));
    // Select `deploy` task
    let deploy_idx = app
        .state
        .task_rows
        .iter()
        .position(|r| r.as_task().is_some_and(|t| t.name == "deploy"))
        .expect("deploy task row exists");
    app.state.list_states.tasks.select(Some(deploy_idx));
    // Pressing Enter on task with required usage_spec auto-opens TaskArgsForm
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
    let args_frame = render_frame(&mut app, 140, 40);
    assert!(args_frame.contains("Run Task `deploy`"));
    // Pressing Enter with empty required field warns & stays open
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
    assert_eq!(
        app.state.active_toast().map(|t| t.level),
        Some(ToastLevel::Warning)
    );
    // Fill required arg `env = prod`, toggle `--force`, submit -> runs in background without leaving TUI
    send_str(&mut app, "prod");
    app.handle_event(ctrl('f'));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::None));
    assert!(app.state.pending_foreground().is_none());
    assert!(app.state.jobs.values().any(|j| {
        j.task_name.as_deref() == Some("deploy")
            && j.command_display.contains("run --force deploy -- prod")
    }));
    let running_frame = render_frame(&mut app, 140, 40);
    let top_header = running_frame.lines().next().unwrap_or("");
    assert!(top_header.contains("[⠋ deploy "));
    assert_run(
        &app,
        &rx,
        "deploy",
        &[
            "-E",
            "staging,local",
            "run",
            "--force",
            "deploy",
            "--",
            "prod",
        ],
    );

    app.handle_event(key(KeyCode::Char('4')));
    app.state.tasks.push(MiseTask {
        name: "new".into(),
        global: true,
        ..Default::default()
    });
    app.handle_event(key(KeyCode::Char('g')));
    let gen_frame = render_frame(&mut app, 140, 40);
    assert!(gen_frame.contains("mise generate config"));
    assert!(gen_frame.contains("template: rust-cli"));
    // Move to last item (`template: rust-cli`) -> opens TemplateScaffold with live preview
    app.handle_event(key(KeyCode::Char('k'))); // wraps to last
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::TemplateScaffold { .. }
    ));
    let scaffold_frame = render_frame(&mut app, 140, 40);
    assert!(scaffold_frame.contains("New Workspace from Template"));
    assert!(scaffold_frame.contains("rust-cli"));
    assert!(scaffold_frame.contains("Cargo.toml"));
    send_str(&mut app, "my-app");
    let ready_frame = render_frame(&mut app, 320, 40);
    let expected = format!(
        "mise -C {} -E staging,local run new -- rust-cli my-app",
        app.state.workdir.display()
    );
    assert!(ready_frame.contains(&expected));
    let (tx, inputs) = mpsc::channel();
    tx.send(key(KeyCode::Enter)).unwrap();
    app.handle_batch(key(KeyCode::Enter), &inputs);
    assert!(
        matches!(&app.state.overlay, Overlay::Confirm { command_preview, detail, .. }
        if command_preview == &expected && detail.contains(app.state.workdir.join("my-app").to_str().unwrap()))
    );
    assert!(app.state.dirty);
    assert!(render_frame(&mut app, 40, 10).contains("Enlarge terminal"));
    for code in [KeyCode::Enter, KeyCode::Char('y')] {
        app.handle_event(key(code));
        assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
    }
    assert!(render_frame(&mut app, 320, 40).contains("Exact command to execute"));
    let (outputs, events) = mpsc::channel();
    for _ in 0..32 {
        outputs.send(AppEvent::Tick).unwrap();
    }
    app.handle_batch(AppEvent::Tick, &events);
    assert!(events.try_recv().is_err());
    assert!(!std::path::Path::new("calls").exists());
    assert!(
        app.state
            .jobs
            .values()
            .all(|job| job.task_name.as_deref() != Some("new"))
    );
    app.handle_event(inputs.try_recv().unwrap());
    assert!(matches!(app.state.overlay, Overlay::None));
    assert!(app.state.jobs.values().any(|j| {
        j.task_name.as_deref() == Some("new")
            && j.command_display.contains("run new -- rust-cli my-app")
    }));
    assert_run(
        &app,
        &rx,
        "new",
        &[
            "-E",
            "staging,local",
            "run",
            "new",
            "--",
            "rust-cli",
            "my-app",
        ],
    );
}

#[test]
fn e2e_streamlined_modals_template_scaffold_args_env_profile_registry_and_filter() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);

    // Seed global `new` task + multiple templates + choice-based task
    let gen_id = app.state.generation;
    let mut tasks = app.state.tasks.clone();
    tasks.push(MiseTask {
        name: "new".into(),
        description: "Scaffold a new project workspace".into(),
        global: true,
        ..Default::default()
    });
    tasks.push(MiseTask {
        name: "release".into(),
        description: "Release with choices and bool flag".into(),
        usage: "arg \"<channel>\"\nflag \"--dry-run\"".into(),
        usage_spec: Some(TaskUsageSpec {
            name: "release".into(),
            bin: "release".into(),
            cmd: UsageCmd {
                args: vec![UsageArg {
                    name: "channel".into(),
                    usage: "<channel>".into(),
                    help: Some("Release channel".into()),
                    required: true,
                    var: false,
                    default: Some("beta".into()),
                    choices: vec!["alpha".into(), "beta".into(), "stable".into()],
                }],
                flags: vec![UsageFlag {
                    name: "dry-run".into(),
                    usage: "--dry-run".into(),
                    help: Some("Simulate release".into()),
                    long: vec!["dry-run".into()],
                    short: vec![],
                    required: false,
                    arg: None,
                    negate: None,
                    default: None,
                }],
                help: None,
                examples: vec![],
            },
        }),
        ..Default::default()
    });
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(tasks),
        log_entry: None,
    }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Templates,
        payload: MisePayload::Templates(vec![
            WorkspaceTemplate {
                name: "monorepo".into(),
                path: PathBuf::from("/tmp/templates/monorepo"),
                files: vec!["mise.toml".into(), "packages/README.md".into()],
                mise_toml_preview: "[tools]\nrust = \"stable\"\n".into(),
            },
            WorkspaceTemplate {
                name: "research".into(),
                path: PathBuf::from("/tmp/templates/research"),
                files: vec!["mise.toml".into(), "experiments/README.md".into()],
                mise_toml_preview: "[tools]\npython = \"3.12\"\n".into(),
            },
        ]),
        log_entry: None,
    }));

    // 1. Running global `new` task opens TemplateScaffold directly; ↓ switches template while typing works simultaneously
    app.state.collapsed_groups.remove("[global]");
    app.state.rebuild_task_rows();
    let new_idx = app
        .state
        .task_rows
        .iter()
        .position(|r| r.as_task().is_some_and(|t| t.name == "new"))
        .expect("new task row exists");
    app.state.list_states.tasks.select(Some(new_idx));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::TemplateScaffold {
            selected_template: 0,
            ..
        }
    ));
    app.handle_event(key(KeyCode::Down)); // switch to `research`
    assert!(matches!(
        app.state.overlay,
        Overlay::TemplateScaffold {
            selected_template: 1,
            ..
        }
    ));
    send_str(&mut app, "noisy-opt");
    let tpl_frame = render_frame(&mut app, 320, 32);
    assert!(tpl_frame.contains("noisy-opt/"));
    assert!(tpl_frame.contains("├── experiments/"));
    assert!(tpl_frame.contains(&format!(
        "mise -C {} run new -- research noisy-opt",
        app.state.workdir.display()
    )));
    // Invalid slash name keeps modal open with warning
    send_str(&mut app, "/bad");
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::TemplateScaffold { .. }
    ));
    app.handle_event(key(KeyCode::Esc));

    // 2. TaskArgsForm: Choice picker (←/→) + Bool toggle (Space) emit clean CLI args without typing
    let rel_idx = app
        .state
        .task_rows
        .iter()
        .position(|r| r.as_task().is_some_and(|t| t.name == "release"))
        .expect("release task row exists");
    app.state.list_states.tasks.select(Some(rel_idx));
    app.handle_event(key(KeyCode::Enter));
    let rel_frame = render_frame(&mut app, 120, 32);
    assert!(rel_frame.contains("◀ beta ▶"));
    assert!(rel_frame.contains("[ ] off"));
    app.handle_event(key(KeyCode::Right)); // beta -> stable
    app.handle_event(key(KeyCode::Tab)); // move to --dry-run
    app.handle_event(key(KeyCode::Char(' '))); // enable --dry-run
    let rel_frame2 = render_frame(&mut app, 120, 32);
    assert!(rel_frame2.contains("◀ stable ▶"));
    assert!(rel_frame2.contains("[✓] enabled"));
    assert!(rel_frame2.contains("mise run release -- stable --dry-run"));
    app.handle_event(key(KeyCode::Enter));
    assert!(app.state.jobs.values().any(|j| {
        j.task_name.as_deref() == Some("release")
            && j.command_display
                .contains("run release -- stable --dry-run")
    }));
    assert_run(
        &app,
        &rx,
        "release",
        &["run", "release", "--", "stable", "--dry-run"],
    );

    // 3. EnvSetForm: editing API_TOKEN auto-selects `mise.local.toml` and skips locked KEY; adding secret auto-routes to mise.local.toml
    app.handle_event(key(KeyCode::Char('3')));
    app.handle_event(key(KeyCode::Char('e'))); // edit API_TOKEN (source: mise.local.toml)
    assert!(matches!(
        app.state.overlay,
        Overlay::EnvSetForm {
            target_idx: Some(1),
            focus: EnvFormFocus::Value,
            mode: EnvFormMode::Edit { .. },
            ..
        }
    ));
    app.handle_event(key(KeyCode::Tab)); // Value -> TargetFile
    app.handle_event(key(KeyCode::Tab)); // TargetFile -> Value (skips locked KEY)
    assert!(matches!(
        app.state.overlay,
        Overlay::EnvSetForm {
            focus: EnvFormFocus::Value,
            ..
        }
    ));
    app.handle_event(key(KeyCode::Esc));

    app.handle_event(key(KeyCode::Char('a'))); // add new var
    send_str(&mut app, "OPENAI_API_KEY");
    // Sensitive key automatically targets mise.local.toml (index 1)
    assert!(matches!(
        app.state.overlay,
        Overlay::EnvSetForm {
            target_idx: Some(1),
            ..
        }
    ));
    // Pressing Enter on KEY with empty VALUE smoothly advances to VALUE
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::EnvSetForm {
            focus: EnvFormFocus::Value,
            ..
        }
    ));
    app.handle_event(key(KeyCode::Esc));

    // 4. ProfileSwitcher: typing filters candidates live and Enter applies matched candidate
    app.state.overlay = Overlay::ProfileSwitcher {
        candidates: vec!["default".into(), "dev".into(), "prod".into()],
        input: lazymise::app::state::TextInput::default(),
        selected: 0,
    };
    send_str(&mut app, "pr");
    let pf_frame = render_frame(&mut app, 120, 32);
    assert!(pf_frame.contains("prod"));
    assert!(!pf_frame.contains("mise.prod.toml"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.state.profile.as_deref(), Some("prod"));
    assert!(app.state.task_rows.is_empty());
    assert!(app.state.tools_vm.rows.is_empty());
    assert!(app.state.config_vm.rows.is_empty());
    assert!(app.state.config_vm.trust_entries.is_empty());
    seed_full_workspace(&mut app);

    // 5. RegistryPicker: Esc from PickScope goes back to PickVersion (not SearchTool)
    app.state.overlay = Overlay::RegistryPicker {
        step: RegistryStep::PickScope {
            tool: "ripgrep".into(),
            version: "14.1.1".into(),
            versions: vec!["latest".into(), "14.1.1".into()],
            scope: InstallScope::Project,
        },
    };
    app.handle_event(key(KeyCode::Esc));
    assert!(matches!(
        app.state.overlay,
        Overlay::RegistryPicker {
            step: RegistryStep::PickVersion {
                ref tool,
                selected: 1,
                ..
            },
        } if tool == "ripgrep"
    ));
    app.handle_event(key(KeyCode::Esc));
    app.handle_event(key(KeyCode::Esc));

    // 6. Filter bar allows ↑/↓ live cursor navigation while typing
    app.handle_event(key(KeyCode::Char('1')));
    app.handle_event(key(KeyCode::Char('/')));
    assert!(matches!(
        app.state.overlay,
        Overlay::Filter {
            panel: Panel::Tasks,
            ..
        }
    ));
    let first = app
        .state
        .task_rows
        .iter()
        .position(|row| row.as_task().is_some_and(|t| t.name == "check"))
        .unwrap();
    app.state.list_states.tasks.select(Some(first));
    app.state.task_subview = TaskSubView::History;
    app.handle_event(key(KeyCode::Down));
    assert_eq!(app.state.list_states.tasks.selected(), Some(first + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "deploy");
    assert!(app.state.is_domain_loading(Domain::TaskHistory));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::None));
    assert_eq!(app.state.selected_task().unwrap().name, "deploy");

    render_frame(&mut app, 140, 40);
    app.handle_event(key(KeyCode::Char(';')));
    assert!(matches!(
        app.state.overlay,
        Overlay::JumpHints { prefix: None }
    ));
    let jump_frame = render_frame(&mut app, 140, 40);
    assert!(jump_frame.contains("; JUMP"));
    assert!(jump_frame.contains("[a]"));
    assert!(jump_frame.contains("[s]"));
    assert!(jump_frame.contains("[d]"));
    assert!(jump_frame.contains("[f]"));
    assert!(jump_frame.contains("[e]"));
    // `;` -> `f` jumps directly to History sub-view & focuses Main
    app.handle_event(key(KeyCode::Char('f')));
    assert!(matches!(app.state.overlay, Overlay::None));
    assert_eq!(app.state.task_subview, TaskSubView::History);
    assert_eq!(app.state.focus, FocusArea::Main);
    // `;` -> `2` jumps to Tools, then `;` -> `d` jumps directly to Audit sub-view
    app.handle_event(key(KeyCode::Char(';')));
    app.handle_event(key(KeyCode::Char('2')));
    assert_eq!(app.state.active_panel, Panel::Tools);
    render_frame(&mut app, 140, 40);
    app.handle_event(key(KeyCode::Char(';')));
    app.handle_event(key(KeyCode::Char('d')));
    assert_eq!(app.state.tool_subview, ToolSubView::Audit);
    // `;` -> `h` jumps directly to visible row index 1 in the active sidebar list
    render_frame(&mut app, 140, 40);
    app.handle_event(key(KeyCode::Char(';')));
    app.handle_event(key(KeyCode::Char('h')));
    assert_eq!(app.state.focus, FocusArea::Sidebar);
    assert_eq!(app.state.list_states.tools.selected(), Some(1));
    // `;` -> `e` opens ProfileSwitcher directly
    app.handle_event(key(KeyCode::Char(';')));
    app.handle_event(key(KeyCode::Char('e')));
    assert!(matches!(app.state.overlay, Overlay::ProfileSwitcher { .. }));
    app.handle_event(key(KeyCode::Esc));

    // 8. Prefix-free 2-char Avy jump hints when >21 visible rows (e.g. 31 tools on tall screen)
    let mut many_tools = BTreeMap::new();
    for i in 0..31 {
        many_tools.insert(
            format!("tool-{i:02}"),
            vec![MiseToolEntry {
                version: "1.0.0".into(),
                installed: true,
                active: true,
                ..Default::default()
            }],
        );
    }
    let gen_now = app.state.generation;
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_now,
        domain: Domain::Tools,
        payload: MisePayload::Tools(many_tools),
        log_entry: None,
    }));
    render_frame(&mut app, 140, 50);
    app.handle_event(key(KeyCode::Char(';')));
    let wide_jump = render_frame(&mut app, 140, 50);
    assert!(wide_jump.contains("mg"));
    // Press prefix `m` -> narrows live to `; JUMP [m_]`, Backspace returns, `m` + `g` jumps to row 20
    app.handle_event(key(KeyCode::Char('m')));
    assert!(matches!(
        app.state.overlay,
        Overlay::JumpHints { prefix: Some('m') }
    ));
    let narrowed = render_frame(&mut app, 140, 50);
    assert!(narrowed.contains("; JUMP [m_]"));
    app.handle_event(key(KeyCode::Backspace));
    assert!(matches!(
        app.state.overlay,
        Overlay::JumpHints { prefix: None }
    ));
    app.handle_event(key(KeyCode::Char('m')));
    app.handle_event(key(KeyCode::Char('g')));
    assert!(matches!(app.state.overlay, Overlay::None));
    assert_eq!(app.state.list_states.tools.selected(), Some(20));

    // 9. Usage Stats modal via Command Palette (`:` -> "Usage Stats") with Global / Project / Projects scopes
    app.handle_event(key(KeyCode::Char(':')));
    send_str(&mut app, "Usage Stats");
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::UsageStats { .. }));
    let stats_global = render_frame(&mut app, 140, 40);
    assert!(stats_global.contains("Usage Frequency Stats"));
    assert!(stats_global.contains("TOP MISE FEATURES"));
    assert!(stats_global.contains("TOP UI WORKFLOWS"));
    // Switch to CurrentProject (`2`) and Projects (`3`)
    app.handle_event(key(KeyCode::Char('2')));
    let stats_proj = render_frame(&mut app, 140, 40);
    assert!(stats_proj.contains("Project:"));
    app.handle_event(key(KeyCode::Char('3')));
    let stats_all_proj = render_frame(&mut app, 140, 40);
    assert!(stats_all_proj.contains("PROJECTS BY ACTIVITY"));
    app.handle_event(key(KeyCode::Char('1')));
    app.handle_event(key(KeyCode::Char('c')));
    assert!(render_frame(&mut app, 140, 40).contains("all projects"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.state.stats.effective_store().global.total_events, 0);
    app.handle_event(key(KeyCode::Esc));

    // 10. CLI `lazymise stats` subcommand parsing
    let stats_cli =
        Cli::try_parse_from(["lazymise", "stats", "--cwd", "--json", "-n", "5"]).unwrap();
    assert!(matches!(
        stats_cli.command,
        Some(lazymise::cli::Command::Stats {
            cwd: true,
            json: true,
            top: 5,
            ..
        })
    ));
}

#[test]
fn e2e_mouse_layout_map_clicks_hover_wheel_and_overlay_dismiss() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);

    // Render wide frame so LayoutMap holds real coordinates
    render_frame(&mut app, 140, 40);

    // 1. Click header profile badge -> opens ProfileSwitcher
    let prof_rect = app.layout_map.header_profile;
    assert!(prof_rect.width > 0);
    app.handle_event(click(prof_rect.x + 1, prof_rect.y));
    assert!(matches!(app.state.overlay, Overlay::ProfileSwitcher { .. }));

    // Render overlay so overlay_area is populated, then click outside (0,0) -> closes overlay
    render_frame(&mut app, 140, 40);
    assert!(app.layout_map.overlay_area.is_some());
    app.handle_event(click(0, 0));
    assert!(matches!(app.state.overlay, Overlay::None));

    // 2. Click collapsed `[2] TOOLS` accordion card -> focuses Tools panel
    render_frame(&mut app, 140, 40);
    let tools_outer = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Tools)
        .map(|(_, outer, _)| *outer)
        .expect("Tools accordion card registered");
    app.handle_event(click(tools_outer.x + 2, tools_outer.y + 1));
    assert_eq!(app.state.active_panel, Panel::Tools);
    assert_eq!(app.state.focus, FocusArea::Sidebar);

    // 3. Click sub-tab 2 (`Audit`) in Main pane -> switches ToolSubView::Audit & focuses Main
    render_frame(&mut app, 140, 40);
    let audit_tab = app
        .layout_map
        .main_subtabs
        .iter()
        .find(|(idx, _)| *idx == 2)
        .map(|(_, r)| *r)
        .expect("Audit subtab registered");
    app.handle_event(click(audit_tab.x + 1, audit_tab.y));
    assert_eq!(app.state.tool_subview, ToolSubView::Audit);
    assert_eq!(app.state.focus, FocusArea::Main);

    // 4. Hover wheel scroll over Main while Sidebar is focused scrolls Main without stealing focus
    app.handle_event(key(KeyCode::Char('1')));
    app.state.task_subview = TaskSubView::Spec;
    render_frame(&mut app, 140, 40);
    app.state.detail_scroll.content_len = 80;
    app.state.detail_scroll.viewport_height = 15;
    let main_rect = app.layout_map.main_area;
    assert_eq!(app.state.focus, FocusArea::Sidebar);
    app.handle_event(wheel_down(main_rect.x + 5, main_rect.y + 5));
    assert_eq!(app.state.detail_scroll.offset, 3);
    assert_eq!(app.state.focus, FocusArea::Sidebar);

    // 5. Narrow screen header `[3:ENV]` badge click switches directly to Env
    render_frame(&mut app, 80, 24);
    let env_badge = app
        .layout_map
        .header_panels
        .iter()
        .find(|(p, _)| *p == Panel::Env)
        .map(|(_, r)| *r)
        .expect("narrow header Env badge registered");
    app.handle_event(click(env_badge.x + 1, env_badge.y));
    assert_eq!(app.state.active_panel, Panel::Env);
}

#[test]
fn e2e_runner_ansi_streaming_job_isolation_internal_toggle_and_quit_guard() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);

    // Register two concurrent jobs with distinct JobIds
    for (id_num, name) in [(10u64, "check"), (11u64, "deploy")] {
        let jid = JobId(id_num);
        app.state.jobs.insert(
            jid,
            JobRecord {
                id: jid,
                label: format!("task:{name}"),
                task_name: Some(name.into()),
                task_replay: None,
                command_display: format!("mise run {name}"),
                pid: None,
                started_at: Instant::now(),
                status: JobStatus::Running,
                lines: vec![],
            },
        );
        app.state.latest_task_job.insert(name.into(), jid);
        app.state.command_log.record(
            CommandSource::User,
            format!("mise run {name}"),
            Some(jid),
            JobStatus::Running,
            None,
        );
    }
    app.state.selected_job_id = Some(JobId(10));
    app.state.task_subview = TaskSubView::Output;

    // Stream ANSI + `\r` progress overwrite lines into Job #10 and separate line into Job #11
    app.handle_event(AppEvent::Runner(RunnerEvent::Started {
        job_id: JobId(10),
        pid: Some(7777),
    }));
    app.handle_event(AppEvent::Runner(RunnerEvent::Output {
        job_id: JobId(10),
        line: JobOutputLine {
            text: "\x1b[33m50% building...\x1b[0m".into(),
            is_stderr: false,
        },
        overwrite_last: false,
    }));
    app.handle_event(AppEvent::Runner(RunnerEvent::Output {
        job_id: JobId(10),
        line: JobOutputLine {
            text: "\x1b[1;32m100% compiled ok\x1b[0m".into(),
            is_stderr: false,
        },
        overwrite_last: true,
    }));
    app.handle_event(AppEvent::Runner(RunnerEvent::Output {
        job_id: JobId(11),
        line: JobOutputLine {
            text: "deploy-only-line".into(),
            is_stderr: false,
        },
        overwrite_last: false,
    }));

    assert_eq!(app.state.jobs[&JobId(10)].pid, Some(7777));
    assert_eq!(app.state.jobs[&JobId(10)].lines.len(), 1);
    assert!(
        app.state.jobs[&JobId(10)].lines[0]
            .text
            .contains("100% compiled ok")
    );
    assert_eq!(app.state.jobs[&JobId(11)].lines.len(), 1);

    // Render Jobs panel (`5`) and verify ANSI text without raw ESC leakage
    app.handle_event(key(KeyCode::Char('5')));
    app.state.list_states.jobs.select(Some(1)); // job #10 (newest-first: #11 is idx 0, #10 is idx 1)
    let jobs_frame = render_frame(&mut app, 140, 40);
    assert!(jobs_frame.contains("100% compiled ok"));
    assert!(!jobs_frame.contains("\x1b["));

    // Toggle internal queries with `i`
    let user_only_count = app.state.filtered_command_log().len();
    assert_eq!(user_only_count, 2);
    app.handle_event(key(KeyCode::Char('i')));
    assert!(app.state.show_internal_commands);
    assert_eq!(app.state.filtered_command_log().len(), 3); // includes `mise tasks ls --json`

    // Finish job #10, leave #11 running -> `q` triggers QuitWithRunningJobs confirm
    app.handle_event(AppEvent::Runner(RunnerEvent::Finished {
        job_id: JobId(10),
        exit_code: 0,
        duration_ms: 420,
        killed: false,
    }));
    assert_eq!(app.state.running_jobs_count(), 1);
    app.handle_event(key(KeyCode::Char('q')));
    assert!(!app.state.is_exiting());
    assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
    app.handle_event(key(KeyCode::Esc));

    // Double Ctrl-C forces quit cleanly
    app.handle_event(ctrl('c'));
    assert!(!app.state.is_exiting());
    app.handle_event(ctrl('c'));
    assert!(app.state.is_exiting());

    // Confirm PendingChord & LayoutMap exports remain accessible
    let _ = PendingChord::None;
    let _ = LayoutMap::default();
}

#[test]
fn e2e_cli_compatibility_and_no_color_palette() {
    let cli = Cli::try_parse_from([
        "lazymise",
        "-C",
        "/tmp/demo",
        "-E",
        "dev",
        "--tab",
        "templates",
    ])
    .unwrap();
    assert_eq!(cli.dir, Some(PathBuf::from("/tmp/demo")));
    assert_eq!(cli.env.as_deref(), Some("dev"));
    assert_eq!(Panel::from(cli.tab), Panel::Config);

    let cap =
        detect_color_capability_from(Some("1"), None, Some("truecolor"), Some("xterm-256color"));
    assert_eq!(cap, ColorCapability::NoColor);
    let pal = Palette::for_capability(cap);
    assert!(pal.is_no_color());
    assert_eq!(pal.cyan, None);
    assert_eq!(pal.red, None);
}

#[test]
fn e2e_verifier_regressions_palette_jump_secret_guard_daemon_and_mouse_offset() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tools);
    seed_full_workspace(&mut app);

    // 1. Command Palette task jump from Tools panel (`:` -> "deploy" -> Enter)
    app.handle_event(key(KeyCode::Char(':')));
    send_str(&mut app, "deploy");
    let pal_frame = render_frame(&mut app, 140, 40);
    assert!(pal_frame.contains("Task: deploy"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.state.active_panel, Panel::Tasks);
    assert_eq!(
        app.state.selected_task().map(|t| t.name.as_str()),
        Some("deploy")
    );

    // 2. Env editing a masked secret must NOT pre-fill plaintext or leak into Confirm preview
    app.handle_event(key(KeyCode::Char('3')));
    assert!(!app.state.is_env_revealed("API_TOKEN"));
    app.handle_event(key(KeyCode::Char('e')));
    let form_frame = render_frame(&mut app, 140, 40);
    assert!(!form_frame.contains("secret-token-xyz"));
    assert!(form_frame.contains("is masked"));
    // Type new secret value -> submit -> Confirm preview must mask the secret value
    send_str(&mut app, "new-super-secret-999");
    app.handle_event(key(KeyCode::Enter));
    let confirm_frame = render_frame(&mut app, 140, 40);
    assert!(confirm_frame.contains("API_TOKEN=••••••••"));
    assert!(!confirm_frame.contains("new-super-secret-999"));
    app.handle_event(key(KeyCode::Esc));

    let generation = app.state.generation;
    app.state
        .domain_states
        .mark_loading(Domain::Env, generation);
    app.handle_event(key(KeyCode::Char('a')));
    send_str(&mut app, "CUSTOM_VALUE");
    app.handle_event(key(KeyCode::Enter));
    send_str(&mut app, "private-content");
    assert!(!render_frame(&mut app, 140, 40).contains("private-content"));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::EnvSetForm { .. }));
    let update = AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Env,
        payload: MisePayload::Env {
            extended: app.state.env_vm.raw_extended.clone(),
            redacted_keys: BTreeSet::from(["CUSTOM_VALUE".into(), "API_TOKEN".into()]),
            paths: vec![],
            vars: Default::default(),
        },
        log_entry: None,
    });
    app.handle_event(update.clone());
    let masked = render_frame(&mut app, 140, 40);
    assert!(!masked.contains("private-content"));
    assert!(masked.contains("mise.local.toml"));
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(&app.state.overlay, Overlay::Confirm { command_preview, .. }
        if command_preview.contains("--file mise.local.toml") && !command_preview.contains("private-content"))
    );
    let (tx, queued) = mpsc::channel();
    for code in [KeyCode::Char('y'), KeyCode::Char('n'), KeyCode::Enter] {
        tx.send(key(code)).unwrap();
    }
    app.handle_batch(update.clone(), &queued);
    assert!(render_frame(&mut app, 140, 40).contains("Esc: return to editing"));
    app.handle_event(key(KeyCode::Esc));
    assert!(matches!(
        &app.state.overlay,
        Overlay::EnvSetForm {
            target_idx: Some(1), value,
            ..
        } if value.value == "private-content"
    ));
    app.handle_event(ctrl('t'));
    app.handle_event(key(KeyCode::Enter));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Env,
        payload: MisePayload::Env {
            extended: app.state.env_vm.raw_extended.clone(),
            redacted_keys: BTreeSet::from(["API_TOKEN".into()]),
            paths: vec![],
            vars: Default::default(),
        },
        log_entry: None,
    }));
    assert!(!render_frame(&mut app, 140, 40).contains("private-content"));
    assert!(matches!(app.state.overlay, Overlay::InvalidatedEnv(_)));
    app.handle_event(key(KeyCode::Esc));
    assert!(matches!(
        app.state.overlay,
        Overlay::EnvSetForm {
            target_idx: Some(0),
            ..
        }
    ));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(&app.state.overlay, Overlay::EnvSetForm { .. }));
    assert!(render_frame(&mut app, 140, 40).contains("Clear the sensitive value"));
    app.handle_event(update);
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(&app.state.overlay, Overlay::Confirm {title,command_preview,..} if title.contains("mise.toml") && command_preview.contains("--file mise.toml") && !command_preview.contains("private-content"))
    );
    assert!(render_frame(&mut app, 140, 40).contains("CUSTOM_VALUE=••••••••"));
    app.handle_event(key(KeyCode::Char('y')));
    assert_eq!(
        app.state.filtered_command_log()[0].command,
        "mise set --file mise.toml 'CUSTOM_VALUE=••••••••'"
    );

    app.handle_event(key(KeyCode::Char('S')));
    app.handle_event(key(KeyCode::Char('e')));
    app.state
        .revealed_env_keys
        .insert("API_TOKEN".into(), Instant::now());
    app.handle_event(AppEvent::Tick);
    assert!(!render_frame(&mut app, 140, 40).contains("secret-token-xyz"));
    app.handle_event(key(KeyCode::Esc));

    // 3. Config -> Services daemon navigation (`j`/`k` in Main focus)
    let gen_id = app.state.generation;
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: gen_id,
        domain: Domain::Daemons,
        payload: MisePayload::Daemons(vec![
            DaemonEntry {
                name: "postgres".into(),
                status: "running".into(),
                pid: Some(100),
                ..Default::default()
            },
            DaemonEntry {
                name: "redis".into(),
                status: "started".into(),
                pid: Some(200),
                ..Default::default()
            },
        ]),
        log_entry: None,
    }));
    app.handle_event(key(KeyCode::Char('4')));
    app.state.config_subview = ConfigSubView::Services;
    app.state.focus = FocusArea::Main;
    assert_eq!(app.state.selected_daemon_idx, 0);
    app.handle_event(key(KeyCode::Char('j')));
    assert_eq!(app.state.selected_daemon_idx, 1);
    let svc_frame = render_frame(&mut app, 140, 40);
    assert!(svc_frame.contains("redis"));
    // Pressing `s` on `started` daemon offers `stop` (unified status check)
    app.handle_event(key(KeyCode::Char('s')));
    assert!(matches!(
        app.state.overlay,
        Overlay::Confirm { ref command_preview, .. } if command_preview.contains("daemons stop redis")
    ));
    app.handle_event(key(KeyCode::Esc));

    // 4. Mouse click on Tasks row while Jobs panel is active & scrolled uses Tasks offset, not Jobs offset
    app.handle_event(key(KeyCode::Char('5')));
    *app.state.list_states.jobs.offset_mut() = 10;
    *app.state.list_states.tasks.offset_mut() = 0;
    render_frame(&mut app, 140, 40);
    let tasks_inner = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Tasks)
        .map(|(_, _, inner)| *inner)
        .expect("Tasks sidebar inner registered while Jobs is active");
    assert!(tasks_inner.height >= 2);
    // Click row 1 of Tasks (index 1, first task under [root])
    app.handle_event(click(tasks_inner.x + 2, tasks_inner.y + 1));
    assert_eq!(app.state.active_panel, Panel::Tasks);
    assert_eq!(app.state.list_states.tasks.selected(), Some(1));

    // 5. TaskToggleHidden (`H`) increments generation so stale Tasks payloads are ignored
    let gen_before = app.state.generation;
    app.handle_event(key(KeyCode::Char('H')));
    assert!(app.state.generation > gen_before);
}

#[test]
#[allow(clippy::disallowed_methods)]
fn review_stats_cli_project_scope_and_global_reset() {
    use lazymise::stats::{UsageStore, normalize_project_key};
    use std::{fs, process::Command};
    let root = std::env::temp_dir().join(format!("lazymise-cli-stats-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let project = root.join("repo");
    fs::create_dir(&project).unwrap();
    let path = root.join("usage.json");
    let mut store = UsageStore::default();
    store.record_task(&normalize_project_key(&root).unwrap(), "shared", 3);
    store.record_task(&normalize_project_key(&project).unwrap(), "shared", 8);
    store.record_task(&normalize_project_key(&project).unwrap(), "private", 9);
    let original = serde_json::to_vec(&store).unwrap();
    fs::write(&path, &original).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazymise"))
            .current_dir(&root)
            .env("LAZYMISE_STATS_PATH", &path)
            .env("LAZYMISE_NO_STATS", "0")
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["stats", "--top", "0"][..],
        &["-C", "repo", "stats", "--cwd", "--top", "0"],
    ] {
        let report = run(args);
        assert!(report.status.success());
        let text = String::from_utf8(report.stdout).unwrap();
        assert!(text.contains("Top Tasks") && !text.contains("Top Projects"));
        assert!(
            text.lines()
                .all(|line| !line.trim_start().starts_with("shared ")
                    && !line.trim_start().starts_with("private "))
        );
    }
    for args in [
        &["-C", "repo", "stats", "--reset"][..],
        &["stats", "--cwd", "--project", "repo", "--reset"],
        &["stats", "--project", "missing", "--reset"],
        &["-C", "missing", "stats", "--cwd", "--reset"],
    ] {
        assert!(!run(args).status.success());
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    for disabled in [false, true] {
        for option in ["--json", "--reset"] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_lazymise"));
            command
                .current_dir(&root)
                .env_clear()
                .args(["stats", option]);
            if disabled {
                command
                    .env("LAZYMISE_NO_STATS", "1")
                    .env("LAZYMISE_STATS_PATH", &path);
            } else {
                command.env("HOME", ".").env("XDG_STATE_HOME", "state");
            }
            let failed = command.output().unwrap();
            assert!(!failed.status.success());
            assert!(failed.stdout.is_empty());
            assert_eq!(fs::read(&path).unwrap(), original);
        }
    }
    assert!(!root.join(".local").exists() && !root.join("state").exists());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let invalid = root.join(std::ffi::OsStr::from_bytes(&[0xff]));
        assert!(normalize_project_key(&invalid).is_none());
        let failed = Command::new(env!("CARGO_BIN_EXE_lazymise"))
            .env_clear()
            .env("LAZYMISE_STATS_PATH", &path)
            .arg("-C")
            .arg(&invalid)
            .args(["stats", "--cwd", "--reset"])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("project path is not UTF-8"));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::{ffi::OsStrExt, process::CommandExt};
        for option in ["--json", "--reset"] {
            let removed = root.join("removed");
            let private = root.join("detached.json");
            fs::write(&private, &original).unwrap();
            fs::create_dir(&removed).unwrap();
            let name = std::ffi::CString::new(removed.as_os_str().as_bytes()).unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_lazymise"));
            cmd.current_dir(removed)
                .env_clear()
                .env("LAZYMISE_STATS_PATH", &private)
                .args(["stats", option]);
            unsafe {
                cmd.pre_exec(move || {
                    if libc::rmdir(name.as_ptr()) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            if option == "--json" {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(report["global"]["tasks"]["shared"]["count"], 2);
            } else {
                assert_eq!(
                    UsageStore::load_from(&private).unwrap(),
                    UsageStore::default()
                );
            }
        }
    }
    let output = run(&["-C", "repo", "stats", "--cwd", "--json"]);
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_events"], 2);
    assert!(
        run(&["-C", "repo", "stats", "--cwd", "--reset"])
            .status
            .success()
    );
    let kept = UsageStore::load_from(&path).unwrap();
    assert_eq!(kept.global.tasks.len(), 1);
    assert_eq!(kept.global.tasks["shared"].count, 1);
    assert_eq!(kept.global.tasks["shared"].last_used_unix, 3);
    assert_eq!(kept.global.last_active_unix, 3);
    assert!(run(&["stats", "--reset"]).status.success());
    assert_eq!(UsageStore::load_from(&path).unwrap(), UsageStore::default());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn review_query_failures_and_successful_empty_results() {
    if run_isolated() {
        return;
    }
    let mut client = lazymise::mise::MiseClient::new(std::env::current_dir().unwrap());
    assert!(client.task_history(Some("deploy")).is_err());
    assert!(client.registry().is_err());
    assert!(client.config_explain().is_err());
    assert!(client.settings_extended().is_err());
    assert!(client.env_redacted().is_err());
    assert!(client.env_paths().is_err());
    assert!(client.vars().is_err());
    assert!(client.trust_show().is_err());
    assert!(client.lock_dry_run().is_err());
    assert!(client.daemons().is_err());
    assert!(client.deps_list().is_err());
    client.set_profile(Some("empty".into()));
    assert!(client.task_history(Some("deploy")).unwrap().is_empty());
    assert!(client.registry().unwrap().is_empty());
    assert!(client.config_explain().unwrap().is_empty());
    assert!(client.settings_extended().unwrap().is_empty());
    assert!(client.env_redacted().unwrap().is_empty());
    assert!(client.daemons().unwrap().is_empty());
    assert!(client.deps_list().unwrap().is_empty());
}

#[test]
fn review_refresh_query_counts_and_editor_log() {
    use lazymise::{action::Action, app::reducer};
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let apply = |app: &mut App, action| {
        reducer::apply_action(&mut app.state, action, &app.loader, &app.runner)
    };
    app.state.list_states.tasks.select(Some(0));
    apply(&mut app, Action::TaskRunWithArgs);
    assert!(matches!(app.state.overlay, Overlay::None));
    let deploy = app
        .state
        .task_rows
        .iter()
        .position(|row| row.as_task().is_some_and(|t| t.name == "deploy"))
        .unwrap();
    app.state.list_states.tasks.select(Some(deploy));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
    app.handle_event(key(KeyCode::Esc));
    assert_eq!(
        app.state.stats.effective_store().global.ui_actions["tasks:ArgsForm"].count,
        1
    );
    for (action, feature, ui) in [
        (Action::ToolRunAudit, "audit", "tools:Audit"),
        (Action::ToolRefreshOutdated, "outdated", "tools:Outdated"),
        (Action::ConfigRefreshDoctor, "doctor", "config:Doctor"),
        (
            Action::ToolLockPreview,
            "lock --dry-run",
            "tools:LockPreview",
        ),
    ] {
        apply(&mut app, action.clone());
        apply(&mut app, action);
        let stats = app.state.stats.effective_store();
        assert_eq!(stats.global.mise_features[feature].count, 1);
        assert_eq!(stats.global.ui_actions[ui].count, 2);
    }
    let path = app.state.workdir.join("with space.toml");
    let cfg = &mut app.state.config_vm;
    cfg.raw_files.push(ConfigFileEntry {
        path: path.display().to_string(),
        ..Default::default()
    });
    cfg.set_explain_for_file(
        &path,
        [20, 0, 3]
            .map(|line| ConfigExplainItem {
                line,
                deprecated: true,
                ..Default::default()
            })
            .into(),
    );
    app.state.rebuild_config();
    let idx = app
        .state
        .config_vm
        .rows
        .iter()
        .position(|row| row.entry.path == path.to_str().unwrap())
        .unwrap();
    app.state.list_states.config.select(Some(idx));
    apply(&mut app, Action::ConfigEditSelected);
    let request = app.state.take_foreground_request().unwrap();
    let location = format!("{}:3", path.display());
    assert!(
        matches!(&request,ForegroundRequest::EditFile{argv,..} if argv.as_slice()==["code","--wait","--goto",location.as_str()])
    );
    app.state.active_panel = Panel::Config;
    app.state.config_subview = ConfigSubView::Services;
    app.state.tools_vm.lock_preview = Some(String::new());
    app.record_foreground_result(&request, 0, 1, true);
    assert_eq!(
        app.state.filtered_command_log()[0].command,
        format!("code --wait --goto '{location}'")
    );
    assert!(app.state.config_vm.daemons.is_empty());
    assert!(app.state.config_vm.deps.is_empty());
    assert!(app.state.config_vm.explain_items.is_empty());
    assert!(app.state.config_vm.settings.is_empty());
    assert!(app.state.tools_vm.lock_preview.is_none());
    assert!(app.state.tools_vm.details_cache.is_empty());
    assert!(app.state.task_history_cache.is_empty());
    assert!(app.state.is_domain_loading(Domain::Daemons));
    assert!(app.state.is_domain_loading(Domain::Deps));
}

fn await_job(app: &mut App, rx: &mpsc::Receiver<AppEvent>, id: JobId, ready: Option<&str>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if !matches!(event, AppEvent::Runner(_)) {
            continue;
        }
        app.handle_event(event);
        let job = &app.state.jobs[&id];
        if let Some(cmd) = ready {
            assert!(job.status.is_running());
            if job.pid.is_some()
                && job
                    .lines
                    .iter()
                    .any(|l| l.text.starts_with("ready ") && l.text.ends_with(cmd))
            {
                return;
            }
        } else if !job.status.is_running() {
            assert!(matches!(job.status, JobStatus::Killed { .. }));
            assert!(!app.runner.is_running(id));
            return;
        }
    }
}

#[test]
fn enter_runs_tasks_and_confirmed_commands_in_background_without_leaving_tui() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(vec![MiseTask {
            name: "build".into(),
            ..Default::default()
        }]),
        log_entry: None,
    }));

    // Select "build" (row 1 after group header) and press Enter -> background job, no pending_fg
    app.state.list_states.tasks.select(Some(1));
    app.handle_event(key(KeyCode::Enter));
    assert!(app.state.pending_foreground().is_none());
    let id = app.state.selected_job_id.unwrap();
    await_job(&mut app, &rx, id, Some("run build"));
    assert_eq!(app.state.running_jobs_count(), 1);
    assert_eq!(app.state.task_subview, TaskSubView::Output);
    app.runner.kill_all();
    await_job(&mut app, &rx, id, None);

    // Explicit `T` still allows interactive foreground TTY handoff
    app.handle_event(key(KeyCode::Char('T')));
    assert!(matches!(
        app.state.pending_foreground(),
        Some(ForegroundRequest::RunTask { name, .. }) if name == "build"
    ));
    app.state.take_foreground_request();

    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::Tools,
        payload: MisePayload::Tools(Default::default()),
        log_entry: None,
    }));
    // Confirming `mise install` on Tools panel runs in background (no pending_fg)
    app.handle_event(key(KeyCode::Char('2')));
    app.handle_event(key(KeyCode::Char('i')));
    assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
    assert!(render_frame(&mut app, 140, 40).contains("mise install"));
    app.handle_event(key(KeyCode::Enter));
    assert!(app.state.pending_foreground().is_none());
    let id = app.state.selected_job_id.unwrap();
    await_job(&mut app, &rx, id, Some("install"));
    assert_eq!(app.state.jobs[&id].label, "mise install");
    app.runner.kill_all();
    await_job(&mut app, &rx, id, None);
    app.handle_event(key(KeyCode::Char('5')));
    app.state.list_states.jobs.select(Some(0));
    app.handle_event(key(KeyCode::Char('r')));
    assert!(
        matches!(&app.state.overlay,Overlay::Confirm{command_preview,..} if command_preview=="mise install")
    );
    assert_eq!(app.state.running_jobs_count(), 0);
}

#[test]
fn running_task_in_tasks_panel_exposes_kill_in_footer_and_kills_with_k() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(vec![MiseTask {
            name: "long".into(),
            ..Default::default()
        }]),
        log_entry: None,
    }));

    app.state.list_states.tasks.select(Some(1));
    app.handle_event(key(KeyCode::Enter));
    let id = app.state.selected_job_id.unwrap();
    await_job(&mut app, &rx, id, Some("run long"));
    assert_eq!(app.state.running_jobs_count(), 1);

    // Footer immediately prioritizes `K:kill` while the selected task is running
    let hints = lazymise::app::keymap::footer_hints_for_state(&app.state);
    assert_eq!(hints.first(), Some(&("K", "kill")));

    // Pressing `K` directly from Tasks panel kills the running task without switching to panel 5
    app.handle_event(key(KeyCode::Char('K')));
    assert!(
        app.state
            .active_toast()
            .is_some_and(|t| { t.message.contains("Sent SIGTERM") })
    );
    assert_eq!(
        app.state.selected_task_job().map(|j| &j.status),
        Some(&JobStatus::Terminating)
    );
    await_job(&mut app, &rx, id, None);
}

#[test]
fn review_sensitive_value_survives_key_edits_and_replay() {
    if run_isolated() {
        return;
    }
    for delayed in [false, true] {
        let (mut app, rx) = make_offline_app(Panel::Env);
        seed_full_workspace(&mut app);
        let generation = app.state.generation;
        if delayed {
            app.state
                .domain_states
                .mark_loading(Domain::Env, generation);
        }
        app.handle_event(key(KeyCode::Char('a')));
        app.handle_event(key(KeyCode::Enter));
        assert!(render_frame(&mut app, 140, 40).contains("Env key must be non-empty"));
        send_str(&mut app, if delayed { "CUSTOM_VALUE" } else { "API_TOKEN" });
        app.handle_event(key(KeyCode::Tab));
        send_str(&mut app, "private-fixture");
        app.handle_event(key(KeyCode::Up));
        app.handle_event(ctrl('u'));
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        send_str(&mut app, "COLOR");
        if delayed {
            app.handle_event(AppEvent::MiseData(MiseDataEvent {
                generation,
                domain: Domain::Env,
                payload: MisePayload::Env {
                    extended: Default::default(),
                    redacted_keys: BTreeSet::from(["CUSTOM_VALUE".into()]),
                    paths: vec![],
                    vars: Default::default(),
                },
                log_entry: None,
            }));
        }
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        app.handle_event(key(KeyCode::Enter));
        let rejected = render_frame(&mut app, 140, 40);
        assert!(rejected.contains("Clear the sensitive value"));
        assert!(!rejected.contains("private-fixture"));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(&app.state.overlay, Overlay::EnvSetForm { .. }));
        assert!(app.state.jobs.is_empty());
        if delayed {
            app.handle_event(ctrl('u'));
            send_str(&mut app, "blue");
        } else {
            app.handle_event(key(KeyCode::Up));
            app.handle_event(ctrl('u'));
            send_str(&mut app, "API_TOKEN");
        }
        app.handle_event(key(KeyCode::Enter));
        let confirm = render_frame(&mut app, 140, 40);
        assert!(!confirm.contains("private-fixture"));
        assert!(confirm.contains(if delayed {
            "COLOR=blue"
        } else {
            "API_TOKEN=••••••••"
        }));
        app.handle_event(key(KeyCode::Enter));
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.state.generation == generation || app.state.is_domain_loading(Domain::Env) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
            );
        }
        let row = &app.state.env_vm.rows[0];
        if delayed {
            assert_eq!(
                (&*row.key, &*row.value, row.sensitive),
                ("COLOR", "blue", false)
            );
            assert!(render_frame(&mut app, 140, 40).contains("blue"));
            continue;
        }
        assert_eq!(
            (&*row.key, &*row.value, row.sensitive),
            ("API_TOKEN", "private-fixture", true)
        );
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(
            app.state
                .jobs
                .values()
                .all(|j| !j.command_display.contains("private-fixture"))
        );
        app.handle_event(key(KeyCode::Char('5')));
        app.state.list_states.jobs.select(Some(0));
        assert!(
            app.state.filtered_command_log()[0]
                .command
                .contains("API_TOKEN=••••••••")
        );
        app.handle_event(key(KeyCode::Char('r')));
        assert!(matches!(app.state.overlay, Overlay::None));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(
            app.state
                .active_toast()
                .unwrap()
                .message
                .contains("Re-enter")
        );
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn review_failed_subqueries_and_explicit_audit() {
    use lazymise::app::reducer;
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tools);
    app.state.tool_subview = ToolSubView::Audit;
    app.state.profile = Some("partial".into());
    reducer::trigger_hot_reload(&mut app.state, &app.loader, true);
    let mut failures = 0;
    while app.state.domain_states.any_loading() {
        let ev = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if let AppEvent::MiseData(data) = &ev
            && data.generation == app.state.generation
            && matches!(data.domain, Domain::Env | Domain::Config)
        {
            let log = data.log_entry.as_ref().unwrap();
            let suffix = if data.domain == Domain::Env {
                "vars --json"
            } else {
                "trust --show"
            };
            assert!(log.command.ends_with(suffix), "{log:?}");
            assert!(!log.summary.as_deref().unwrap().contains("private-fixture"));
            assert!(matches!(&data.payload, MisePayload::Error { message, .. }
                if message.contains(suffix) && message.contains('7') && !message.contains("private-fixture")));
            assert!(matches!(log.status, JobStatus::Failed { code: 7, .. }));
            failures += 1;
        }
        app.handle_event(ev);
    }
    assert_eq!(failures, 2);
    app.state.toasts.clear();
    assert!(render_frame(&mut app, 160, 40).contains("Security Audit Not Run Yet"));
    assert!(!std::path::Path::new("audits").exists());
    app.handle_event(key(KeyCode::Char('A')));
    while app.state.is_domain_loading(Domain::Audit) {
        app.handle_event(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    assert_eq!(std::fs::read_to_string("audits").unwrap(), "audit\n");
    app.handle_event(key(KeyCode::Char('a')));
    while app.state.is_domain_loading(Domain::Registry) {
        app.handle_event(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    let registry = render_frame(&mut app, 160, 40);
    assert!(registry.contains("Registry failed"));
    assert!(!registry.contains("No registry tools matched"));
}

fn assert_template_rerun(app: &mut App, rust: WorkspaceTemplate, background: bool, force: bool) {
    for panel in ['1', '5'] {
        app.handle_event(key(KeyCode::Char(panel)));
        app.state.list_states.jobs.select(Some(0));
        send_str(app, "Rr");
        assert!(app.state.is_domain_loading(Domain::Tasks));
        assert!(app.state.is_domain_loading(Domain::Templates));
        let frame = render_frame(app, 160, 40);
        assert!(frame.contains("press r again"));
        assert!(!frame.contains("Task unavailable"));
        assert!(matches!(app.state.overlay, Overlay::None));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(app.state.pending_foreground().is_none());
    }

    let generation = app.state.generation;
    app.state
        .domain_states
        .finish(Domain::Env, None, generation, None);
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(app.state.tasks.clone()),
        log_entry: None,
    }));
    for panel in ['1', '5'] {
        app.handle_event(key(KeyCode::Char(panel)));
        app.state.list_states.jobs.select(Some(0));
        app.handle_event(key(KeyCode::Char('r')));
        assert!(matches!(app.state.overlay, Overlay::None));
        let frame = render_frame(app, 160, 40);
        assert!(frame.contains("Try again after loading"));
        assert!(!frame.contains("Re-enter task arguments"));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(app.state.pending_foreground().is_none());
    }

    let other = WorkspaceTemplate {
        name: "other".into(),
        ..rust.clone()
    };
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Templates,
        payload: MisePayload::Templates(vec![other, rust]),
        log_entry: None,
    }));
    for panel in ['1', '5'] {
        app.handle_event(key(KeyCode::Char(panel)));
        app.state.list_states.jobs.select(Some(0));
        app.state.toasts.clear();
        app.state.dirty = false;
        app.handle_event(key(KeyCode::Char('r')));
        assert!(app.state.dirty);
        assert!(matches!(
            &app.state.overlay,
            Overlay::TemplateScaffold {
                selected_template: 0,
                project_name,
                validation: Err(_),
                background: mode,
                force: forced,
                return_to_generate: false,
            } if project_name.value.is_empty() && *mode == background && *forced == force
        ));
        assert!(render_frame(app, 320, 40).contains("New Workspace from Template"));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            app.state.overlay,
            Overlay::TemplateScaffold { .. }
        ));
        send_str(app, "fresh");
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(
            &app.state.overlay,
            Overlay::Confirm { command_preview, .. }
                if command_preview.ends_with("new -- other fresh")
        ));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Esc));
    }
}

#[test]
fn task_rerun_requires_fresh_template_selection_and_confirmation() {
    if run_isolated() {
        return;
    }
    for background in [true, false] {
        let (mut app, rx) = make_offline_app(Panel::Tasks);
        seed_full_workspace(&mut app);
        let task = MiseTask {
            name: "new".into(),
            global: true,
            ..Default::default()
        };
        app.state.task_info_cache.insert("new".into(), task.clone());
        app.state.tasks = vec![task];
        app.state.collapsed_groups.clear();
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        send_str(&mut app, "fmy-app");
        if !background {
            app.handle_event(ctrl('b'));
        }
        app.handle_event(key(KeyCode::Enter));
        assert!(render_frame(&mut app, 320, 40).contains("Exact command to execute"));
        app.handle_event(key(KeyCode::Char('y')));
        if background {
            assert_run(
                &app,
                &rx,
                "new",
                &["run", "--force", "new", "--", "rust-cli", "my-app"],
            );
        } else {
            let request = app.state.take_foreground_request().unwrap();
            app.record_foreground_result(&request, 1, 1, false);
        }
        let rust = app.state.templates[0].clone();
        assert_template_rerun(&mut app, rust, background, true);
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::Templates,
            payload: MisePayload::Templates(vec![]),
            log_entry: None,
        }));
        for panel in ['1', '5'] {
            app.handle_event(key(KeyCode::Char(panel)));
            app.handle_event(key(KeyCode::Char('r')));
            assert!(matches!(app.state.overlay, Overlay::None));
            let frame = render_frame(&mut app, 160, 40);
            assert!(frame.contains("Re-enter task arguments in Tasks (A)"));
            assert_eq!(app.state.jobs.len(), 1);
            assert!(app.state.pending_foreground().is_none());
        }
    }
}

#[test]
fn task_rerun_protects_plain_new_invocations_when_templates_appear() {
    if run_isolated() {
        return;
    }
    for background in [true, false] {
        for args in [
            &[][..],
            &["rust-cli", "my-app"],
            &["rust-cli", "my-app", "--dry-run"],
        ] {
            let (mut app, rx) = make_offline_app(Panel::Tasks);
            seed_full_workspace(&mut app);
            let rust = app.state.templates.remove(0);
            let task = MiseTask {
                name: "new".into(),
                global: true,
                source: "global.toml".into(),
                ..Default::default()
            };
            app.state.tasks = vec![task];
            app.state.collapsed_groups.clear();
            app.state.rebuild_task_rows();
            app.state.list_states.tasks.select(Some(1));
            app.handle_event(key(KeyCode::Char('A')));
            // mise tasks info may omit the scope supplied by tasks ls.
            loop {
                let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                if matches!(&event, AppEvent::MiseData(ev) if ev.domain == Domain::TaskInfo) {
                    app.handle_event(event);
                    break;
                }
            }
            assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
            send_str(&mut app, &args.join(" "));
            if !background {
                app.handle_event(ctrl('b'));
            }
            app.handle_event(key(KeyCode::Enter));
            if background {
                let mut expected = vec!["run", "new"];
                if !args.is_empty() {
                    expected.push("--");
                    expected.extend_from_slice(args);
                }
                assert_run(&app, &rx, "new", &expected);
            } else {
                let request = app.state.take_foreground_request().unwrap();
                assert!(matches!(
                    &request,
                    ForegroundRequest::RunTask { name, args: actual, force: false }
                        if name == "new" && actual.as_slice() == args
                ));
                app.record_foreground_result(&request, 0, 1, false);
            }
            assert_template_rerun(&mut app, rust, background, false);
        }
    }
}

#[test]
fn task_rerun_distinguishes_failed_env_from_pending_env() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    app.state.tasks = vec![app.state.current_task("deploy").unwrap().clone()];
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    send_str(&mut app, "Aprod");
    app.handle_event(key(KeyCode::Enter));
    assert_run(&app, &rx, "deploy", &["run", "deploy", "--", "prod"]);
    for panel in ['1', '5'] {
        app.handle_event(key(KeyCode::Char(panel)));
        app.state.list_states.jobs.select(Some(0));
        let generation = app.state.generation;
        app.state
            .domain_states
            .mark_loading(Domain::Env, generation);
        app.handle_event(key(KeyCode::Char('r')));
        assert!(render_frame(&mut app, 160, 40).contains("press r again"));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Env,
            payload: MisePayload::Error {
                target: None,
                message: "Env unavailable".into(),
            },
            log_entry: None,
        }));
        app.handle_event(key(KeyCode::Char('r')));
        let toast = &app.state.active_toast().unwrap().message;
        assert!(toast.contains("Reload (R)") && toast.contains("Tasks (A)"));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(app.state.pending_foreground().is_none());
        assert!(matches!(app.state.overlay, Overlay::None));
    }
}

#[test]
fn task_rerun_waits_for_fresh_details_before_repeating_failed_run() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    let load_workspace = |app: &mut App| {
        let generation = app.state.generation;
        app.state
            .domain_states
            .finish(Domain::Env, None, generation, None);
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![MiseTask {
                name: "replay".into(),
                ..Default::default()
            }]),
            log_entry: None,
        }));
    };
    let load_details = |app: &mut App| {
        assert!(
            app.state
                .domain_states
                .get_target(Domain::TaskInfo, Some("replay"))
                .is_loading()
        );
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if matches!(&event, AppEvent::MiseData(ev) if ev.domain == Domain::TaskInfo) {
                app.handle_event(event);
                break;
            }
        }
        assert!(app.state.task_info_cache.contains_key("replay"));
    };
    load_workspace(&mut app);
    app.state.list_states.tasks.select(Some(1));
    send_str(&mut app, "A--ignored");
    load_details(&mut app);
    app.handle_event(key(KeyCode::Enter));
    let expected = ["run", "replay", "--", "--ignored"];
    assert_run_with_status(&app, &rx, "replay", &expected, 101);
    for panel in ['1', '5'] {
        app.handle_event(key(KeyCode::Char(panel)));
        app.state.list_states.jobs.select(Some(0));
        let jobs = app.state.jobs.len();
        app.handle_event(key(KeyCode::Char('R')));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain: Domain::Templates,
            payload: MisePayload::Templates(vec![]),
            log_entry: None,
        }));
        app.handle_event(key(KeyCode::Char('r')));
        assert!(render_frame(&mut app, 160, 40).contains("press r again"));
        assert_eq!(app.state.jobs.len(), jobs);
        assert!(app.state.pending_foreground().is_none());
        load_workspace(&mut app);
        app.state.toasts.clear();
        app.handle_event(key(KeyCode::Char('r')));
        assert!(render_frame(&mut app, 160, 40).contains("press r again"));
        assert_eq!(app.state.jobs.len(), jobs);
        load_details(&mut app);
        assert_eq!(app.state.jobs.len(), jobs);
        assert!(app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Char('r')));
        assert_run_with_status(&app, &rx, "replay", &expected, 101);
        app.state.env_vm.redacted_keys.insert("IGNORED".into());
        app.handle_event(key(KeyCode::Char('r')));
        assert!(render_frame(&mut app, 160, 40).contains("Re-enter task arguments"));
        assert_eq!(app.state.jobs.len(), jobs + 1);
        assert!(app.state.pending_foreground().is_none());
    }
}

#[test]
fn task_rerun_redraws_required_form_with_original_foreground_and_force() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let mut task = app.state.current_task("deploy").unwrap().clone();
    let required = task.usage_spec.take();
    task.usage.clear();
    task.interactive = true;
    app.state.tasks = vec![task];
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.handle_event(key(KeyCode::Char('f')));
    let request = app.state.take_foreground_request().unwrap();
    app.record_foreground_result(&request, 0, 1, false);
    app.state.tasks[0].usage_spec = required;
    app.handle_event(key(KeyCode::Char('5')));
    app.state.list_states.jobs.select(Some(0));
    app.state.toasts.clear();
    app.state.dirty = false;
    app.handle_event(key(KeyCode::Char('r')));
    assert!(app.state.dirty);
    assert!(matches!(
        app.state.overlay,
        Overlay::TaskArgsForm {
            background: false,
            force: true,
            ..
        }
    ));
    assert!(render_frame(&mut app, 160, 40).contains("Run Task `deploy`"));
    assert!(app.state.pending_foreground().is_none());
}

#[test]
fn task_rerun_preserves_arguments_and_rejects_masked_runs() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let task = MiseTask {
        name: "replay".into(),
        usage_spec: Some(TaskUsageSpec::default()),
        ..Default::default()
    };
    app.state
        .task_info_cache
        .insert(task.name.clone(), task.clone());
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::Tasks,
        log_entry: None,
        payload: MisePayload::Tasks(vec![task]),
    }));
    app.state.list_states.tasks.select(Some(1));
    assert_eq!(app.state.selected_task().unwrap().name, "replay");
    let press = |app: &mut App, ch| app.handle_event(key(KeyCode::Char(ch)));
    let submit = |app: &mut App, input: &str, force: bool| {
        press(app, 'A');
        assert!(
            matches!(app.state.overlay, Overlay::TaskArgsForm { .. }),
            "{input}: {:?}",
            app.state.active_toast(),
        );
        send_str(app, input);
        if force {
            app.handle_event(ctrl('f'));
        }
        app.handle_event(key(KeyCode::Enter));
        assert!(
            matches!(app.state.overlay, Overlay::None),
            "{input}: {:?}",
            app.state.active_toast(),
        );
    };

    let ignored = ["run", "--force", "replay", "--", "--ignored", "auth login"];
    submit(&mut app, "--ignored 'auth login'", true);
    assert_run_with_status(&app, &rx, "replay", &ignored, 101);
    press(&mut app, 'r');
    assert_run_with_status(&app, &rx, "replay", &ignored, 101);
    submit(&mut app, "--other 'other input'", false);
    assert_run_with_status(
        &app,
        &rx,
        "replay",
        &["run", "replay", "--", "--other", "other input"],
        7,
    );
    press(&mut app, '5');
    press(&mut app, 'j');
    press(&mut app, 'j');
    press(&mut app, 'r');
    assert_run_with_status(&app, &rx, "replay", &ignored, 101);

    press(&mut app, '1');
    app.handle_event(key(KeyCode::Enter));
    assert_run(&app, &rx, "replay", &["run", "replay"]);
    press(&mut app, 'r');
    assert_run(&app, &rx, "replay", &["run", "replay"]);

    submit(&mut app, "--password synthetic-fixture", false);
    let masked = app.state.latest_task_job["replay"];
    assert!(app.state.jobs[&masked].command_display.contains("••••"));
    let jobs_before = app.state.jobs.len();
    for panel in ['1', '5'] {
        press(&mut app, panel);
        if panel == '5' {
            app.state.list_states.jobs.select(Some(0));
            assert_eq!(
                app.state.selected_command_log_entry().unwrap().job_id,
                Some(masked)
            );
        }
        press(&mut app, 'r');
        assert_eq!(app.state.jobs.len(), jobs_before);
        assert!(app.state.pending_foreground().is_none());
        let frame = render_frame(&mut app, 140, 40);
        assert!(frame.contains("Re-enter task arguments"));
        assert!(!frame.contains("synthetic-fixture"));
    }

    press(&mut app, '1');
    press(&mut app, 'A');
    send_str(&mut app, "'foreground input'");
    app.handle_event(ctrl('b'));
    app.handle_event(key(KeyCode::Enter));
    let original = app.state.take_foreground_request().unwrap();
    app.record_foreground_result(&original, 0, 1, false);
    for panel in ['1', '5'] {
        press(&mut app, panel);
        if panel == '5' {
            app.state.list_states.jobs.select(Some(0));
        }
        press(&mut app, 'r');
        assert!(matches!(
            app.state.take_foreground_request(),
            Some(ForegroundRequest::RunTask { name, args, .. })
                if name == "replay" && args == ["foreground input"]
        ));
    }
}

#[test]
fn review_job_links_end_on_task_replacement_or_failed_refresh() {
    if run_isolated() {
        return;
    }
    for failed in [false, true] {
        let (mut app, rx) = make_offline_app(Panel::Tasks);
        let generation = app.state.generation;
        let update = |payload| {
            AppEvent::MiseData(MiseDataEvent {
                generation,
                domain: Domain::Tasks,
                payload,
                log_entry: None,
            })
        };
        let list = |source: &str| {
            MisePayload::Tasks(vec![MiseTask {
                name: "long".into(),
                source: source.into(),
                ..Default::default()
            }])
        };
        app.handle_event(update(list("a.toml")));
        app.handle_event(key(KeyCode::Enter));
        let id = app.state.selected_job_id.unwrap();
        await_job(&mut app, &rx, id, Some("run long"));
        app.handle_event(update(list("a.toml")));
        assert_eq!(app.state.selected_task_job().unwrap().id, id);
        if failed {
            app.handle_event(update(MisePayload::Error {
                message: "offline".into(),
                target: None,
            }));
            app.handle_event(update(list("a.toml")));
        } else {
            app.handle_event(update(list("b.toml")));
        }
        app.state.list_states.tasks.select(Some(1));
        assert_eq!(app.state.selected_task().unwrap().name, "long");
        assert!(app.state.selected_task_job().is_none());
        app.handle_event(key(KeyCode::Char('K')));
        assert_eq!(app.state.jobs[&id].status, JobStatus::Running);
        app.state.detail_scroll.viewport_height = 1;
        app.state.detail_scroll.scroll_top();
        app.handle_event(AppEvent::Runner(RunnerEvent::Output {
            job_id: id,
            line: JobOutputLine {
                text: "old output".into(),
                is_stderr: false,
            },
            overwrite_last: false,
        }));
        assert_eq!(app.state.detail_scroll.offset, 0);
        for _ in 0..app.state.command_log.max_entries() {
            app.state.command_log.record(
                CommandSource::Internal,
                "mise tasks ls --json",
                None,
                JobStatus::Success { duration_ms: 1 },
                None,
            );
        }
        app.handle_event(key(KeyCode::Char('r')));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(matches!(app.state.overlay, Overlay::None));
        app.handle_event(key(KeyCode::Char('5')));
        app.state.list_states.jobs.select(Some(0));
        app.handle_event(key(KeyCode::Char('r')));
        assert_eq!(app.state.jobs.len(), 1);
        assert!(matches!(app.state.overlay, Overlay::None));
        assert!(render_frame(&mut app, 140, 40).contains("old output"));
        app.state.task_history_cache.insert("long".into(), vec![]);
        app.handle_event(key(KeyCode::Char('K')));
        await_job(&mut app, &rx, id, None);
        assert!(app.state.task_history_cache.contains_key("long"));
    }
}

#[test]
fn review_failed_lists_and_cross_profile_jobs_cannot_launch() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    app.state.profile = Some("staging".into());
    app.record_foreground_result(
        &ForegroundRequest::RunTask {
            name: "check".into(),
            args: vec![],
            force: false,
        },
        0,
        1,
        false,
    );
    app.record_foreground_result(
        &ForegroundRequest::WatchTask {
            name: "check".into(),
        },
        0,
        1,
        false,
    );
    app.state.profile = Some("prod".into());
    app.handle_event(key(KeyCode::Char('5')));
    for i in 0..2 {
        app.state.list_states.jobs.select(Some(i));
        app.handle_event(key(KeyCode::Char('r')));
        assert!(
            app.state
                .active_toast()
                .unwrap()
                .message
                .contains("Cannot replay")
        );
        assert!(matches!(app.state.overlay, Overlay::None));
        assert_eq!(app.state.jobs.len(), 2);
    }
    app.state.profile = Some("staging".into());
    for (domain, panel) in [
        (Domain::Tasks, Panel::Tasks),
        (Domain::Tools, Panel::Tools),
        (Domain::Config, Panel::Config),
    ] {
        app.handle_event(key(KeyCode::Char(char::from(b'0' + panel.number()))));
        assert!(app.state.current_list_len(panel) > 0);
        app.state
            .list_states
            .get_mut(panel)
            .select(Some(usize::from(panel == Panel::Tasks)));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation: app.state.generation,
            domain,
            payload: MisePayload::Error {
                message: "offline".into(),
                target: None,
            },
            log_entry: None,
        }));
        assert_eq!(app.state.current_list_len(panel), 0);
        assert_eq!(app.state.list_states.get(panel).selected(), None);
        render_frame(&mut app, 140, 40);
        let inner = app
            .layout_map
            .sidebar_panels
            .iter()
            .find(|(p, _, _)| *p == panel)
            .unwrap()
            .2;
        for _ in 0..2 {
            app.handle_event(click(inner.x, inner.y + 1));
        }
        assert!(
            app.state.pending_foreground().is_none() && matches!(app.state.overlay, Overlay::None)
        );
    }
    app.handle_event(key(KeyCode::Char('5')));
    app.handle_event(key(KeyCode::Char('r')));
    assert_eq!(app.state.jobs.len(), 2);
    assert!(
        app.state
            .active_toast()
            .unwrap()
            .message
            .contains("Task unavailable")
    );
}

#[test]
fn review_template_discovery_and_selection_by_name() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let generation = app.state.generation;
    let rust = app.state.templates.remove(0);
    let other = WorkspaceTemplate {
        name: "other".into(),
        ..rust.clone()
    };
    let update = |templates| {
        AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Templates,
            payload: MisePayload::Templates(templates),
            log_entry: None,
        })
    };
    app.state
        .domain_states
        .mark_loading(Domain::Templates, generation);
    app.state.tasks = vec![MiseTask {
        name: "new".into(),
        global: true,
        ..Default::default()
    }];
    app.state.collapsed_groups.clear();
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    assert_eq!(app.state.selected_task().unwrap().name, "new");
    app.state.last_task = Some(LastTask {
        name: "new".into(),
        replay: None,
    });
    for code in [
        KeyCode::Enter,
        KeyCode::Char('T'),
        KeyCode::Char('f'),
        KeyCode::Char('r'),
    ] {
        app.handle_event(key(code));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    }
    app.handle_event(update(vec![rust.clone()]));
    app.handle_event(key(KeyCode::Char('f')));
    send_str(&mut app, "demo");
    app.handle_event(update(vec![other.clone(), rust.clone()]));
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(&app.state.overlay,Overlay::Confirm{command_preview,..} if command_preview.ends_with("run --force new -- rust-cli demo"))
    );
    app.handle_event(update(vec![other.clone()]));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Esc));
    send_str(&mut app, "4gk");
    app.handle_event(update(vec![rust.clone(), other]));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(
        app.state.overlay,
        Overlay::TemplateScaffold {
            selected_template: 1,
            ..
        }
    ));
    app.handle_event(key(KeyCode::Esc));
    app.handle_event(update(vec![rust]));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Esc));
    app.handle_event(update(vec![]));
    send_str(&mut app, "1T");
    assert!(
        matches!(app.state.pending_foreground(), Some(ForegroundRequest::RunTask {name,..}) if name == "new")
    );
}

#[test]
fn review_subview_routes_and_fullscreen_job_hints() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    for route in 0..3 {
        render_frame(&mut app, 140, 40);
        let rect = app
            .layout_map
            .main_subtabs
            .iter()
            .find(|(i, _)| *i == 1)
            .unwrap()
            .1;
        match route {
            0 => send_str(&mut app, "]"),
            1 => app.handle_event(click(rect.x, rect.y)),
            _ => send_str(&mut app, ";s"),
        }
        assert_eq!(app.state.task_subview, TaskSubView::Output);
        assert_eq!(
            app.state.focus,
            if route == 0 {
                FocusArea::Sidebar
            } else {
                FocusArea::Main
            }
        );
        app.handle_event(click(rect.x, rect.y));
        assert_eq!(
            app.state.stats.effective_store().global.ui_actions["ui:SwitchSubView"].count,
            2 * route + 1
        );
        send_str(&mut app, "[");
        assert_eq!(app.state.task_subview, TaskSubView::Spec);
        assert_eq!(
            app.state.stats.effective_store().global.ui_actions["ui:SwitchSubView"].count,
            2 * route + 2
        );
    }
    for name in ["check", "deploy"] {
        app.record_foreground_result(
            &ForegroundRequest::WatchTask { name: name.into() },
            0,
            1,
            false,
        );
    }
    app.state.screen_mode = ScreenMode::Full;
    for (panel, focus) in [
        (Panel::Tasks, FocusArea::Log),
        (Panel::Jobs, FocusArea::Sidebar),
    ] {
        app.state.active_panel = panel;
        app.state.focus = focus;
        app.state.list_states.jobs.select(Some(0));
        let expected = app.state.filtered_command_log()[1].job_id;
        app.handle_event(key(KeyCode::Char(';')));
        let frame = render_frame(&mut app, 140, 40);
        let area = if focus == FocusArea::Log {
            app.layout_map.log_inner
        } else {
            app.layout_map.sidebar_panels[0].2
        };
        assert_eq!(
            frame
                .lines()
                .nth(usize::from(area.y) + 1)
                .unwrap()
                .chars()
                .nth(usize::from(area.x)),
            Some('h')
        );
        app.handle_event(key(KeyCode::Char('h')));
        assert_eq!(app.state.focus, focus);
        assert_eq!(app.state.active_panel, panel);
        assert_eq!(app.state.list_states.jobs.selected(), Some(1));
        assert_eq!(app.state.selected_job_id, expected);
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn review_stats_scroll_clamps_and_reset_failure_is_visible() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    for i in 0..5 {
        app.state.stats.record_task(&format!("example-{i}"));
    }
    send_str(&mut app, ":Usage Stats");
    app.handle_event(key(KeyCode::Enter));
    let first = render_frame(&mut app, 140, 16);
    app.handle_event(key(KeyCode::PageDown));
    let last = render_frame(&mut app, 140, 16);
    assert_ne!(first, last);
    app.handle_event(wheel_down(5, 5));
    send_str(&mut app, "k");
    assert_ne!(render_frame(&mut app, 140, 16), last);
    app.handle_event(key(KeyCode::PageDown));
    render_frame(&mut app, 140, 40);
    assert!(matches!(
        app.state.overlay,
        Overlay::UsageStats { scroll: 0, .. }
    ));
    std::fs::create_dir("usage.json.lock").unwrap();
    send_str(&mut app, "c");
    assert!(render_frame(&mut app, 140, 40).contains("all projects"));
    send_str(&mut app, "y");
    assert!(render_frame(&mut app, 140, 40).contains("Reset stats failed"));
    assert_eq!(app.state.stats.effective_store().global.tasks.len(), 5);
}

#[test]
#[allow(clippy::disallowed_methods)]
fn review_stats_reset_requires_visible_scope_and_consent() {
    use lazymise::stats::UsageStore;
    if run_isolated() {
        return;
    }
    let path = lazymise::stats::default_stats_path().unwrap();
    let mut store = UsageStore::default();
    for i in 0..21 {
        store.record_task(&format!("project-{i}"), "other", 1);
    }
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    app.state.stats.record_task("local");
    app.state.stats.flush().unwrap();
    let original = UsageStore::load_from(&path).unwrap();
    let open = |app: &mut App| {
        send_str(app, ":Usage Stats");
        app.handle_event(key(KeyCode::Enter));
    };
    open(&mut app);
    send_str(&mut app, "3cy");
    assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
    render_frame(&mut app, 24, 6);
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(UsageStore::load_from(&path).unwrap(), original);
    let preview = render_frame(&mut app, 140, 40);
    assert!(preview.contains("all projects") && preview.contains("not listed"));
    send_str(&mut app, "n");
    assert_eq!(UsageStore::load_from(&path).unwrap(), original);
    open(&mut app);
    send_str(&mut app, "2c");
    assert!(render_frame(&mut app, 140, 40).contains("current project only"));
    send_str(&mut app, "y");
    assert_eq!(UsageStore::load_from(&path).unwrap(), store);
    send_str(&mut app, "3c");
    assert!(render_frame(&mut app, 140, 40).contains("not listed"));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(UsageStore::load_from(&path).unwrap(), UsageStore::default());
}

#[test]
fn review_profile_picker_offers_literal_alongside_fuzzy_match() {
    if run_isolated() {
        return;
    }
    for (movement, expected) in [
        (None, "production"),
        (Some(key(KeyCode::Down)), "prod"),
        (Some(key(KeyCode::Up)), "prod"),
        (Some(ctrl('n')), "prod"),
        (Some(ctrl('p')), "prod"),
    ] {
        let (mut app, _rx) = make_offline_app(Panel::Tasks);
        app.state.overlay = Overlay::ProfileSwitcher {
            candidates: vec!["default".into(), "production".into()],
            input: Default::default(),
            selected: 0,
        };
        send_str(&mut app, "prod");
        let frame = render_frame(&mut app, 120, 32);
        assert!(frame.contains("production") && frame.contains("Use typed name: prod"));
        if let Some(event) = movement {
            app.handle_event(event);
        }
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.state.profile.as_deref(), Some(expected));
        assert_eq!(
            app.state.format_mise_command(&["install".into()]),
            format!("mise -E {expected} install")
        );
    }
}

#[test]
fn review_refresh_blocks_stale_actions_and_removes_missing_form() {
    use lazymise::{action::Action, app::reducer};
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let apply = |app: &mut App, action| {
        reducer::apply_action(&mut app.state, action, &app.loader, &app.runner)
    };
    app.state.show_hidden_tasks = true;
    app.state.last_task = Some(LastTask {
        name: "_secret_clean".into(),
        replay: None,
    });
    apply(&mut app, Action::TaskToggleHidden);
    apply(&mut app, Action::RerunLastTask);
    app.state.list_states.tasks.select(Some(1));
    for action in [
        Action::TaskRunForeground,
        Action::TaskRunBackground,
        Action::TaskRunWithArgs,
        Action::TaskRunForce,
        Action::TaskWatch,
    ] {
        apply(&mut app, action);
        assert!(matches!(app.state.overlay, Overlay::None));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    }
    assert!(app.state.stats.effective_store().global.tasks.is_empty());
    seed_full_workspace(&mut app);
    apply(&mut app, Action::RerunLastTask);
    assert!(app.state.jobs.is_empty());
    let deploy = app
        .state
        .task_rows
        .iter()
        .position(|r| r.as_task().is_some_and(|t| t.name == "deploy"))
        .unwrap();
    app.state.list_states.tasks.select(Some(deploy));
    apply(&mut app, Action::TaskRunWithArgs);
    reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
    assert!(matches!(app.state.overlay, Overlay::TaskArgsForm { .. }));
    let replace = |generation, name: &str| {
        AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Tasks,
            log_entry: None,
            payload: MisePayload::Tasks(vec![MiseTask {
                name: name.into(),
                interactive: true,
                ..Default::default()
            }]),
        })
    };
    let (tx, rx) = mpsc::channel();
    for (event, name) in [
        (KeyCode::Enter, "build"),
        (KeyCode::Char('T'), "deploy"),
        (KeyCode::Enter, "build"),
    ] {
        tx.send(key(event)).unwrap();
        app.handle_batch(replace(app.state.generation, name), &rx);
        assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
        assert!(render_frame(&mut app, 120, 32).contains("Esc: dismiss"));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Esc));
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Char('x')));
        assert!(matches!(app.state.overlay, Overlay::ContextMenu { .. }));
    }
    app.handle_event(replace(app.state.generation, "build"));
    assert!(matches!(app.state.overlay, Overlay::ContextMenu { .. }));
    app.handle_event(key(KeyCode::Esc));
    seed_full_workspace(&mut app);
    app.state.list_states.tools.select(Some(0));
    apply(&mut app, Action::ToolRemoveSelected);
    let Overlay::Confirm { action, .. } = app.state.overlay.clone() else {
        panic!("expected tool confirmation")
    };
    reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Esc));
    reducer::execute_confirmed(&mut app.state, action, &app.runner);
    assert!(app.state.jobs.is_empty());
    seed_full_workspace(&mut app);
    app.state.list_states.tools.select(Some(0));
    apply(&mut app, Action::ToolUpgradeSelected);
    assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::Tools,
        payload: MisePayload::Tools(Default::default()),
        log_entry: None,
    }));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Esc));
}

#[test]
fn review_args_focus_validation_and_tty_on_small_screens() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let task: MiseTask = serde_json::from_value(json!({
        "name":"ship","raw":true,"description":"Select shipment",
        "usage_spec":{"cmd":{"args":[{"name":"required","required":true}],
        "flags":[{"name":"one"},{"name":"two"},{"name":"three"},{"name":"four"},{"name":"five"},{"name":"six"}]}}
    })).unwrap();
    app.state.tasks = vec![task];
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.state.task_history_cache.insert(
        "ship".into(),
        vec![TaskHistoryEntry {
            args: vec!["staging".into()],
            ..Default::default()
        }],
    );
    app.handle_event(key(KeyCode::Char('A')));
    app.handle_event(ctrl('b'));
    let frame = render_frame(&mut app, 80, 12);
    assert!(frame.contains("[FG]") && !frame.contains("bg/fg"));
    app.handle_event(key(KeyCode::Up));
    assert!(render_frame(&mut app, 80, 12).contains("staging"));
    app.handle_event(ctrl('u'));
    app.handle_event(key(KeyCode::Enter));
    assert!(app.state.pending_foreground().is_none() && app.state.jobs.is_empty());
    for _ in 0..6 {
        app.handle_event(key(KeyCode::Tab));
    }
    let frame = render_frame(&mut app, 80, 12);
    assert!(frame.contains("--six") && frame.contains("Required argument"));
    app.handle_event(key(KeyCode::Tab));
    let frame = render_frame(&mut app, 80, 12);
    assert!(frame.contains("Extra args") && frame.contains("Required argument"));
    app.handle_event(key(KeyCode::Esc));
    app.state.tasks = vec![MiseTask {
        name: "new".into(),
        global: true,
        interactive: true,
        ..Default::default()
    }];
    app.state.collapsed_groups.clear();
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.handle_event(key(KeyCode::Enter));
    for _ in 0..2 {
        app.handle_event(ctrl('b'));
        let frame = render_frame(&mut app, 140, 40);
        assert!(frame.contains("Template [FG]") && !frame.contains("bg/fg"));
    }
}

#[test]
fn review_assignment_syntax_masks_history_and_preserves_real_args() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let task = MiseTask {
        name: "publish".into(),
        ..Default::default()
    };
    app.state.tasks = vec![task.clone()];
    app.state.task_info_cache.insert("publish".into(), task);
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    for args in [
        vec!["--assignment=API_TOKEN=private-fixture"],
        vec!["--assignment", "API_TOKEN=private-fixture"],
    ] {
        app.state.task_history_cache.insert(
            "publish".into(),
            vec![TaskHistoryEntry {
                args: args.iter().map(|arg| arg.to_string()).collect(),
                ..Default::default()
            }],
        );
        app.state.task_subview = TaskSubView::History;
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        app.handle_event(key(KeyCode::Char('A')));
        app.handle_event(key(KeyCode::Up));
        assert!(render_frame(&mut app, 140, 40).contains("Re-enter sensitive arguments"));
        send_str(&mut app, &args.join(" "));
        let preview = render_frame(&mut app, 140, 40);
        assert!(preview.contains("••••") && !preview.contains("private-fixture"));
        app.handle_event(key(KeyCode::Enter));
        let mut expected = vec!["run", "publish", "--"];
        expected.extend(args);
        assert_run(&app, &rx, "publish", &expected);
        assert!(app.state.filtered_command_log()[0].command.contains("••••"));
        app.state.filters.jobs = "private-fixture".into();
        assert!(app.state.filtered_command_log().is_empty());
        app.state.filters.jobs.clear();
    }
}

#[test]
fn review_task_secret_history_and_command_displays() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let task = MiseTask {
        name: "publish".into(),
        ..Default::default()
    };
    app.state.tasks = vec![task.clone()];
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.state
        .task_info_cache
        .insert(task.name.clone(), task.clone());
    app.handle_event(key(KeyCode::Char('A')));
    let lazymise::app::state::DomainLoadState::Loading {
        request_id: Some(id),
        ..
    } = *app
        .state
        .domain_states
        .get_target(Domain::TaskHistory, Some("publish"))
    else {
        panic!("history request")
    };
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::TaskHistory,
        payload: MisePayload::TaskHistory {
            task_name: "publish".into(),
            entries: vec![TaskHistoryEntry {
                args: vec!["--token".into(), "fixture-value".into()],
                ..Default::default()
            }],
        },
        log_entry: Some(CommandLogEntry {
            id,
            timestamp: std::time::SystemTime::now(),
            source: CommandSource::Internal,
            command: "mise tasks history publish".into(),
            job_id: None,
            status: JobStatus::Success { duration_ms: 1 },
            summary: None,
        }),
    }));
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-value"));
    app.handle_event(key(KeyCode::Esc));
    app.state.task_subview = TaskSubView::History;
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-value"));
    app.handle_event(key(KeyCode::Char('A')));
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-value"));
    app.handle_event(key(KeyCode::Up));
    let frame = render_frame(&mut app, 140, 40);
    assert!(frame.contains("Re-enter sensitive arguments") && !frame.contains("fixture-value"));
    send_str(&mut app, "--token 'fixture-value");
    app.handle_event(key(KeyCode::Enter));
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-value"));
    send_str(&mut app, "'");
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-value"));
    app.handle_event(key(KeyCode::Enter));
    assert_run(
        &app,
        &rx,
        "publish",
        &["run", "publish", "--", "--token", "fixture-value"],
    );
    app.record_foreground_result(
        &ForegroundRequest::RunTask {
            name: "publish".into(),
            args: vec!["--api-key=fixture-value".into()],
            force: true,
        },
        0,
        1,
        false,
    );
    for job in app.state.jobs.values() {
        assert!(job.command_display.contains("••••"));
        assert!(
            job.lines
                .iter()
                .all(|line| !line.text.contains("fixture-value"))
        );
    }
    assert!(
        app.state
            .filtered_command_log()
            .iter()
            .all(|entry| !entry.command.contains("fixture-value"))
    );
}

#[test]
fn review_task_privacy_when_metadata_is_pending_or_invalidated() {
    use lazymise::app::reducer;
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    app.state.tasks = vec![MiseTask {
        name: "ship".into(),
        ..Default::default()
    }];
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.state.task_subview = TaskSubView::History;
    app.state.task_history_cache.insert(
        "ship".into(),
        vec![TaskHistoryEntry {
            args: vec!["private-fixture".into()],
            ..Default::default()
        }],
    );
    reducer::ensure_active_data_loaded(&mut app.state, &app.loader);
    assert!(app.state.is_domain_loading(Domain::TaskInfo));
    let frame = render_frame(&mut app, 140, 40);
    assert!(frame.contains("••••") && !frame.contains("private-fixture"));
    app.handle_event(key(KeyCode::Char('A')));
    app.handle_event(key(KeyCode::Up));
    assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
    let lazymise::app::state::DomainLoadState::Loading {
        request_id: Some(id),
        ..
    } = *app
        .state
        .domain_states
        .get_target(Domain::TaskInfo, Some("ship"))
    else {
        panic!("expected task definition request")
    };
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation: app.state.generation,
        domain: Domain::TaskInfo,
        payload: MisePayload::TaskInfo {
            task_name: "ship".into(),
            task: Box::new(
                serde_json::from_value(
                    json!({"name":"ship","usage_spec":{"cmd":{"args":[{"name":"token"}]}}}),
                )
                .unwrap(),
            ),
        },
        log_entry: Some(CommandLogEntry {
            id,
            source: CommandSource::Internal,
            timestamp: std::time::SystemTime::now(),
            job_id: None,
            status: JobStatus::Success { duration_ms: 1 },
            summary: None,
            command: "mise tasks info ship".into(),
        }),
    }));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Esc));
    app.state.task_subview = TaskSubView::Output;
    app.state.task_info_cache.clear();
    app.state.tasks=vec![serde_json::from_value(json!({"name":"ship","usage_spec":{"cmd":{"flags":[{"name":"custom-value","long":"custom-value","arg":{"name":"value"}}]}}})).unwrap()];
    app.state.rebuild_task_rows();
    app.state.env_vm.redacted_keys.insert("CUSTOM_VALUE".into());
    app.handle_event(key(KeyCode::Char('A')));
    send_str(&mut app, "private-fixture");
    let frame = render_frame(&mut app, 140, 40);
    assert!(frame.contains("••••") && !frame.contains("private-fixture"));
    reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
    assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
    app.record_foreground_result(
        &ForegroundRequest::RunTask {
            name: "ship".into(),
            args: vec!["--custom-value".into(), "private-fixture".into()],
            force: false,
        },
        0,
        1,
        false,
    );
    assert!(
        !app.state.filtered_command_log()[0]
            .command
            .contains("private-fixture")
    );
}

#[test]
fn review_daemon_replay_and_bulk_upgrade_require_current_queries() {
    use lazymise::{action::Action, app::reducer};
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Jobs);
    seed_full_workspace(&mut app);
    let apply = |app: &mut App, action| {
        reducer::apply_action(&mut app.state, action, &app.loader, &app.runner)
    };
    for op in ["restart", "start", "stop"] {
        app.record_foreground_result(
            &ForegroundRequest::RunMiseCommand {
                args: vec!["daemons".into(), op.into(), "postgres".into()],
                label: format!("daemon:{op}:postgres"),
                wait_for_enter: false,
                reload_after: true,
            },
            0,
            1,
            false,
        );
        app.state.list_states.jobs.select(Some(0));
        reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
        app.handle_event(key(KeyCode::Char('r')));
        assert!(app.state.is_domain_loading(Domain::Daemons));
        assert!(matches!(app.state.overlay, Overlay::None));
        seed_full_workspace(&mut app);
        app.handle_event(key(KeyCode::Char('r')));
        assert!(
            matches!(&app.state.overlay, Overlay::Confirm { command_preview, .. } if command_preview == &format!("mise daemons {op} postgres"))
        );
        app.handle_event(key(KeyCode::Esc));
    }
    for (domain, action) in [
        (Domain::Audit, Action::ToolUpgradeVulnerable),
        (Domain::Outdated, Action::ToolUpgradeAll),
    ] {
        apply(&mut app, action.clone());
        let Overlay::Confirm {
            detail,
            action: pending,
            ..
        } = app.state.overlay.clone()
        else {
            panic!("expected bulk confirmation")
        };
        assert!(detail.starts_with("1 "));
        app.handle_event(key(KeyCode::Esc));
        let generation = app.state.generation;
        app.state.domain_states.invalidate(domain, None);
        apply(&mut app, action.clone());
        assert_eq!(
            app.state.is_domain_loading(domain),
            domain == Domain::Outdated
        );
        assert!(matches!(app.state.overlay, Overlay::None));
        app.state.domain_states.mark_loading(domain, generation);
        apply(&mut app, action.clone());
        assert!(matches!(app.state.overlay, Overlay::None));
        app.state
            .domain_states
            .finish(domain, None, generation, Some("fixture failure".into()));
        apply(&mut app, action);
        assert!(
            app.state
                .active_toast()
                .unwrap()
                .message
                .contains("fixture failure")
        );
        assert!(matches!(app.state.overlay, Overlay::None));
        reducer::execute_confirmed(&mut app.state, pending, &app.runner);
        assert_eq!(app.state.jobs.len(), 3);
    }
}

#[test]
fn review_generate_hints_follow_the_selected_target() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Config);
    let mut items = app.state.build_generate_items();
    for item in &mut items {
        item.label = "label mentioning config".into();
    }
    app.state.overlay = Overlay::GenerateMenu { items, selected: 0 };
    for hint in [
        "mise.toml",
        ".devcontainer/devcontainer.json",
        ".github/workflows/",
        ".git/hooks/pre-commit",
        "Markdown task docs",
        "bin/ executable task stubs",
        "lazy tool stub script",
    ] {
        let frame = render_frame(&mut app, 140, 40);
        assert!(frame.contains(&format!("Outputs: {hint}")), "{frame}");
        app.handle_event(key(KeyCode::Down));
    }
}

#[test]
fn review_option_edits_cannot_expose_or_launch_masked_arguments() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let task = MiseTask {
        name: "ship".into(),
        ..Default::default()
    };
    app.state.tasks = vec![task.clone()];
    app.state.task_info_cache.insert("ship".into(), task);
    app.state.rebuild_task_rows();
    app.state.list_states.tasks.select(Some(1));
    app.state.task_history_cache.insert(
        "ship".into(),
        vec![TaskHistoryEntry {
            args: vec!["--tok".into()],
            ..Default::default()
        }],
    );
    for pending in [false, true] {
        if pending {
            app.state
                .domain_states
                .mark_loading(Domain::Env, app.state.generation);
        }
        app.handle_event(key(KeyCode::Char('A')));
        send_str(&mut app, "--message 'hello world --verbose");
        assert!(!render_frame(&mut app, 140, 40).contains("hello world"));
        for _ in " --verbose".chars() {
            app.handle_event(key(KeyCode::Left));
        }
        app.handle_event(key(KeyCode::Char('\'')));
        assert!(
            matches!(&app.state.overlay, Overlay::TaskArgsForm {extra_args,..}
            if extra_args.value == "--message 'hello world' --verbose")
        );
        app.state
            .domain_states
            .finish(Domain::Env, None, app.state.generation, None);
        assert!(render_frame(&mut app, 140, 40).contains("hello world"));
        app.handle_event(key(KeyCode::Esc));
    }
    for recalled in [false, true] {
        app.handle_event(key(KeyCode::Char('A')));
        if recalled {
            app.handle_event(key(KeyCode::Up));
            send_str(&mut app, "en=private-fixture");
        } else {
            app.handle_event(ctrl('b'));
            send_str(&mut app, "--token private-fixture");
        }
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        app.handle_event(key(KeyCode::Home));
        for _ in 0..7 {
            app.handle_event(key(KeyCode::Right));
        }
        app.handle_event(key(KeyCode::Backspace));
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Esc));
    }
    app.handle_event(key(KeyCode::Char('A')));
    send_str(&mut app, "--token private-fixture");
    app.handle_event(ctrl('u'));
    app.handle_event(ctrl('b'));
    send_str(&mut app, "--target staging");
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(app.state.pending_foreground(),Some(ForegroundRequest::RunTask{args,..}) if args == &["--target","staging"])
    );
}

#[test]
fn review_empty_env_drafts_keep_protection_and_require_explicit_clear() {
    use lazymise::app::reducer;
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Env);
    let source = app
        .state
        .workdir
        .join("parent/mise.prod.toml")
        .display()
        .to_string();
    for create in [true, false] {
        let update = |generation, redacted_keys| {
            AppEvent::MiseData(MiseDataEvent {
                generation,
                domain: Domain::Env,
                log_entry: None,
                payload: MisePayload::Env {
                    extended: BTreeMap::from([(
                        "CUSTOM_VALUE".into(),
                        EnvExtendedEntry {
                            value: "old-fixture".into(),
                            source: Some(source.clone()),
                            tool: None,
                        },
                    )]),
                    redacted_keys,
                    paths: vec![],
                    vars: Default::default(),
                },
            })
        };
        app.handle_event(update(
            app.state.generation,
            BTreeSet::from(["CUSTOM_VALUE".into()]),
        ));
        if create {
            send_str(&mut app, "aCUSTOM_VALUE");
            app.handle_event(key(KeyCode::Tab));
        } else {
            app.handle_event(key(KeyCode::Char('e')));
        }
        reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
        send_str(&mut app, "new-fixture");
        app.handle_event(update(app.state.generation, BTreeSet::new()));
        let frame = render_frame(&mut app, 140, 40);
        assert!(!frame.contains("new-fixture"));
        assert!(frame.contains(if create {
            "mise.local.toml"
        } else {
            "parent/mise.prod.toml"
        }));
        app.handle_event(key(KeyCode::Enter));
        assert!(matches!(app.state.overlay, Overlay::EnvSetForm { .. }));
        assert!(app.state.jobs.is_empty());
        app.handle_event(key(KeyCode::Esc));
    }
    seed_full_workspace(&mut app);
    app.state.list_states.env.select(Some(0));
    app.handle_event(key(KeyCode::Char('e')));
    app.handle_event(key(KeyCode::Backspace));
    app.handle_event(key(KeyCode::Enter));
    assert!(matches!(app.state.overlay, Overlay::EnvSetForm { .. }));
    assert!(app.state.jobs.is_empty());
    app.handle_event(ctrl('u'));
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(&app.state.overlay,Overlay::Confirm{command_preview,..} if command_preview.ends_with(" API_TOKEN="))
    );
    assert!(render_frame(&mut app, 180, 42).contains(" API_TOKEN="));
    let generation = app.state.generation;
    app.handle_event(key(KeyCode::Enter));
    assert!(
        app.state.filtered_command_log()[0]
            .command
            .ends_with(" API_TOKEN=")
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.state.generation == generation || app.state.is_domain_loading(Domain::Env) {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if matches!(event, AppEvent::Runner(_)) || app.state.generation != generation {
            app.handle_event(event);
        }
    }
    assert_eq!(app.state.env_vm.rows[0].key, "API_TOKEN");
    assert_eq!(app.state.env_vm.rows[0].value, "");
}

#[test]
fn review_action_overlays_reject_replaced_targets_in_same_batch() {
    use lazymise::action::Action;
    use lazymise::app::keymap::{help_entries, palette_items};
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    seed_full_workspace(&mut app);
    let generation = app.state.generation;
    let replace = |task| {
        AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Tasks,
            log_entry: None,
            payload: MisePayload::Tasks(vec![task]),
        })
    };
    let first = MiseTask {
        name: "build".into(),
        interactive: true,
        ..Default::default()
    };
    for entry in [':', '?'] {
        let (mut startup, _events) = make_offline_app(Panel::Tasks);
        startup.state.generation = generation;
        startup
            .state
            .domain_states
            .mark_loading(Domain::Tasks, generation);
        startup.handle_event(key(KeyCode::Char(entry)));
        let index = if entry == ':' {
            palette_items(&startup.state, "")
                .iter()
                .position(|b| b.action == Action::OpenUsageStats)
        } else {
            help_entries(&startup.state, "")
                .iter()
                .position(|b| b.action == Action::OpenProfileSwitcher)
        }
        .unwrap();
        match &mut startup.state.overlay {
            Overlay::Help { selected, .. } | Overlay::CommandPalette { selected, .. } => {
                *selected = index
            }
            _ => panic!("expected action menu"),
        }
        let (tx, rx) = mpsc::channel();
        tx.send(key(KeyCode::Enter)).unwrap();
        startup.handle_batch(replace(first.clone()), &rx);
        assert!(matches!(
            (entry, startup.state.overlay),
            (':', Overlay::UsageStats { .. }) | ('?', Overlay::ProfileSwitcher { .. })
        ));
    }
    for entry in [':', '?', 'A'] {
        app.handle_event(replace(first.clone()));
        app.state.list_states.tasks.select(Some(1));
        app.handle_event(key(KeyCode::Char(entry)));
        match &app.state.overlay {
            Overlay::Help { .. } => {
                let index = help_entries(&app.state, "")
                    .iter()
                    .position(|b| b.action == Action::TaskRunBackground)
                    .unwrap();
                if let Overlay::Help { selected, .. } = &mut app.state.overlay {
                    *selected = index;
                }
            }
            Overlay::CommandPalette { .. } => {
                let index = palette_items(&app.state, "")
                    .iter()
                    .position(|b| b.action == Action::TaskRunBackground)
                    .unwrap();
                if let Overlay::CommandPalette { selected, .. } = &mut app.state.overlay {
                    *selected = index;
                }
            }
            Overlay::TaskArgsForm { .. } => send_str(&mut app, "staging"),
            _ => panic!("expected executable overlay"),
        }
        let next = if entry == 'A' {
            MiseTask {
                file: Some("other.toml".into()),
                ..first.clone()
            }
        } else {
            MiseTask {
                name: "deploy".into(),
                ..first.clone()
            }
        };
        let (tx, rx) = mpsc::channel();
        tx.send(key(KeyCode::Enter)).unwrap();
        app.handle_batch(replace(next), &rx);
        assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
        assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
        app.handle_event(key(KeyCode::Esc));
    }
}

#[test]
fn review_tool_and_service_feedback_requires_current_data() {
    use lazymise::{action::Action, app::reducer};
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Config);
    seed_full_workspace(&mut app);
    let generation = app.state.generation;
    let apply = |app: &mut App, action| {
        reducer::apply_action(&mut app.state, action, &app.loader, &app.runner)
    };
    for action in [Action::ToolInstallAll, Action::ToolPrune] {
        app.state
            .domain_states
            .mark_loading(Domain::Tools, generation);
        apply(&mut app, action.clone());
        assert!(matches!(app.state.overlay, Overlay::None));
        app.state
            .domain_states
            .finish(Domain::Tools, None, generation, Some("offline".into()));
        apply(&mut app, action.clone());
        assert!(matches!(app.state.overlay, Overlay::None));
        app.state
            .domain_states
            .finish(Domain::Tools, None, generation, None);
        apply(&mut app, action);
        assert!(matches!(app.state.overlay, Overlay::Confirm { .. }));
        app.handle_event(key(KeyCode::Esc));
    }
    app.state.config_subview = ConfigSubView::Services;
    for domain in [Domain::Daemons, Domain::Deps] {
        seed_full_workspace(&mut app);
        app.state.domain_states.mark_loading(domain, generation);
        let frame = render_frame(&mut app, 150, 44);
        assert!(frame.contains(&format!("Loading {domain}")));
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation,
            domain,
            log_entry: None,
            payload: MisePayload::Error {
                message: "offline".into(),
                target: None,
            },
        }));
        let frame = render_frame(&mut app, 150, 44);
        assert!(frame.contains(&format!("{domain} unavailable")));
        assert!(frame.contains(if domain == Domain::Daemons {
            "cargo"
        } else {
            "postgres"
        }));
        assert!(
            !frame.contains("No daemons configured")
                && !frame.contains("No deps providers configured")
        );
        if domain == Domain::Daemons {
            for action in [Action::DaemonToggleSelected, Action::DaemonRestartSelected] {
                apply(&mut app, action);
                assert!(matches!(app.state.overlay, Overlay::None));
                assert!(
                    !app.state
                        .active_toast()
                        .unwrap()
                        .message
                        .contains("configured")
                );
            }
        }
        app.handle_event(AppEvent::MiseData(MiseDataEvent {
            generation,
            domain,
            log_entry: None,
            payload: if domain == Domain::Daemons {
                MisePayload::Daemons(vec![])
            } else {
                MisePayload::Deps(vec![])
            },
        }));
        assert!(
            render_frame(&mut app, 150, 44).contains(if domain == Domain::Daemons {
                "No daemons configured"
            } else {
                "No deps providers configured"
            })
        );
    }
}

#[test]
fn review_double_click_needs_two_hits_on_the_same_object() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Env);
    let generation = app.state.generation;
    app.state
        .domain_states
        .mark_loading(Domain::Env, generation);
    render_frame(&mut app, 140, 40);
    let env = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Env)
        .unwrap()
        .2;
    app.handle_event(click(env.x, env.y));
    let (tx, rx) = mpsc::channel();
    tx.send(click(env.x, env.y)).unwrap();
    tx.send(click(env.x, env.y)).unwrap();
    let loaded = AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Env,
        payload: MisePayload::Env {
            extended: BTreeMap::from([(
                "API_TOKEN".into(),
                EnvExtendedEntry {
                    value: "private-fixture".into(),
                    source: None,
                    tool: None,
                },
            )]),
            redacted_keys: BTreeSet::from(["API_TOKEN".into()]),
            paths: vec![],
            vars: BTreeMap::new(),
        },
        log_entry: None,
    });
    app.handle_batch(loaded, &rx);
    assert!(!app.state.is_env_revealed("API_TOKEN"));
    render_frame(&mut app, 140, 40);
    app.handle_event(click(env.x, env.y));
    assert!(!app.state.is_env_revealed("API_TOKEN"));
    app.handle_event(click(env.x, env.y));
    assert!(app.state.is_env_revealed("API_TOKEN"));

    app.handle_event(key(KeyCode::Char('1')));
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(
            ["alpha", "ship"]
                .into_iter()
                .map(str::to_owned)
                .chain((0..50).map(|n| format!("zz-{n}")))
                .map(|name| MiseTask {
                    name,
                    interactive: true,
                    ..Default::default()
                })
                .collect(),
        ),
        log_entry: None,
    }));
    render_frame(&mut app, 140, 40);
    let tasks = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Tasks)
        .unwrap()
        .2;
    app.handle_event(click(tasks.x, tasks.y + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "alpha");
    *app.state.list_states.tasks.offset_mut() = 1;
    app.handle_event(click(tasks.x, tasks.y + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "alpha");
    assert!(app.state.pending_foreground().is_none());
    render_frame(&mut app, 140, 40);
    app.handle_event(click(tasks.x, tasks.y + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "ship");
    assert!(app.state.pending_foreground().is_none());
    app.handle_event(click(tasks.x, tasks.y + 1));
    assert!(
        matches!(app.state.pending_foreground(), Some(ForegroundRequest::RunTask { name, .. }) if name == "ship")
    );
}

#[test]
fn review_task_refresh_preserves_identity_and_breaks_double_clicks() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    let generation = app.state.generation;
    let update = |tasks| {
        AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Tasks,
            log_entry: None,
            payload: MisePayload::Tasks(tasks),
        })
    };
    let task = MiseTask {
        name: "ship".into(),
        interactive: true,
        ..Default::default()
    };
    let other = MiseTask {
        name: "alpha".into(),
        ..task.clone()
    };
    app.handle_event(update(vec![task.clone()]));
    render_frame(&mut app, 140, 40);
    let inner = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Tasks)
        .unwrap()
        .2;
    app.handle_event(click(inner.x, inner.y + 1));
    app.handle_event(update(vec![other.clone(), task.clone()]));
    assert_eq!(app.state.selected_task().unwrap().name, "ship");
    app.handle_event(click(inner.x, inner.y + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "ship");
    assert!(app.state.pending_foreground().is_none());
    render_frame(&mut app, 140, 40);
    app.handle_event(click(inner.x, inner.y + 1));
    assert_eq!(app.state.selected_task().unwrap().name, "alpha");
    assert!(app.state.pending_foreground().is_none());
    let (tx, rx) = mpsc::channel();
    for code in [
        KeyCode::Enter,
        KeyCode::Char('T'),
        KeyCode::Char('f'),
        KeyCode::Char('A'),
    ] {
        tx.send(key(code)).unwrap();
    }
    app.handle_batch(
        update(vec![
            MiseTask {
                source: "different.toml".into(),
                ..other
            },
            task,
        ]),
        &rx,
    );
    assert!(app.state.selected_task().is_none());
    assert!(matches!(app.state.overlay, Overlay::None));
    assert!(app.state.jobs.is_empty() && app.state.pending_foreground().is_none());
    app.handle_event(key(KeyCode::Char('j')));
    app.handle_event(key(KeyCode::Enter));
    assert!(
        matches!(app.state.pending_foreground(),Some(ForegroundRequest::RunTask{name,..}) if name=="alpha")
    );
}

#[test]
fn review_task_field_privacy_includes_values_and_empty_aliases() {
    use lazymise::app::reducer;
    if run_isolated() {
        return;
    }
    for flag in [
        json!({"name":"assignment","arg":{"name":"value"}}),
        json!({"name":"assignment","arg":{"choices":["API_TOKEN=private-fixture"]}}),
        json!({"name":"public","long":["public","custom-value"],"short":"p","help":"private-fixture","arg":{"name":"value"}}),
        json!({"name":"public","short":"p","help":"private-fixture","arg":{"name":"custom-value","choices":["private-fixture"]}}),
    ] {
        let (mut app, _rx) = make_offline_app(Panel::Tasks);
        seed_full_workspace(&mut app);
        app.state.tasks = vec![
            serde_json::from_value(json!({
                "name":"ship", "interactive":true, "usage_spec":{"cmd":{"flags":[flag]}}
            }))
            .unwrap(),
        ];
        app.state.rebuild_task_rows();
        app.state.list_states.tasks.select(Some(1));
        app.state.env_vm.redacted_keys.insert("CUSTOM_VALUE".into());
        app.handle_event(key(KeyCode::Char('A')));
        if flag["name"] == "public" {
            assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
            reducer::trigger_hot_reload(&mut app.state, &app.loader, false);
            send_str(&mut app, "private-fixture");
            app.handle_event(key(KeyCode::Enter));
            assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
            assert!(app.state.pending_foreground().is_none());
        } else {
            if flag["arg"]["choices"].is_array() {
                app.handle_event(key(KeyCode::Right));
            } else {
                send_str(&mut app, "API_TOKEN=private-fixture");
            }
            let frame = render_frame(&mut app, 140, 40);
            assert!(frame.contains("••••") && !frame.contains("private-fixture"));
            app.handle_event(key(KeyCode::Enter));
            let req = app.state.take_foreground_request().unwrap();
            assert!(
                matches!(&req, ForegroundRequest::RunTask {args,..} if args == &["--assignment","API_TOKEN=private-fixture"])
            );
            app.record_foreground_result(&req, 0, 1, false);
            assert!(
                !app.state.filtered_command_log()[0]
                    .command
                    .contains("private-fixture")
            );
        }
    }
}

#[test]
fn review_env_failures_hide_diagnostics_and_retain_status() {
    if run_isolated() {
        return;
    }
    let (mut app, rx) = make_offline_app(Panel::Env);
    app.state.show_internal_commands = true;
    for (domain, profile, command, code) in [
        (Domain::Env, "bad-env", "env --json-extended", 9),
        (Domain::Env, "bad-path", "env --paths", 9),
        (Domain::Env, "bad-redacted", "env --redacted --json", 9),
        (Domain::Env, "bad-output", "env --redacted --json", 0),
        (Domain::Config, "bad-config", "config ls --json", 9),
        (Domain::Config, "bad-json", "config ls --json", 0),
    ] {
        let generation = app.loader.next_generation();
        app.state.generation = generation;
        app.loader
            .request_domain(generation, Some(profile.into()), domain, None);
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if let AppEvent::MiseData(data) = &event
                && data.generation == generation
            {
                let log = data.log_entry.as_ref().unwrap();
                assert!(log.command.ends_with(command));
                assert!(
                    matches!(log.status, JobStatus::Failed {code: actual, ..} if actual == code)
                );
                assert!(!log.summary.as_deref().unwrap().contains("private-fixture"));
                app.handle_event(event);
                break;
            }
        }
        let error = app.state.domain_error(domain).unwrap();
        assert!(error.contains(command) && !error.contains("private-fixture"));
        assert!(error.contains(if code == 0 {
            "invalid output"
        } else {
            "exited 9"
        }));
        assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
    }
    assert_eq!(app.state.filtered_command_log().len(), 6);
    app.handle_event(key(KeyCode::Char('5')));
    app.state.list_states.jobs.select(Some(0));
    assert!(!render_frame(&mut app, 140, 40).contains("private-fixture"));
    app.state.filters.jobs = "private-fixture".into();
    assert!(app.state.filtered_command_log().is_empty());
}

#[test]
fn review_env_empty_results_require_a_successful_query() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Env);
    let generation = app.state.generation;
    for view in [EnvSubView::Vars, EnvSubView::Paths, EnvSubView::Detail] {
        app.state.env_subview = view;
        app.state
            .domain_states
            .mark_loading(Domain::Env, generation);
        let loading = render_frame(&mut app, 140, 40);
        assert!(loading.contains("Loading environment") && !loading.contains("ENV (0"));
        app.state
            .domain_states
            .finish(Domain::Env, None, generation, Some("unavailable".into()));
        let failed = render_frame(&mut app, 140, 40);
        assert!(failed.contains("Env failed") && !failed.contains("ENV (0"));
        for frame in [loading, failed] {
            assert!(!frame.contains("PATH INSPECTOR") && !frame.contains("TEMPLATE VARS"));
        }
        app.state
            .domain_states
            .finish(Domain::Env, None, generation, None);
        let ready = render_frame(&mut app, 140, 40);
        assert!(ready.contains("ENV (0"));
        assert!(ready.contains(match view {
            EnvSubView::Vars => "TEMPLATE VARS",
            EnvSubView::Paths => "PATH INSPECTOR",
            EnvSubView::Detail => "No variables in filter",
        }));
    }
}

#[test]
fn review_editor_command_redacts_secrets_and_parse_errors() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Config);
    seed_full_workspace(&mut app);
    app.state.list_states.config.select(Some(0));
    let cfg_path = app.state.config_vm.rows[0].entry.path.clone();

    let prev_editor = std::env::var_os("EDITOR");
    unsafe {
        std::env::set_var("EDITOR", "env API_TOKEN=fixture-secret code --wait");
    }
    app.handle_event(key(KeyCode::Char('e')));
    let req = app.state.take_foreground_request().unwrap();
    match &req {
        ForegroundRequest::EditFile {
            argv, display_argv, ..
        } => {
            assert_eq!(argv[0], "env");
            assert!(argv.iter().any(|a| a == "API_TOKEN=fixture-secret"));
            assert!(!display_argv.iter().any(|a| a.contains("fixture-secret")));
            assert!(display_argv.iter().any(|a| a == "API_TOKEN=••••••••"));
            assert!(display_argv.iter().any(|a| a == "--wait"));
            assert!(display_argv.iter().any(|a| a == &cfg_path));
        }
        other => panic!("expected EditFile, got {other:?}"),
    }
    app.record_foreground_result(&req, 0, 12, false);
    assert!(
        !app.state
            .filtered_command_log()
            .iter()
            .any(|e| e.command.contains("fixture-secret"))
    );
    assert!(
        !app.state
            .jobs
            .values()
            .any(|j| j.command_display.contains("fixture-secret")
                || j.lines.iter().any(|l| l.text.contains("fixture-secret")))
    );
    app.handle_event(key(KeyCode::Char('5')));
    app.state.list_states.jobs.select(Some(0));
    assert!(!render_frame(&mut app, 140, 40).contains("fixture-secret"));

    app.handle_event(key(KeyCode::Char('4')));
    unsafe {
        std::env::set_var("EDITOR", "env API_TOKEN=fixture-secret \"unterminated");
    }
    app.handle_event(key(KeyCode::Char('e')));
    assert!(app.state.pending_foreground().is_none());
    let toast = app.state.active_toast().unwrap();
    assert!(!toast.message.contains("fixture-secret"));

    match prev_editor {
        Some(v) => unsafe { std::env::set_var("EDITOR", v) },
        None => unsafe { std::env::remove_var("EDITOR") },
    }
}

#[test]
fn review_jump_hints_reject_stale_row_and_block_kill() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Jobs);
    app.state.show_internal_commands = true;
    app.state.active_panel = Panel::Jobs;
    app.state.focus = FocusArea::Log;
    app.state.log_mode = LogPanelMode::Expanded;

    let job_a = JobId(1);
    let job_b = JobId(2);
    for (id, name) in [(job_a, "task:a"), (job_b, "task:b")] {
        app.state.jobs.insert(
            id,
            JobRecord {
                id,
                label: name.into(),
                task_name: Some(name.into()),
                task_replay: None,
                command_display: format!("mise run {name}"),
                pid: Some(999_999),
                started_at: Instant::now(),
                status: JobStatus::Running,
                lines: vec![],
            },
        );
        app.state.command_log.record(
            CommandSource::User,
            format!("mise run {name}"),
            Some(id),
            JobStatus::Running,
            None,
        );
    }
    // Most recent first: row 0 = job_b, row 1 = job_a
    app.state.list_states.jobs.select(Some(0));
    app.state.selected_job_id = Some(job_b);
    render_frame(&mut app, 140, 40);
    app.handle_event(key(KeyCode::Char(';')));
    render_frame(&mut app, 140, 40);

    // Internal query result arrives in the same batch as `h` (row 1 = job_a) and `K` (kill)
    let (tx, rx) = mpsc::channel();
    tx.send(key(KeyCode::Char('h'))).unwrap();
    tx.send(key(KeyCode::Char('K'))).unwrap();
    let generation = app.state.generation;
    app.handle_batch(
        AppEvent::MiseData(MiseDataEvent {
            generation,
            domain: Domain::Tasks,
            payload: MisePayload::Tasks(vec![]),
            log_entry: Some(CommandLogEntry {
                id: 0,
                timestamp: std::time::SystemTime::now(),
                source: CommandSource::Internal,
                command: "mise tasks ls --json".into(),
                job_id: None,
                status: JobStatus::Success { duration_ms: 1 },
                summary: None,
            }),
        }),
        &rx,
    );

    assert!(matches!(app.state.overlay, Overlay::Invalidated(_)));
    assert!(matches!(
        app.state.jobs.get(&job_b).unwrap().status,
        JobStatus::Running
    ));
    assert!(matches!(
        app.state.jobs.get(&job_a).unwrap().status,
        JobStatus::Running
    ));
}

#[test]
fn review_floating_toast_blocks_click_through_to_list() {
    if run_isolated() {
        return;
    }
    let (mut app, _rx) = make_offline_app(Panel::Tasks);
    let generation = app.state.generation;
    app.handle_event(AppEvent::MiseData(MiseDataEvent {
        generation,
        domain: Domain::Tasks,
        payload: MisePayload::Tasks(
            ["t1", "t2", "t3", "t4", "t5"]
                .into_iter()
                .map(|name| MiseTask {
                    name: name.into(),
                    interactive: true,
                    ..Default::default()
                })
                .collect(),
        ),
        log_entry: None,
    }));
    app.state.list_states.tasks.select(Some(1));
    assert_eq!(app.state.selected_task().unwrap().name, "t1");
    render_frame(&mut app, 40, 16);
    app.handle_event(key(KeyCode::Char('F')));
    render_frame(&mut app, 40, 16);
    let toast = app
        .layout_map
        .toast_area
        .expect("floating toast card should be rendered at 40x16");
    let tasks = app
        .layout_map
        .sidebar_panels
        .iter()
        .find(|(p, _, _)| *p == Panel::Tasks)
        .unwrap()
        .2;
    // Find a coordinate covered by both the toast card and a different task row (not t1 at tasks.y + 1)
    let covered_row = (tasks.y + 2..tasks.y + tasks.height)
        .find(|&row| row >= toast.y && row < toast.y + toast.height)
        .expect("toast should overlap a task row at 40x16");
    let covered_col = toast.x.max(tasks.x);
    app.handle_event(click(covered_col, covered_row));
    app.handle_event(click(covered_col, covered_row));
    assert_eq!(app.state.selected_task().unwrap().name, "t1");
    assert!(app.state.pending_foreground().is_none());
}
