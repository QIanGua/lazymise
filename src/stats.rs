use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STORE_VERSION: u32 = 1;

/// Single feature/action/task usage counter with last-used Unix timestamp (seconds).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CounterEntry {
    pub count: u64,
    pub last_used_unix: u64,
}

impl CounterEntry {
    fn add(&mut self, delta: u64, ts: u64) {
        self.count = self.count.saturating_add(delta);
        if ts > self.last_used_unix {
            self.last_used_unix = ts;
        }
    }

    fn merge_from(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        if other.last_used_unix > self.last_used_unix {
            self.last_used_unix = other.last_used_unix;
        }
    }
}

/// Aggregated usage counters for either Global or a single Project workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScopeStats {
    pub mise_features: BTreeMap<String, CounterEntry>,
    pub ui_actions: BTreeMap<String, CounterEntry>,
    pub tasks: BTreeMap<String, CounterEntry>,
    pub total_events: u64,
    pub last_active_unix: u64,
}

impl ScopeStats {
    pub fn record_mise_feature(&mut self, feature: &str, ts: u64) {
        let key = feature.trim();
        if key.is_empty() {
            return;
        }
        self.mise_features
            .entry(key.to_string())
            .or_default()
            .add(1, ts);
        self.bump_activity(ts);
    }

    pub fn record_ui_action(&mut self, action: &str, ts: u64) {
        let key = action.trim();
        if key.is_empty() {
            return;
        }
        self.ui_actions
            .entry(key.to_string())
            .or_default()
            .add(1, ts);
        self.bump_activity(ts);
    }

    pub fn record_task(&mut self, task_name: &str, ts: u64) {
        let key = task_name.trim();
        if key.is_empty() {
            return;
        }
        self.tasks.entry(key.to_string()).or_default().add(1, ts);
        self.bump_activity(ts);
    }

    fn bump_activity(&mut self, ts: u64) {
        self.total_events = self.total_events.saturating_add(1);
        if ts > self.last_active_unix {
            self.last_active_unix = ts;
        }
    }

    pub fn merge_from(&mut self, other: &Self) {
        for (k, v) in &other.mise_features {
            self.mise_features
                .entry(k.clone())
                .or_default()
                .merge_from(v);
        }
        for (k, v) in &other.ui_actions {
            self.ui_actions.entry(k.clone()).or_default().merge_from(v);
        }
        for (k, v) in &other.tasks {
            self.tasks.entry(k.clone()).or_default().merge_from(v);
        }
        self.total_events = self.total_events.saturating_add(other.total_events);
        if other.last_active_unix > self.last_active_unix {
            self.last_active_unix = other.last_active_unix;
        }
    }

    pub fn top_mise_features(&self, limit: usize) -> Vec<(String, CounterEntry)> {
        sorted_top(&self.mise_features, limit)
    }

    pub fn top_ui_actions(&self, limit: usize) -> Vec<(String, CounterEntry)> {
        sorted_top(&self.ui_actions, limit)
    }

    pub fn top_tasks(&self, limit: usize) -> Vec<(String, CounterEntry)> {
        sorted_top(&self.tasks, limit)
    }

    pub fn mise_total(&self) -> u64 {
        self.mise_features.values().map(|e| e.count).sum()
    }

    pub fn ui_total(&self) -> u64 {
        self.ui_actions.values().map(|e| e.count).sum()
    }

    pub fn tasks_total(&self) -> u64 {
        self.tasks.values().map(|e| e.count).sum()
    }
}

/// Persistent JSON usage store holding both global totals and per-project breakdowns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UsageStore {
    pub version: u32,
    pub global: ScopeStats,
    pub projects: BTreeMap<String, ScopeStats>,
}

impl Default for UsageStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            global: ScopeStats::default(),
            projects: BTreeMap::new(),
        }
    }
}

impl UsageStore {
    pub fn record_mise_feature(&mut self, project_key: &str, feature: &str, ts: u64) {
        self.global.record_mise_feature(feature, ts);
        if !project_key.is_empty() {
            self.projects
                .entry(project_key.to_string())
                .or_default()
                .record_mise_feature(feature, ts);
        }
    }

    pub fn record_ui_action(&mut self, project_key: &str, action: &str, ts: u64) {
        self.global.record_ui_action(action, ts);
        if !project_key.is_empty() {
            self.projects
                .entry(project_key.to_string())
                .or_default()
                .record_ui_action(action, ts);
        }
    }

