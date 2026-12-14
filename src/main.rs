use std::io::{self, IsTerminal};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use lazymise::action::ToastLevel;
use lazymise::app::state::WakeupSchedule;
use lazymise::app::{App, ForegroundRequest};
use lazymise::cli::{Cli, Command};
use lazymise::events::AppEvent;
use lazymise::runner::{BackgroundRunner, build_editor_args, run_foreground, split_shell_words};
use lazymise::stats::{UsageStore, default_stats_path, format_cli_report, normalize_project_key};
use lazymise::ui;

const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// Explicit 4-state handshake for pausing the input thread during foreground TTY handoff.
/// Replaces the 3-bool `(paused, ack_paused, shutdown)` struct (8 combinations, 4 illegal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InputThreadState {
    #[default]
    Running,
    Pausing,
    Paused,
    ShuttingDown,
}

struct InputPauseHandle {
    sync: Arc<(Mutex<InputThreadState>, Condvar)>,
}

impl InputPauseHandle {
    fn pause(&self) {
        let (lock, cvar) = &*self.sync;
        let mut st = lock.lock().expect("input control mutex poisoned");
        if *st == InputThreadState::Running {
            *st = InputThreadState::Pausing;
        }
        while *st == InputThreadState::Pausing {
            st = cvar.wait(st).expect("input control condvar poisoned");
        }
    }

    fn resume(&self) {
        let (lock, cvar) = &*self.sync;
        let mut st = lock.lock().expect("input control mutex poisoned");
        if matches!(*st, InputThreadState::Pausing | InputThreadState::Paused) {
            *st = InputThreadState::Running;
            cvar.notify_all();
        }
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.sync;
        let mut st = lock.lock().expect("input control mutex poisoned");
        *st = InputThreadState::ShuttingDown;
        cvar.notify_all();
    }
}

fn spawn_input_thread(tx: mpsc::Sender<AppEvent>) -> InputPauseHandle {
    let sync = Arc::new((Mutex::new(InputThreadState::Running), Condvar::new()));
    let worker_sync = Arc::clone(&sync);

    thread::spawn(move || {
        let (lock, cvar) = &*worker_sync;
        loop {
            {
                let mut st = lock.lock().expect("input control mutex poisoned");
                while *st != InputThreadState::Running {
                    if *st == InputThreadState::ShuttingDown {
                        return;
                    }
                    if *st == InputThreadState::Pausing {
                        *st = InputThreadState::Paused;
                        cvar.notify_all();
                    }
                    st = cvar.wait(st).expect("input control condvar poisoned");
                }
            }

            if let Ok(true) = event::poll(Duration::from_millis(25))
                && let Ok(ev) = event::read()
            {
                let mapped = match ev {
                    Event::Key(k) if k.kind == KeyEventKind::Press => Some(AppEvent::Key(k)),
                    Event::Mouse(m) => Some(AppEvent::Mouse(m)),
                    Event::Resize(w, h) => Some(AppEvent::Resize(w, h)),
                    _ => None,
                };
                if let Some(app_ev) = mapped
                    && tx.send(app_ev).is_err()
                {
                    break;
                }
            }
        }
    });

    InputPauseHandle { sync }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(Command::Stats {
        project,
        cwd,
        top,
        json,
        reset,
    }) = cli.command
    {
        return run_stats_cli(cli.dir, project, cwd, top, json, reset);
    }

    if std::env::var_os("LAZYMISE_NESTED").is_some_and(|v| !v.is_empty() && v != "0") {
        anyhow::bail!(
            "lazymise is already running in this session; nested lazymise sessions are disabled."
        );
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        anyhow::bail!(
            "lazymise requires an interactive terminal (TTY). Run it directly in a terminal (or press `T` in lazymise for foreground TTY)."
        );
    }
    let workdir = match cli.dir {
        Some(d) => std::path::absolute(d)?,
        None => std::env::current_dir()?,
    };

    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.hide_cursor()?;

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let input_handle = spawn_input_thread(tx.clone());

    let mut app = App::new(workdir, cli.env, cli.tab.into(), tx);
    if let Err(err) = app.state.stats.enable_persistence(default_stats_path()) {
        app.state.push_toast(
            ToastLevel::Error,
            format!("Failed to load usage stats: {err:#}"),
        );
    }
    let (res, mut app) = run_app(&mut terminal, app, rx, &input_handle);
    let saved = app.state.stats.flush();

    input_handle.shutdown();

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    res.and(saved)
}

#[allow(clippy::disallowed_methods)]
fn run_stats_cli(
    dir: Option<std::path::PathBuf>,
    project: Option<std::path::PathBuf>,
    cwd: bool,
    top: usize,
    json: bool,
    reset: bool,
) -> Result<()> {
    let path = default_stats_path();
    anyhow::ensure!(
        !reset || dir.is_none() || cwd || project.is_some(),
        "stats --reset with -C requires --cwd or --project"
    );
    let directory = |p: std::path::PathBuf| -> Result<std::path::PathBuf> {
        anyhow::ensure!(p.is_dir(), "invalid project directory: {}", p.display());
        let canonical = p.canonicalize()?;
        anyhow::ensure!(canonical.to_str().is_some(), "project path is not UTF-8");
        Ok(canonical)
    };
    let base = match dir {
        Some(d) => directory(d)?,
        None => std::env::current_dir()?,
    };
    let project_filter = match project {
        Some(p) => {
            anyhow::ensure!(!p.as_os_str().is_empty(), "empty project directory");
            Some(directory(base.join(p))?)
        }
        None if cwd => Some(directory(base)?),
        None => None,
    };

    if reset {
        let project = project_filter.as_ref().map(|p| p.to_string_lossy());
        let project = project.as_deref();
        UsageStore::reset_at(&path, project)?;
        if let Some(key) = project {
            println!("Cleared usage stats for project: {key}");
        } else {
            println!("Cleared all usage stats at {}", path.display());
        }
        return Ok(());
    }

    let store = UsageStore::load_from(&path)?;
    if json {
        if let Some(ref proj) = project_filter {
            let key = normalize_project_key(proj);
            let scope = store.projects.get(&key).cloned().unwrap_or_default();
            println!("{}", serde_json::to_string_pretty(&scope)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&store)?);
        }
    } else {
        print!(
            "{}",
            format_cli_report(&store, project_filter.as_deref(), top)
        );
    }
    Ok(())
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut app: App,
    rx: mpsc::Receiver<AppEvent>,
    input_handle: &InputPauseHandle,
) -> (Result<()>, App) {
    let res = run_app_loop(terminal, &mut app, rx, input_handle);
    (res, app)
}

