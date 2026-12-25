use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::process::{CommandExt, ExitStatusExt},
};

use crate::action::ProfileSpec;
use crate::events::{AppEvent, JobId, JobOutputLine, RunnerEvent};

const SIGKILL_GRACE: Duration = Duration::from_millis(400);
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_LINE_BYTES: usize = 65_536;

/// Explicit lifecycle phase for an active background process inside `BackgroundRunner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobPhase {
    Queued,
    Spawning,
    StopOnStart,
    CancelledBeforeSpawn,
    /// Process group `pid` is live.
    Running {
        pid: u32,
    },
    /// `SIGTERM` has been sent and a single `SIGKILL` escalation timer is active.
    Terminating {
        pid: u32,
    },
    Escalated,
}

impl JobPhase {
    fn escalate(&mut self) {
        if let Self::Terminating { pid } = *self {
            send_process_group_signal(pid, SignalKind::Kill);
            *self = Self::Escalated;
        }
    }

    fn request_stop(&mut self) -> (KillOutcome, Option<u32>) {
        match *self {
            Self::Queued => {
                *self = Self::CancelledBeforeSpawn;
                (KillOutcome::CancelledBeforeSpawn, None)
            }
            Self::Spawning => {
                *self = Self::StopOnStart;
                (KillOutcome::StopOnStart, None)
            }
            Self::Running { pid } => {
                *self = Self::Terminating { pid };
                send_process_group_signal(pid, SignalKind::Term);
                (KillOutcome::SentSigterm, Some(pid))
            }
            _ => (KillOutcome::AlreadyTerminating, None),
        }
    }
}

/// Outcome of requesting termination of a background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillOutcome {
    /// Transitioned `Running -> Terminating`, sent `SIGTERM`, and scheduled `SIGKILL` escalation.
    SentSigterm,
    StopOnStart,
    CancelledBeforeSpawn,
    AlreadyTerminating,
    /// Job is no longer active.
    NotRunning,
}

/// Manages concurrent background processes with unique `JobId`s, Unix process-group isolation,
/// graceful kill (`SIGTERM` -> `SIGKILL`), UTF-8-safe streaming with `\r` progress overwrite,
/// and automatic cleanup on `Drop`.
pub struct BackgroundRunner {
    tx: Sender<AppEvent>,
    next_id: AtomicU64,
    active_jobs: Arc<Mutex<HashMap<JobId, JobPhase>>>,
}