    pub fn record_task(&mut self, project_key: &str, task_name: &str, ts: u64) {
        self.global.record_task(task_name, ts);
        if !project_key.is_empty() {
            self.projects
                .entry(project_key.to_string())
                .or_default()
                .record_task(task_name, ts);
        }
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.version = STORE_VERSION;
        self.global.merge_from(&other.global);
        for (proj, stats) in &other.projects {
            self.projects
                .entry(proj.clone())
                .or_default()
                .merge_from(stats);
        }
    }

    pub fn sorted_projects(&self, limit: usize) -> Vec<(String, &ScopeStats)> {
        let mut items: Vec<(String, &ScopeStats)> =
            self.projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        items.sort_by(|a, b| {
            b.1.total_events
                .cmp(&a.1.total_events)
                .then_with(|| b.1.last_active_unix.cmp(&a.1.last_active_unix))
                .then_with(|| a.0.cmp(&b.0))
        });
        items.truncate(limit);
        items
    }

    #[allow(clippy::disallowed_methods)] // explicit I/O boundary
    pub fn load_from(path: &Path) -> Result<Self> {
        #[cfg(test)]
        crate::render_contract::record_io();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read usage stats from {}", path.display()))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        let mut store: UsageStore = serde_json::from_str(trimmed)
            .with_context(|| format!("failed to parse usage stats JSON at {}", path.display()))?;
        store.version = STORE_VERSION;
        Ok(store)
    }

    #[allow(clippy::disallowed_methods)] // explicit I/O boundary
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        #[cfg(test)]
        crate::render_contract::record_io();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create stats directory {}", parent.display())
            })?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        fs::write(&tmp, json)
            .with_context(|| format!("failed to write temporary stats file {}", tmp.display()))?;
        fs::rename(&tmp, path)
            .with_context(|| format!("failed to commit stats file {}", path.display()))?;
        Ok(())
    }
}

/// Session-scoped in-memory tracker with zero render-path I/O and atomic merge-on-flush.
#[derive(Debug, Clone)]
pub struct UsageTracker {
    project_key: String,
    persist_path: Option<PathBuf>,
    enabled: bool,
    base: UsageStore,
    pending: UsageStore,
}

impl UsageTracker {
    /// In-memory tracker (used by default in `AppState::new` and offline tests; never writes disk).
    pub fn in_memory(workdir: &Path) -> Self {
        Self {
            project_key: normalize_project_key(workdir),
            persist_path: None,
            enabled: !stats_disabled_by_env(),
            base: UsageStore::default(),
            pending: UsageStore::default(),
        }
    }

    /// Enable disk-backed persistence at `path` (loads existing store without failing if corrupt/missing).
    pub fn enable_persistence(&mut self, path: PathBuf) {
        if !self.enabled {
            return;
        }
        if let Ok(loaded) = UsageStore::load_from(&path) {
            self.base = loaded;
        }
        self.persist_path = Some(path);
    }

    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    pub fn record_mise_args(&mut self, args: &[String]) {
        if !self.enabled {
            return;
        }
        if let Some(feature) = extract_mise_feature(args) {
            self.record_mise_feature(&feature);
        }
    }

    pub fn record_mise_feature(&mut self, feature: &str) {
        if !self.enabled {
            return;
        }
        let ts = now_unix();
        self.pending
            .record_mise_feature(&self.project_key, feature, ts);
    }

    pub fn record_ui_action(&mut self, action: &str) {
        if !self.enabled {
            return;
        }
        let ts = now_unix();
        self.pending.record_ui_action(&self.project_key, action, ts);
    }

    pub fn record_task(&mut self, task_name: &str) {
        if !self.enabled {
            return;
        }
        let ts = now_unix();
        self.pending.record_task(&self.project_key, task_name, ts);
    }

    /// Combined snapshot (`base` + current session `pending`) for instant TUI display.
    pub fn effective_store(&self) -> UsageStore {
        let mut merged = self.base.clone();
        merged.merge_from(&self.pending);
        merged
    }