fn run_app_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: mpsc::Receiver<AppEvent>,
    input_handle: &InputPauseHandle,
) -> Result<()> {
    let mut last_tick = Instant::now();

    while !app.state.is_exiting() {
        if app.state.dirty {
            terminal.draw(|frame| ui::render(frame, &mut app.state, &mut app.layout_map))?;
            app.state.dirty = false;
        }

        if let Some(req) = app.state.take_foreground_request() {
            handle_foreground(terminal, app, req, input_handle);
            // Drain any stale queued input events that arrived right before pause
            while let Ok(ev) = rx.try_recv() {
                if !matches!(ev, AppEvent::Key(_) | AppEvent::Mouse(_)) {
                    app.handle_event(ev);
                }
            }
            app.state.dirty = true;
            last_tick = Instant::now();
            continue;
        }

        match app.state.wakeup_schedule() {
            WakeupSchedule::Animate => {
                let wait = TICK_INTERVAL.saturating_sub(last_tick.elapsed());
                match rx.recv_timeout(wait) {
                    Ok(ev) => {
                        app.handle_event(ev);
                        while !app.state.is_exiting()
                            && let Ok(more) = rx.try_recv()
                        {
                            app.handle_event(more);
                        }
                        if last_tick.elapsed() >= TICK_INTERVAL {
                            app.handle_event(AppEvent::Tick);
                            last_tick = Instant::now();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        app.handle_event(AppEvent::Tick);
                        last_tick = Instant::now();
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            WakeupSchedule::Deadline(at) => {
                // Sleep until exact expiry (toasts / secret reveal TTL / Ctrl-C arm) with 0 polling!
                let wait = at.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(ev) => {
                        app.handle_event(ev);
                        while !app.state.is_exiting()
                            && let Ok(more) = rx.try_recv()
                        {
                            app.handle_event(more);
                        }
                        last_tick = Instant::now();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        app.handle_event(AppEvent::Tick);
                        last_tick = Instant::now();
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            WakeupSchedule::Idle => {
                // Truly idle: block with 0% CPU until an input, resize, or async loader event arrives
                match rx.recv() {
                    Ok(ev) => {
                        app.handle_event(ev);
                        while !app.state.is_exiting()
                            && let Ok(more) = rx.try_recv()
                        {
                            app.handle_event(more);
                        }
                        last_tick = Instant::now();
                    }
                    Err(_) => break,
                }
            }
        }
    }

    app.runner.kill_all();
    Ok(())
}

fn handle_foreground(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    req: ForegroundRequest,
    input_handle: &InputPauseHandle,
) {
    let workdir = app.state.workdir.clone();
    let profile = app.state.profile.clone();

    input_handle.pause();

    let result = match &req {
        ForegroundRequest::RunTask { name, args, force } => {
            let mise_args = BackgroundRunner::task_args(name.clone(), args.clone(), *force);
            let full = BackgroundRunner::build_mise_args(&workdir, &profile, &mise_args);
            run_foreground(terminal, &workdir, "mise", &full, true, true)
                .map(|(code, ms)| (code, ms, false))
        }
        ForegroundRequest::WatchTask { name } => {
            let mise_args = vec!["watch".to_string(), "-t".to_string(), name.clone()];
            let full = BackgroundRunner::build_mise_args(&workdir, &profile, &mise_args);
            run_foreground(terminal, &workdir, "mise", &full, true, true)
                .map(|(code, ms)| (code, ms, false))
        }
        ForegroundRequest::EditFile { path, line } => {
            let editor_raw = std::env::var("EDITOR")
                .or_else(|_| std::env::var("VISUAL"))
                .unwrap_or_else(|_| "nvim".to_string());
            match split_shell_words(&editor_raw) {
                Ok(mut words) if !words.is_empty() => {
                    let program = words.remove(0);
                    let final_args = build_editor_args(&program, &words, path, *line);
                    run_foreground(terminal, &workdir, &program, &final_args, false, true)
                        .map(|(code, ms)| (code, ms, true))
                }
                Ok(_) => Err(anyhow::anyhow!("$EDITOR is empty")),
                Err(err) => Err(err),
            }
        }
        ForegroundRequest::RunMiseCommand {
            args,
            wait_for_enter,
            reload_after,
            ..
        } => {
            let full = BackgroundRunner::build_mise_args(&workdir, &profile, args);
            run_foreground(terminal, &workdir, "mise", &full, *wait_for_enter, true)
                .map(|(code, ms)| (code, ms, *reload_after))
        }
    };

    input_handle.resume();

    match result {
        Ok((code, ms, reload_after)) => {
            app.record_foreground_result(&req, code, ms, reload_after);
        }
        Err(err) => {
            app.state
                .push_toast(ToastLevel::Error, format!("Foreground error: {err}"));
        }
    }
}