impl BackgroundRunner {
    pub fn new(tx: Sender<AppEvent>) -> Self {
        Self {
            tx,
            next_id: AtomicU64::new(1),
            active_jobs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn allocate_job_id(&self) -> JobId {
        JobId(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Build `mise` CLI arguments with `-C <workdir>` and optional `-E <profile>` prepended.
    pub fn build_mise_args(workdir: &Path, profile: &ProfileSpec, args: &[String]) -> Vec<String> {
        let mut full = Vec::with_capacity(args.len() + 4);
        full.push("-C".to_string());
        full.push(workdir.display().to_string());
        if let Some(env_name) = profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            full.push("-E".to_string());
            full.push(env_name.to_string());
        }
        full.extend(args.iter().cloned());
        full
    }

    /// Spawn a background `mise` command (e.g. `["run", "check"]`), injecting `-C <dir>` and optional `-E <profile>`.
    pub fn spawn_mise_command(
        &self,
        workdir: PathBuf,
        profile: ProfileSpec,
        args: Vec<String>,
    ) -> JobId {
        let full_args = Self::build_mise_args(&workdir, &profile, &args);
        self.spawn_command(workdir, "mise".to_string(), full_args, Vec::new())
    }

    /// Spawn a background `mise run <task> [extra_args...]` job.
    pub fn spawn_mise_task(
        &self,
        workdir: PathBuf,
        profile: ProfileSpec,
        task_name: String,
        extra_args: Vec<String>,
        force: bool,
    ) -> JobId {
        let args = Self::task_args(task_name, extra_args, force);
        self.spawn_mise_command(workdir, profile, args)
    }

    pub fn task_args(task_name: String, extra_args: Vec<String>, force: bool) -> Vec<String> {
        let mut args = vec!["run".to_string()];
        if force {
            args.push("--force".to_string());
        }
        args.push(task_name);
        if !extra_args.is_empty() {
            args.push("--".to_string());
            args.extend(extra_args);
        }
        args
    }

    /// Spawn an arbitrary background command with process-group isolation and live output streaming.
    pub fn spawn_command(
        &self,
        workdir: PathBuf,
        program: String,
        args: Vec<String>,
        envs: Vec<(String, String)>,
    ) -> JobId {
        let job_id = self.allocate_job_id();
        self.spawn_command_with_id(job_id, workdir, program, args, envs);
        job_id
    }

    /// Spawn a command bound to a pre-allocated `JobId`.
    #[allow(clippy::disallowed_methods)] // explicit I/O boundary
    pub fn spawn_command_with_id(
        &self,
        job_id: JobId,
        workdir: PathBuf,
        program: String,
        args: Vec<String>,
        envs: Vec<(String, String)>,
    ) {
        #[cfg(test)]
        crate::render_contract::record_io();
        if let Ok(mut map) = self.active_jobs.lock() {
            map.insert(job_id, JobPhase::Queued);
        }

        let tx = self.tx.clone();
        let active_jobs = Arc::clone(&self.active_jobs);

        thread::spawn(move || {
            let start = Instant::now();

            let mut cmd = Command::new(&program);
            cmd.args(&args)
                .current_dir(&workdir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            for (k, v) in envs {
                cmd.env(k, v);
            }

            // Keep the marker authoritative even if a caller supplies an env override.
            cmd.env("LAZYMISE_NESTED", "1");

            #[cfg(unix)]
            // Create a new session via `setsid()` so the child both becomes its own process-group
            // leader (for `killpg`) and completely detaches from the parent's controlling `/dev/tty`.
            // Without detaching, interactive programs that open `/dev/tty` receive SIGTTIN/SIGTTOU
            // from the kernel and freeze indefinitely in Stopped state.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }

            let may_start = active_jobs.lock().is_ok_and(|mut map| {
                if let Some(phase @ JobPhase::Queued) = map.get_mut(&job_id) {
                    *phase = JobPhase::Spawning;
                    true
                } else {
                    map.remove(&job_id);
                    false
                }
            });
            if !may_start {
                let _ = tx.send(AppEvent::Runner(RunnerEvent::Started { job_id, pid: None }));
                let _ = tx.send(AppEvent::Runner(RunnerEvent::Finished {
                    job_id,
                    exit_code: 143,
                    duration_ms: 0,
                    killed: true,
                }));
                return;
            }

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    remove_active_job(&active_jobs, job_id, None);
                    let _ = tx.send(AppEvent::Runner(RunnerEvent::Started { job_id, pid: None }));
                    let _ = tx.send(AppEvent::Runner(RunnerEvent::Output {
                        job_id,
                        line: JobOutputLine {
                            text: format!("error: failed to spawn {program}: {err}"),
                            is_stderr: true,
                        },
                        overwrite_last: false,
                    }));
                    let _ = tx.send(AppEvent::Runner(RunnerEvent::Finished {
                        job_id,
                        exit_code: 127,
                        duration_ms: start.elapsed().as_millis(),
                        killed: false,
                    }));
                    return;
                }
            };

            let pid = child.id();
            let raced_kill = if let Ok(mut map) = active_jobs.lock() {
                match map.get_mut(&job_id) {
                    Some(phase @ JobPhase::Spawning) => {
                        *phase = JobPhase::Running { pid };
                        false
                    }
                    Some(phase @ JobPhase::StopOnStart) => {
                        *phase = JobPhase::Terminating { pid };
                        true
                    }
                    _ => false,
                }
            } else {
                false
            };

            let _ = tx.send(AppEvent::Runner(RunnerEvent::Started {
                job_id,
                pid: Some(pid),
            }));

            if raced_kill {
                let _ = tx.send(AppEvent::Runner(RunnerEvent::Terminating { job_id }));
                send_process_group_signal(pid, SignalKind::Term);
                schedule_sigkill_escalation(Arc::clone(&active_jobs), job_id, pid);
            }

            let finished = AtomicBool::new(false);
            let (exit_code, was_killed) = thread::scope(|scope| {
                if let Some(out) = child.stdout.take() {
                    scope.spawn(|| {
                        stream_pipe(
                            #[cfg(unix)]
                            out.as_raw_fd(),
                            out,
                            job_id,
                            false,
                            &tx,
                            &finished,
                        )
                    });
                }
                if let Some(err) = child.stderr.take() {
                    scope.spawn(|| {
                        stream_pipe(
                            #[cfg(unix)]
                            err.as_raw_fd(),
                            err,
                            job_id,
                            true,
                            &tx,
                            &finished,
                        )
                    });
                }
                #[cfg(unix)]
                let exited = loop {
                    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
                    if unsafe {
                        libc::waitid(
                            libc::P_PID,
                            pid as _,
                            info.as_mut_ptr(),
                            libc::WEXITED | libc::WNOWAIT,
                        )
                    } == 0
                    {
                        break true;
                    }
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        break false;
                    }
                };
                #[cfg(not(unix))]
                let exited = false;
                let phase = if exited {
                    remove_active_job(&active_jobs, job_id, Some(pid))
                } else {
                    None
                };
                let status = child.wait();
                finished.store(true, Ordering::Release);
                let phase = phase.or_else(|| remove_active_job(&active_jobs, job_id, None));
                let killed = matches!(
                    phase,
                    Some(JobPhase::Terminating { .. } | JobPhase::Escalated)
                ) && status.as_ref().is_ok_and(|s| s.code().is_none());
                (status.map(exit_status_code).unwrap_or(1), killed)
            });

            let _ = tx.send(AppEvent::Runner(RunnerEvent::Finished {
                job_id,
                exit_code,
                duration_ms: start.elapsed().as_millis(),
                killed: was_killed,
            }));
        });
    }

    /// Terminate a running job's process group cleanly (`SIGTERM`, escalating to `SIGKILL` after grace period).
    /// Strictly idempotent: calling again while already terminating does not re-send signals or spawn extra threads.
    pub fn kill_job_checked(&self, job_id: JobId) -> KillOutcome {
        let transition = {
            let Ok(mut map) = self.active_jobs.lock() else {
                return KillOutcome::NotRunning;
            };
            map.get_mut(&job_id)
                .map(JobPhase::request_stop)
                .unwrap_or((KillOutcome::NotRunning, None))
        };

        if let (KillOutcome::SentSigterm, Some(pid)) = transition {
            let _ = self
                .tx
                .send(AppEvent::Runner(RunnerEvent::Terminating { job_id }));
            schedule_sigkill_escalation(Arc::clone(&self.active_jobs), job_id, pid);
        }

        transition.0
    }

    /// Convenience wrapper returning `true` when this call initiated termination/cancellation.
    pub fn kill_job(&self, job_id: JobId) -> bool {
        matches!(
            self.kill_job_checked(job_id),
            KillOutcome::SentSigterm | KillOutcome::CancelledBeforeSpawn | KillOutcome::StopOnStart
        )
    }

    /// Terminate all active background jobs synchronously (called on clean shutdown or `Drop`)
    /// so no child process trees survive as orphans.
    pub fn kill_all(&self) {
        {
            let Ok(mut map) = self.active_jobs.lock() else {
                return;
            };
            for phase in map.values_mut() {
                phase.request_stop();
            }
        }

        let deadline = Instant::now() + SIGKILL_GRACE;
        while Instant::now() < deadline {
            if self.running_count() == 0 {
                return;
            }
            thread::sleep(KILL_POLL_INTERVAL);
        }

        if let Ok(mut map) = self.active_jobs.lock() {
            for phase in map.values_mut() {
                phase.escalate();
            }
        }

        let reap_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < reap_deadline {
            if self.running_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn running_count(&self) -> usize {
        self.active_jobs.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn is_running(&self, job_id: JobId) -> bool {
        self.active_jobs
            .lock()
            .map(|m| m.contains_key(&job_id))
            .unwrap_or(false)
    }
}

impl Drop for BackgroundRunner {
    fn drop(&mut self) {
        self.kill_all();
    }
}

fn remove_active_job(
    active_jobs: &Arc<Mutex<HashMap<JobId, JobPhase>>>,
    job_id: JobId,
    exited_leader: Option<u32>,
) -> Option<JobPhase> {
    let deadline = Instant::now() + SIGKILL_GRACE;
    loop {
        let mut map = active_jobs.lock().ok()?;
        if let Some(phase) = map.get_mut(&job_id) {
            match *phase {
                JobPhase::Running { pid } if exited_leader == Some(pid) => {
                    send_process_group_signal(pid, SignalKind::Kill);
                }
                JobPhase::Terminating { pid } if exited_leader == Some(pid) => {
                    if Instant::now() < deadline {
                        drop(map);
                        thread::sleep(KILL_POLL_INTERVAL);
                        continue;
                    }
                    phase.escalate();
                }
                _ => {}
            }
        }
        return map.remove(&job_id);
    }
}

#[derive(Clone, Copy)]
enum SignalKind {
    Term,
    Kill,
}

#[cfg(unix)]
fn send_process_group_signal(pid: u32, kind: SignalKind) {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    if raw_pid <= 0 {
        return;
    }
    let sig = match kind {
        SignalKind::Term => libc::SIGTERM,
        SignalKind::Kill => libc::SIGKILL,
    };
    // SAFETY: sending a signal to the dedicated process group `-raw_pid` created via `setsid()`.
    unsafe {
        libc::kill(-raw_pid, sig);
    }
}

#[cfg(not(unix))]
fn send_process_group_signal(_pid: u32, _kind: SignalKind) {}

fn schedule_sigkill_escalation(
    active_jobs: Arc<Mutex<HashMap<JobId, JobPhase>>>,
    job_id: JobId,
    pid: u32,
) {
    thread::spawn(move || {
        let deadline = Instant::now() + SIGKILL_GRACE;
        while Instant::now() < deadline {
            let still_terminating = active_jobs
                .lock()
                .ok()
                .and_then(|m| m.get(&job_id).copied())
                == Some(JobPhase::Terminating { pid });
            if !still_terminating {
                return;
            }
            thread::sleep(KILL_POLL_INTERVAL);
        }
        if let Ok(mut map) = active_jobs.lock()
            && let Some(phase) = map.get_mut(&job_id)
            && *phase == (JobPhase::Terminating { pid })
        {
            phase.escalate();
        }
    });
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(sig) = status.signal() {
        return 128 + sig;
    }
    1
}

/// Stream arbitrary raw bytes from a child pipe without ever failing on invalid UTF-8,
/// preserving live `\r` carriage-return progress overwrites and `\r\n` CRLF semantics.
fn stream_pipe<R: Read>(
    #[cfg(unix)] fd: std::os::fd::RawFd,
    mut reader: R,
    job_id: JobId,
    is_stderr: bool,
    tx: &Sender<AppEvent>,
    finished: &AtomicBool,
) {
    let mut buf = [0u8; 4096];
    let mut pending = Vec::<u8>::with_capacity(256);
    let mut next_overwrites = false;
    let mut cr_emitted = false;

    let emit = |pending: &mut Vec<u8>, overwrite_last: bool| {
        let text = String::from_utf8_lossy(pending).into_owned();
        pending.clear();
        let _ = tx.send(AppEvent::Runner(RunnerEvent::Output {
            job_id,
            line: JobOutputLine { text, is_stderr },
            overwrite_last,
        }));
    };

    let mut drain_until = None;
    loop {
        if finished.load(Ordering::Acquire) {
            let until =
                drain_until.get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
            if Instant::now() >= *until {
                break;
            }
        }
        #[cfg(unix)]
        {
            let mut pipe = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready =
                unsafe { libc::poll(&mut pipe, 1, if drain_until.is_some() { 0 } else { 100 }) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                if drain_until.is_some() {
                    break;
                }
                continue;
            }
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    match b {
                        b'\r' => {
                            if !pending.is_empty() {
                                emit(&mut pending, next_overwrites);
                                next_overwrites = true;
                                cr_emitted = true;
                            } else {
                                cr_emitted = false;
                            }
                        }
                        b'\n' => {
                            if cr_emitted {
                                cr_emitted = false;
                                next_overwrites = false;
                            } else {
                                emit(&mut pending, next_overwrites);
                                next_overwrites = false;
                            }
                        }
                        _ => {
                            cr_emitted = false;
                            pending.push(b);
                            if pending.len() >= MAX_LINE_BYTES {
                                emit(&mut pending, next_overwrites);
                                next_overwrites = false;
                            }
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if !pending.is_empty() {
        emit(&mut pending, next_overwrites);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::events::{JobRecord, JobStatus};

    #[test]
    fn review_only_queued_jobs_can_be_cancelled_before_spawn() {
        let (tx, _rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let id = runner.allocate_job_id();
        for (phase, outcome) in [
            (JobPhase::Queued, KillOutcome::CancelledBeforeSpawn),
            (JobPhase::Spawning, KillOutcome::StopOnStart),
        ] {
            runner.active_jobs.lock().unwrap().insert(id, phase);
            assert_eq!(runner.kill_job_checked(id), outcome);
            assert_eq!(runner.kill_job_checked(id), KillOutcome::AlreadyTerminating);
        }
        runner.active_jobs.lock().unwrap().remove(&id);
    }

    #[cfg(unix)]
    #[test]
    fn review_normal_exit_status_after_stop_request_is_preserved() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let id = runner.spawn_command(
            std::env::temp_dir(),
            "sh".into(),
            vec![
                "-c".into(),
                "trap 'exit 7' TERM; echo ready; while :; do :; done".into(),
            ],
            vec![],
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                AppEvent::Runner(RunnerEvent::Output { line, .. }) if line.text == "ready" => {
                    assert_eq!(runner.kill_job_checked(id), KillOutcome::SentSigterm)
                }
                AppEvent::Runner(RunnerEvent::Finished {
                    exit_code, killed, ..
                }) => {
                    assert_eq!((exit_code, killed), (7, false));
                    break;
                }
                _ => {}
            }
        }
    }

    fn collect_until_finished(
        rx: &mpsc::Receiver<AppEvent>,
        expected: usize,
        timeout: Duration,
    ) -> HashMap<JobId, (JobRecord, i32, bool)> {
        let mut records: HashMap<JobId, JobRecord> = HashMap::new();
        let mut done: HashMap<JobId, (i32, bool)> = HashMap::new();
        let deadline = Instant::now() + timeout;

        while done.len() < expected && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(AppEvent::Runner(ev)) => match ev {
                    RunnerEvent::Started { job_id, pid } => {
                        records.entry(job_id).or_insert_with(|| JobRecord {
                            id: job_id,
                            label: String::new(),
                            task_name: None,
                            task_replay: None,
                            command_display: String::new(),
                            pid,
                            started_at: Instant::now(),
                            status: JobStatus::Running,
                            lines: Vec::new(),
                        });
                        if let Some(rec) = records.get_mut(&job_id) {
                            rec.pid = pid;
                        }
                    }
                    RunnerEvent::Terminating { job_id } => {
                        if let Some(rec) = records.get_mut(&job_id) {
                            rec.status = JobStatus::Terminating;
                        }
                    }
                    RunnerEvent::Output {
                        job_id,
                        line,
                        overwrite_last,
                    } => {
                        records
                            .entry(job_id)
                            .or_insert_with(|| JobRecord {
                                id: job_id,
                                label: String::new(),
                                task_name: None,
                                task_replay: None,
                                command_display: String::new(),
                                pid: None,
                                started_at: Instant::now(),
                                status: JobStatus::Running,
                                lines: Vec::new(),
                            })
                            .push_line(line, overwrite_last);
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
                        records
                            .entry(job_id)
                            .or_insert_with(|| JobRecord {
                                id: job_id,
                                label: String::new(),
                                task_name: None,
                                task_replay: None,
                                command_display: String::new(),
                                pid: None,
                                started_at: Instant::now(),
                                status: JobStatus::Running,
                                lines: Vec::new(),
                            })
                            .status = status;
                        done.insert(job_id, (exit_code, killed));
                    }
                },
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        records
            .into_iter()
            .filter_map(|(id, rec)| {
                let (code, killed) = done.get(&id).copied()?;
                Some((id, (rec, code, killed)))
            })
            .collect()
    }

    #[test]
    fn builds_mise_args_with_dir_and_profile() {
        let dir = PathBuf::from("/tmp/demo");
        let args = BackgroundRunner::build_mise_args(
            &dir,
            &Some("prod".to_string()),
            &["run".to_string(), "check".to_string()],
        );
        assert_eq!(args, vec!["-C", "/tmp/demo", "-E", "prod", "run", "check"]);

        let args_no_profile = BackgroundRunner::build_mise_args(&dir, &None, &["ls".to_string()]);
        assert_eq!(args_no_profile, vec!["-C", "/tmp/demo", "ls"]);
    }

    #[test]
    fn isolates_concurrent_jobs_with_unique_ids() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let cwd = std::env::temp_dir();

        let id1 = runner.spawn_command(
            cwd.clone(),
            "sh".into(),
            vec!["-c".into(), "echo first-a; sleep 0.05; echo first-b".into()],
            vec![],
        );
        let id2 = runner.spawn_command(
            cwd,
            "sh".into(),
            vec!["-c".into(), "echo second-a; echo second-b".into()],
            vec![],
        );

        assert_ne!(id1, id2);
        let results = collect_until_finished(&rx, 2, Duration::from_secs(5));
        assert_eq!(results.len(), 2);

        let lines1: Vec<&str> = results[&id1]
            .0
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        let lines2: Vec<&str> = results[&id2]
            .0
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();

        assert_eq!(lines1, vec!["first-a", "first-b"]);
        assert_eq!(lines2, vec!["second-a", "second-b"]);
        assert_eq!(results[&id1].1, 0);
        assert_eq!(results[&id2].1, 0);
    }

    #[test]
    fn streams_non_utf8_bytes_without_truncating() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let cwd = std::env::temp_dir();

        let id = runner.spawn_command(
            cwd,
            "sh".into(),
            vec![
                "-c".into(),
                "printf 'alpha \\377\\376 beta\\ngamma\\n'".into(),
            ],
            vec![],
        );

        let results = collect_until_finished(&rx, 1, Duration::from_secs(5));
        let (rec, code, killed) = &results[&id];
        assert_eq!(*code, 0);
        assert!(!killed);
        assert_eq!(rec.lines.len(), 2);
        assert!(rec.lines[0].text.starts_with("alpha "));
        assert!(rec.lines[0].text.contains('\u{FFFD}'));
        assert!(rec.lines[0].text.ends_with(" beta"));
        assert_eq!(rec.lines[1].text, "gamma");
    }

    #[test]
    fn handles_carriage_return_progress_overwrites_and_crlf() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let cwd = std::env::temp_dir();

        let id = runner.spawn_command(
            cwd,
            "sh".into(),
            vec![
                "-c".into(),
                "printf '10%%\\r50%%\\r100%%\\nline-crlf\\r\\nfinal\\n'".into(),
            ],
            vec![],
        );

        let results = collect_until_finished(&rx, 1, Duration::from_secs(5));
        let lines: Vec<&str> = results[&id]
            .0
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(lines, vec!["100%", "line-crlf", "final"]);
    }

    #[cfg(unix)]
    #[test]
    fn child_marker_cannot_be_overridden_by_extra_env() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let id = runner.spawn_command(
            std::env::temp_dir(),
            "sh".into(),
            vec![
                "-c".into(),
                "test \"$LAZYMISE_NESTED\" = 1 && printf nested-ok".into(),
            ],
            vec![("LAZYMISE_NESTED".into(), "0".into())],
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut marker_seen = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::Runner(RunnerEvent::Output { job_id, line, .. })) if job_id == id => {
                    marker_seen |= line.text == "nested-ok";
                }
                Ok(AppEvent::Runner(RunnerEvent::Finished {
                    job_id, exit_code, ..
                })) if job_id == id => {
                    assert_eq!(exit_code, 0);
                    assert!(marker_seen);
                    return;
                }
                _ => {}
            }
        }
        panic!("child did not finish");
    }

    #[cfg(unix)]
    #[test]
    fn kill_job_reaps_entire_process_group_without_orphans() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let cwd = std::env::temp_dir();

        // Spawn a shell that forks a background child `sleep 30`, prints the child's PID, and waits.
        let id = runner.spawn_command(
            cwd,
            "sh".into(),
            vec!["-c".into(), "sleep 30 & echo $!; wait".into()],
            vec![],
        );

        let mut child_pid: Option<libc::pid_t> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while child_pid.is_none() && Instant::now() < deadline {
            if let Ok(AppEvent::Runner(RunnerEvent::Output { job_id, line, .. })) =
                rx.recv_timeout(Duration::from_millis(50))
                && job_id == id
                && let Ok(parsed) = line.text.trim().parse::<libc::pid_t>()
            {
                child_pid = Some(parsed);
            }
        }

        let child_pid = child_pid.expect("should receive spawned grandchild PID");
        assert!(runner.kill_job(id));

        let mut finished_killed = false;
        let finish_deadline = Instant::now() + Duration::from_secs(5);
        while !finished_killed && Instant::now() < finish_deadline {
            if let Ok(AppEvent::Runner(RunnerEvent::Finished { job_id, killed, .. })) =
                rx.recv_timeout(Duration::from_millis(50))
                && job_id == id
            {
                finished_killed = killed;
            }
        }
        assert!(finished_killed, "job should report killed=true");
        assert_eq!(runner.running_count(), 0);

        assert_child_exited(child_pid);
    }

    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    fn assert_child_exited(pid: libc::pid_t) {
        for _ in 0..40 {
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            #[cfg(target_os = "linux")]
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, state)| state.starts_with("Z "))
            {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("grandchild process {pid} survived termination");
    }

    #[cfg(unix)]
    #[test]
    fn review_detached_writer_does_not_hold_job_open() {
        let script = r#"
import os, select, sys, time
r, w = os.pipe()
if not os.fork():
    os.setsid()
    os.write(w, b"x")
    for fd in (1, 2):
        poll = select.poll()
        poll.register(fd, select.POLLERR)
        poll.poll(5000)
    os._exit(0)
os.close(w)
assert os.read(r, 1) == b"x"
os.write(2, b"tail")
print("ready", flush=True)
if sys.argv[1] == "stop":
    time.sleep(5)
"#;
        for stop in [false, true] {
            let (tx, rx) = mpsc::channel();
            let runner = BackgroundRunner::new(tx);
            let id = runner.spawn_command(
                std::env::temp_dir(),
                "python3".into(),
                vec![
                    "-I".into(),
                    "-S".into(),
                    "-c".into(),
                    script.into(),
                    if stop { "stop" } else { "exit" }.into(),
                ],
                vec![],
            );
            let mut ready = false;
            let mut tail = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    AppEvent::Runner(RunnerEvent::Output { line, .. }) if line.text == "ready" => {
                        ready = true;
                        if stop {
                            assert!(runner.kill_job(id));
                        }
                    }
                    AppEvent::Runner(RunnerEvent::Output { line, .. })
                        if line.is_stderr && line.text == "tail" =>
                    {
                        tail = true
                    }
                    AppEvent::Runner(RunnerEvent::Finished { job_id, killed, .. }) => {
                        assert_eq!((job_id, killed), (id, stop));
                        assert!(ready && tail && !runner.is_running(id));
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn review_normal_exit_cleans_up_same_group_children() {
        for redirect in ["", ">/dev/null 2>&1"] {
            let (tx, rx) = mpsc::channel();
            let runner = BackgroundRunner::new(tx);
            runner.spawn_command(
                std::env::temp_dir(),
                "sh".into(),
                vec!["-c".into(), format!("sleep 10 {redirect} & echo $!")],
                vec![],
            );
            let mut child = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                    AppEvent::Runner(RunnerEvent::Output { line, .. }) => {
                        child = Some(line.text.trim().parse().unwrap())
                    }
                    AppEvent::Runner(RunnerEvent::Finished {
                        killed, exit_code, ..
                    }) => {
                        assert_eq!((killed, exit_code), (false, 0));
                        break;
                    }
                    _ => {}
                }
            }
            assert_child_exited(child.unwrap());
            assert_eq!(runner.running_count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn review_termination_reaps_redirected_child_after_leader_exits() {
        for shutdown in [false, true] {
            let (tx, rx) = mpsc::channel();
            let runner = BackgroundRunner::new(tx);
            let id = runner.spawn_command(
                std::env::temp_dir(),
                "sh".into(),
                vec![
                    "-c".into(),
                    r#"sh -c 'trap "" TERM; echo $$; exec sleep 10 >/dev/null 2>&1' & wait"#.into(),
                ],
                vec![],
            );
            let child = loop {
                if let AppEvent::Runner(RunnerEvent::Output { line, .. }) =
                    rx.recv_timeout(Duration::from_secs(3)).unwrap()
                {
                    break line.text.trim().parse::<libc::pid_t>().unwrap();
                }
            };
            if shutdown {
                drop(runner);
            } else {
                assert!(runner.kill_job(id));
                loop {
                    if let AppEvent::Runner(RunnerEvent::Finished { killed, .. }) =
                        rx.recv_timeout(Duration::from_secs(3)).unwrap()
                    {
                        assert!(killed);
                        break;
                    }
                }
            }
            assert_child_exited(child);
        }
    }

    #[cfg(unix)]
    #[test]
    fn drop_kills_all_running_jobs() {
        let (tx, rx) = mpsc::channel();
        let cwd = std::env::temp_dir();
        let spawned_pid: libc::pid_t;

        {
            let runner = BackgroundRunner::new(tx);
            let id = runner.spawn_command(
                cwd,
                "sh".into(),
                vec!["-c".into(), "echo $$; exec sleep 30".into()],
                vec![],
            );

            let mut pid = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while pid.is_none() && Instant::now() < deadline {
                if let Ok(AppEvent::Runner(RunnerEvent::Output { job_id, line, .. })) =
                    rx.recv_timeout(Duration::from_millis(50))
                    && job_id == id
                    && let Ok(parsed) = line.text.trim().parse::<libc::pid_t>()
                {
                    pid = Some(parsed);
                }
            }
            spawned_pid = pid.expect("should capture pid");
            // `runner` drops here and must terminate the running process group.
        }

        assert_child_exited(spawned_pid);
    }

    #[cfg(unix)]
    #[test]
    fn kill_job_escalates_to_sigkill_when_sigterm_ignored() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let cwd = std::env::temp_dir();

        let id = runner.spawn_command(
            cwd,
            "sh".into(),
            vec![
                "-c".into(),
                "trap '' TERM; echo ready; while true; do sleep 1; done".into(),
            ],
            vec![],
        );

        let mut ready = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready && Instant::now() < deadline {
            if let Ok(AppEvent::Runner(RunnerEvent::Output { job_id, line, .. })) =
                rx.recv_timeout(Duration::from_millis(50))
                && job_id == id
                && line.text.trim() == "ready"
            {
                ready = true;
            }
        }
        assert!(ready, "child should become ready with SIGTERM trapped");

        assert_eq!(runner.kill_job_checked(id), KillOutcome::SentSigterm);
        // Second kill while SIGTERM-trapped process is still alive must be strictly idempotent.
        assert_eq!(runner.kill_job_checked(id), KillOutcome::AlreadyTerminating);
        assert!(!runner.kill_job(id));

        let mut finished = None;
        let finish_deadline = Instant::now() + Duration::from_secs(5);
        while finished.is_none() && Instant::now() < finish_deadline {
            if let Ok(AppEvent::Runner(RunnerEvent::Finished {
                job_id,
                exit_code,
                killed,
                ..
            })) = rx.recv_timeout(Duration::from_millis(50))
                && job_id == id
            {
                finished = Some((exit_code, killed));
            }
        }

        let (code, killed) = finished.expect("job ignoring SIGTERM must be reaped via SIGKILL");
        assert!(killed);
        assert_eq!(code, 128 + libc::SIGKILL);
        assert_eq!(runner.running_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn background_job_detaches_from_controlling_tty_and_fails_fast_on_dev_tty() {
        let (tx, rx) = mpsc::channel();
        let runner = BackgroundRunner::new(tx);
        let id = runner.spawn_command(
            std::env::temp_dir(),
            "sh".to_string(),
            vec!["-c".to_string(), "cat </dev/tty".to_string()],
            Vec::new(),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut finished_code = None;
        while finished_code.is_none() && Instant::now() < deadline {
            if let Ok(AppEvent::Runner(RunnerEvent::Finished {
                job_id, exit_code, ..
            })) = rx.recv_timeout(Duration::from_millis(50))
                && job_id == id
            {
                finished_code = Some(exit_code);
            }
        }

        let code = finished_code.expect("job touching /dev/tty must fail fast instead of hanging");
        assert_ne!(code, 0);
        assert_eq!(runner.running_count(), 0);
    }
}