    /// Reset either all stats or only the current project's stats (persisting immediately if enabled).
    pub fn reset_scope(&mut self, current_project_only: bool) -> Result<()> {
        if current_project_only {
            self.base.projects.remove(&self.project_key);
            self.pending.projects.remove(&self.project_key);
            if let Some(path) = &self.persist_path {
                let mut disk = UsageStore::load_from(path).unwrap_or_default();
                disk.projects.remove(&self.project_key);
                disk.save_atomic(path)?;
                self.base = disk;
            }
        } else {
            self.base = UsageStore::default();
            self.pending = UsageStore::default();
            if let Some(path) = &self.persist_path {
                self.base.save_atomic(path)?;
            }
        }
        Ok(())
    }

    /// Atomically merge session delta into the on-disk JSON file (safe across concurrent sessions).
    pub fn flush(&mut self) -> Result<()> {
        if !self.enabled || self.pending.global.total_events == 0 {
            return Ok(());
        }
        let Some(path) = self.persist_path.clone() else {
            return Ok(());
        };
        let mut disk = UsageStore::load_from(&path).unwrap_or_default();
        disk.merge_from(&self.pending);
        disk.save_atomic(&path)?;
        self.base = disk;
        self.pending = UsageStore::default();
        Ok(())
    }
}

/// Resolve default usage stats path (`LAZYMISE_STATS_PATH` > `$XDG_STATE_HOME/lazymise/usage.json` > `~/.local/state/lazymise/usage.json`).
pub fn default_stats_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LAZYMISE_STATS_PATH")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("lazymise").join("usage.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("lazymise")
        .join("usage.json")
}

pub fn stats_disabled_by_env() -> bool {
    std::env::var_os("LAZYMISE_NO_STATS").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Normalize a project directory path into a stable canonical key.
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn normalize_project_key(workdir: &Path) -> String {
    #[cfg(test)]
    crate::render_contract::record_io();
    fs::canonicalize(workdir)
        .unwrap_or_else(|_| workdir.to_path_buf())
        .display()
        .to_string()
}

/// Extract a normalized, secret-free `mise` feature name from CLI args
/// (e.g. `["-E", "dev", "tasks", "validate"]` -> `"tasks validate"`, `["set", "SECRET=123"]` -> `"set"`).
pub fn extract_mise_feature(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if matches!(tok, "-C" | "--cd" | "-E" | "--env") {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        let sub = tok;
        // Preserve second-level subcommand for multi-verb mise domains (no secrets/values).
        if matches!(sub, "tasks" | "config" | "doctor" | "daemons" | "generate")
            && let Some(next) = args.get(i + 1).map(String::as_str)
            && !next.starts_with('-')
        {
            return Some(format!("{sub} {next}"));
        }
        return Some(sub.to_string());
    }
    None
}

/// Render a human-readable CLI frequency report with horizontal bar charts.
pub fn format_cli_report(
    store: &UsageStore,
    project_filter: Option<&Path>,
    top_n: usize,
) -> String {
    let limit = top_n.max(1);
    let mut out = String::new();

    if let Some(proj) = project_filter {
        let key = normalize_project_key(proj);
        out.push_str(&format!("lazymise usage stats — project: {key}\n"));
        out.push_str("====================================================================\n");
        let Some(scope) = store.projects.get(&key) else {
            out.push_str("No recorded usage for this project yet.\n");
            return out;
        };
        append_scope_report(&mut out, scope, limit);
        return out;
    }

    out.push_str(&format!(
        "lazymise usage stats — global ({} total events across {} project(s))\n",
        store.global.total_events,
        store.projects.len()
    ));
    out.push_str("====================================================================\n");
    if store.global.total_events == 0 {
        out.push_str("No recorded usage yet. Use lazymise to start collecting local stats.\n");
        return out;
    }
    append_scope_report(&mut out, &store.global, limit);

    let top_projects = store.sorted_projects(limit);
    if !top_projects.is_empty() {
        out.push_str("\nTop Projects:\n");
        let max_ev = top_projects
            .first()
            .map(|(_, s)| s.total_events)
            .unwrap_or(1)
            .max(1);
        for (proj, stats) in top_projects {
            let bar = ascii_bar(stats.total_events, max_ev, 14);
            let top_feats: Vec<String> = stats
                .top_mise_features(3)
                .into_iter()
                .map(|(k, v)| format!("{k}({})", v.count))
                .collect();
            let feat_suffix = if top_feats.is_empty() {
                String::new()
            } else {
                format!("  [{}]", top_feats.join(", "))
            };
            out.push_str(&format!(
                "  {bar} {:>4}  {proj}{feat_suffix}\n",
                stats.total_events
            ));
        }
    }

    out
}

fn append_scope_report(out: &mut String, scope: &ScopeStats, limit: usize) {
    append_ranked_section(
        out,
        "Top mise Features",
        &scope.top_mise_features(limit),
        scope.mise_total(),
    );
    append_ranked_section(
        out,
        "Top Tasks",
        &scope.top_tasks(limit),
        scope.tasks_total(),
    );
    append_ranked_section(
        out,
        "Top UI Workflows",
        &scope.top_ui_actions(limit),
        scope.ui_total(),
    );
}

fn append_ranked_section(
    out: &mut String,
    title: &str,
    rows: &[(String, CounterEntry)],
    total: u64,
) {
    out.push_str(&format!("\n{title} (total: {total}):\n"));
    if rows.is_empty() {
        out.push_str("  (none)\n");
        return;
    }
    let max_count = rows.first().map(|(_, e)| e.count).unwrap_or(1).max(1);
    for (name, entry) in rows {
        let bar = ascii_bar(entry.count, max_count, 16);
        let pct = if total > 0 {
            (entry.count as f64 * 100.0) / (total as f64)
        } else {
            0.0
        };
        out.push_str(&format!(
            "  {:<22} {bar} {:>4} ({:>5.1}%)\n",
            name, entry.count, pct
        ));
    }
}

pub fn ascii_bar(value: u64, max: u64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let filled = if max == 0 {
        0
    } else {
        ((value as f64 / max as f64) * width as f64).round() as usize
    }
    .min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn sorted_top(map: &BTreeMap<String, CounterEntry>, limit: usize) -> Vec<(String, CounterEntry)> {
    let mut rows: Vec<(String, CounterEntry)> =
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    rows.sort_by(|a, b| {
        b.1.count
            .cmp(&a.1.count)
            .then_with(|| b.1.last_used_unix.cmp(&a.1.last_used_unix))
            .then_with(|| a.0.cmp(&b.0))
    });
    rows.truncate(limit);
    rows
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // isolated filesystem fixtures
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn extracts_secret_free_mise_features() {
        assert_eq!(
            extract_mise_feature(&[
                "-E".into(),
                "dev".into(),
                "set".into(),
                "API_KEY=secret".into()
            ]),
            Some("set".to_string())
        );
        assert_eq!(
            extract_mise_feature(&["tasks".into(), "validate".into()]),
            Some("tasks validate".to_string())
        );
        assert_eq!(
            extract_mise_feature(&["generate".into(), "devcontainer".into()]),
            Some("generate devcontainer".to_string())
        );
        assert_eq!(
            extract_mise_feature(&["run".into(), "--force".into(), "check".into()]),
            Some("run".to_string())
        );
    }

    #[test]
    fn merges_concurrent_sessions_and_persists_per_project_and_global_stats() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "lazymise-stats-test-{}-{nanos}.json",
            std::process::id()
        ));

        let mut t1 = UsageTracker::in_memory(Path::new("/tmp/proj-a"));
        t1.enabled = true;
        t1.enable_persistence(path.clone());
        t1.record_mise_feature("run");
        t1.record_task("check");
        t1.record_ui_action("JumpHints");

        let mut t2 = UsageTracker::in_memory(Path::new("/tmp/proj-b"));
        t2.enabled = true;
        t2.enable_persistence(path.clone());
        t2.record_mise_feature("run");
        t2.record_mise_feature("audit");

        t1.flush().unwrap();
        t2.flush().unwrap();

        let loaded = UsageStore::load_from(&path).unwrap();
        assert_eq!(loaded.global.mise_features["run"].count, 2);
        assert_eq!(loaded.global.mise_features["audit"].count, 1);
        assert_eq!(loaded.global.tasks["check"].count, 1);
        assert_eq!(loaded.global.ui_actions["JumpHints"].count, 1);
        assert_eq!(loaded.projects.len(), 2);

        let report = format_cli_report(&loaded, None, 5);
        assert!(report.contains("Top mise Features"));
        assert!(report.contains("Top Projects"));

        let _ = fs::remove_file(&path);
    }
}
