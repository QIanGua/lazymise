use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

use anyhow::{Context, Result};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

/// RAII guard that suspends raw mode, alternate screen, and mouse capture while active,
/// and ALWAYS restores them on drop (even if spawning the child process fails or panics).
pub struct TerminalGuard<'a> {
    terminal: &'a mut Terminal<CrosstermBackend<io::Stdout>>,
    mouse_enabled: bool,
}

impl<'a> TerminalGuard<'a> {
    pub fn suspend(
        terminal: &'a mut Terminal<CrosstermBackend<io::Stdout>>,
        mouse_enabled: bool,
    ) -> Result<Self> {
        disable_raw_mode()?;
        let guard = Self {
            terminal,
            mouse_enabled,
        };
        if guard.mouse_enabled {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
        // Perform terminal leave steps AFTER guard exists so any error triggers Drop restoration.
        execute!(io::stdout(), LeaveAlternateScreen)?;
        let _ = execute!(io::stdout(), crossterm::cursor::Show);
        Ok(guard)
    }
}

impl Drop for TerminalGuard<'_> {
    fn drop(&mut self) {
        let _ = enable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), EnterAlternateScreen);
        if self.mouse_enabled {
            let _ = execute!(self.terminal.backend_mut(), EnableMouseCapture);
        }
        let _ = self.terminal.hide_cursor();
        let _ = self.terminal.clear();
    }
}

/// Parse a POSIX-like command string (such as `$EDITOR="code --wait"` or task arguments)
/// into program + argument tokens, handling single quotes, double quotes, and backslash escapes.
pub fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in input.chars() {
        if escaped {
            if in_double {
                match ch {
                    '"' | '\\' | '$' | '`' => current.push(ch),
                    other => {
                        current.push('\\');
                        current.push(other);
                    }
                }
            } else {
                current.push(ch);
            }
            escaped = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }

    if in_single || in_double {
        anyhow::bail!("unterminated quote in command: `{input}`");
    }
    if escaped {
        current.push('\\');
    }
    if has_token {
        words.push(current);
    }
    Ok(words)
}

/// Check whether an executable exists on `PATH` (or as an explicit executable file path).
/// Useful for pre-checking optional tools like `watchexec` before `mise watch`.
pub fn command_exists(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }

    let candidate = Path::new(trimmed);
    if trimmed.contains('/') || trimmed.contains(std::path::MAIN_SEPARATOR) {
        return is_executable_file(candidate);
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(trimmed);
        if is_executable_file(&full) {
            return true;
        }
        #[cfg(windows)]
        if let Some(exts) = std::env::var_os("PATHEXT") {
            for ext in exts.to_string_lossy().split(';') {
                let ext = ext.trim();
                if !ext.is_empty() && is_executable_file(&dir.join(format!("{trimmed}{ext}"))) {
                    return true;
                }
            }
        }
    }

    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Build editor CLI arguments for opening `path`, optionally jumping directly to 1-based `line`.
pub fn build_editor_args(
    program: &str,
    base_args: &[String],
    path: &Path,
    line: Option<usize>,
) -> Vec<String> {
    let mut args = base_args.to_vec();
    let path_str = path.display().to_string();

    if let Some(n) = line.filter(|&n| n > 0) {
        let bin = Path::new(program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(program)
            .to_ascii_lowercase();
        let stem = bin.strip_suffix(".exe").unwrap_or(&bin);
        match stem {
            "nvim" | "vim" | "vi" | "nano" | "emacs" | "emacsclient" | "hx" | "helix" | "kak"
            | "micro" | "joe" | "pico" | "less" | "most" => {
                args.push(format!("+{n}"));
                args.push(path_str);
            }
            "code" | "code-insiders" | "cursor" | "codium" | "windsurf" => {
                args.push("--goto".to_string());
                args.push(format!("{path_str}:{n}"));
            }
            "zed" | "subl" | "subl3" | "subl4" | "mate" | "idea" | "goland" | "rustrover" => {
                args.push(format!("{path_str}:{n}"));
            }
            _ => {
                args.push(path_str);
            }
        }
    } else {
        args.push(path_str);
    }
    args
}

/// Find the 1-based line number of a tool definition inside a `mise.toml` / `config.toml` file.
pub fn find_tool_line_in_file(
    path: &Path,
    tool_name: &str,
    backend: Option<&str>,
) -> Option<usize> {
    let content = std::fs::read_to_string(path).ok()?;
    find_tool_line_in_toml(&content, tool_name, backend)
}

/// Pure TOML scanner locating a tool entry under `[tools]`, `[tools.<key>]`, or `tools.<key> =`.
pub fn find_tool_line_in_toml(
    content: &str,
    tool_name: &str,
    backend: Option<&str>,
) -> Option<usize> {
    let mut in_tools_section = false;
    let mut fallback_match: Option<usize> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(header) = parse_toml_section_header(trimmed) {
            in_tools_section = header == "tools";
            if let Some(rest) = header.strip_prefix("tools.") {
                let key = unquote_toml_key(rest.split('.').next().unwrap_or(rest));
                if key == tool_name || backend.is_some_and(|b| key == b) {
                    return Some(line_no);
                }
                if fallback_match.is_none() && tool_key_matches_suffix(key, tool_name) {
                    fallback_match = Some(line_no);
                }
            }
            continue;
        }

        if let Some(lhs) = trimmed.split_once('=').map(|(k, _)| k.trim()) {
            if in_tools_section {
                let key = unquote_toml_key(lhs);
                if key == tool_name || backend.is_some_and(|b| key == b) {
                    return Some(line_no);
                }
                if fallback_match.is_none() && tool_key_matches_suffix(key, tool_name) {
                    fallback_match = Some(line_no);
                }
            } else if let Some(rest) = lhs.strip_prefix("tools.") {
                let key = unquote_toml_key(rest);
                if key == tool_name || backend.is_some_and(|b| key == b) {
                    return Some(line_no);
                }
                if fallback_match.is_none() && tool_key_matches_suffix(key, tool_name) {
                    fallback_match = Some(line_no);
                }
            }
        }
    }

    fallback_match
}

/// Find the 1-based line number of a task definition inside a `mise.toml` file.
pub fn find_task_line_in_file(path: &Path, task_name: &str) -> Option<usize> {
    if path.extension().and_then(|e| e.to_str()) != Some("toml") {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    find_task_line_in_toml(&content, task_name)
}

/// Pure TOML scanner locating `[tasks.<name>]` or `<name> =` inside `[tasks]`.
pub fn find_task_line_in_toml(content: &str, task_name: &str) -> Option<usize> {
    let mut in_tasks_section = false;
    let leaf = task_name.rsplit_once(':').map(|(_, l)| l).unwrap_or(task_name);

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(header) = parse_toml_section_header(trimmed) {
            in_tasks_section = header == "tasks";
            if let Some(rest) = header.strip_prefix("tasks.") {
                let key = unquote_toml_key(rest);
                if key == task_name || key == leaf {
                    return Some(line_no);
                }
            }
            continue;
        }
        if in_tasks_section
            && let Some((lhs, _)) = trimmed.split_once('=')
        {
            let key = unquote_toml_key(lhs.trim());
            if key == task_name || key == leaf {
                return Some(line_no);
            }
        }
    }
    None
}

fn parse_toml_section_header(trimmed: &str) -> Option<&str> {
    if !trimmed.starts_with('[') {
        return None;
    }
    // Strip trailing inline comment outside brackets if present
    let end = trimmed.rfind(']')?;
    let inner = trimmed[1..end].trim();
    let inner = inner.strip_prefix('[').unwrap_or(inner).trim();
    Some(inner)
}

fn unquote_toml_key(raw: &str) -> &str {
    let t = raw.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn tool_key_matches_suffix(key: &str, tool_name: &str) -> bool {
    if let Some((_, after_colon)) = key.rsplit_once(':')
        && (after_colon == tool_name
            || after_colon
                .rsplit_once('/')
                .is_some_and(|(_, tail)| tail == tool_name))
    {
        return true;
    }
    key.rsplit_once('/')
        .is_some_and(|(_, tail)| tail == tool_name)
}

/// Format the exit status banner shown after a foreground command completes.
pub fn format_exit_banner(code: i32, duration_ms: u128) -> String {
    let secs = duration_ms as f64 / 1000.0;
    if code == 0 {
        format!("[ok: exit 0 in {secs:.2}s] Press Enter to return to lazymise...")
    } else {
        format!("[failed: exit {code} in {secs:.2}s] Press Enter to return to lazymise...")
    }
}

/// Suspend TUI safely via `TerminalGuard`, execute foreground command with full TTY access,
/// pause on request or non-zero exit, and restore TUI unconditionally.
pub fn run_foreground(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    workdir: &Path,
    program: &str,
    args: &[String],
    wait_for_enter: bool,
    mouse_enabled: bool,
) -> Result<(i32, u128)> {
    let _guard = TerminalGuard::suspend(terminal, mouse_enabled)?;

    let display_args: Vec<String> = args
        .iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(char::is_whitespace) {
                format!("{a:?}")
            } else {
                a.clone()
            }
        })
        .collect();

    if display_args.is_empty() {
        println!("$ {program}");
    } else {
        println!("$ {} {}", program, display_args.join(" "));
    }
    let _ = io::stdout().flush();

    let start = Instant::now();
    let status = Command::new(program)
        .args(args)
        .current_dir(workdir)
        .env("LAZYMISE_NESTED", "1")
        .status()
        .with_context(|| format!("failed to run `{program}`"))?;
    let duration_ms = start.elapsed().as_millis();
    let code = status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            status.signal().map(|s| 128 + s).unwrap_or(1)
        }
        #[cfg(not(unix))]
        {
            1
        }
    });

    if wait_for_enter || code != 0 {
        println!("\n{}", format_exit_banner(code, duration_ms));
        let _ = io::stdout().flush();
        let mut buf = String::new();
        let _ = io::stdin().read_line(&mut buf);
    }

    Ok((code, duration_ms))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn splits_editor_with_flags_and_quotes() {
        assert_eq!(
            split_shell_words("code --wait").unwrap(),
            vec!["code", "--wait"]
        );
        assert_eq!(
            split_shell_words(r#"nvim -u "NONE" --cmd 'set number'"#).unwrap(),
            vec!["nvim", "-u", "NONE", "--cmd", "set number"]
        );
        assert_eq!(
            split_shell_words(r#""/Applications/VS Code/bin/code" --wait"#).unwrap(),
            vec!["/Applications/VS Code/bin/code", "--wait"]
        );
    }

    #[test]
    fn handles_escapes_empty_quotes_and_unicode() {
        assert_eq!(
            split_shell_words(r#"echo hello\ world "a\"b\\c" '' "中文 参数""#).unwrap(),
            vec!["echo", "hello world", r#"a"b\c"#, "", "中文 参数"]
        );
        // Non-special backslash inside double quotes stays intact (POSIX)
        assert_eq!(
            split_shell_words(r#""foo\nbar""#).unwrap(),
            vec![r"foo\nbar"]
        );
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert!(split_shell_words("code \"--wait").is_err());
        assert!(split_shell_words("nvim 'unclosed").is_err());
    }

    #[test]
    fn checks_command_existence() {
        assert!(command_exists("sh"));
        assert!(!command_exists(""));
        assert!(!command_exists("definitely_nonexistent_binary_lazymise_xyz"));
    }

    #[test]
    fn formats_exit_banners() {
        assert_eq!(
            format_exit_banner(0, 1250),
            "[ok: exit 0 in 1.25s] Press Enter to return to lazymise..."
        );
        assert_eq!(
            format_exit_banner(2, 500),
            "[failed: exit 2 in 0.50s] Press Enter to return to lazymise..."
        );
    }

    #[test]
    fn builds_editor_line_jump_args_across_editors() {
        let p = Path::new("/tmp/mise.toml");
        assert_eq!(
            build_editor_args("/opt/homebrew/bin/nvim", &[], p, Some(42)),
            vec!["+42", "/tmp/mise.toml"]
        );
        assert_eq!(
            build_editor_args("code", &["--wait".into()], p, Some(12)),
            vec!["--wait", "--goto", "/tmp/mise.toml:12"]
        );
        assert_eq!(
            build_editor_args("zed", &[], p, Some(7)),
            vec!["/tmp/mise.toml:7"]
        );
        assert_eq!(
            build_editor_args("my-custom-editor", &[], p, Some(9)),
            vec!["/tmp/mise.toml"]
        );
        assert_eq!(
            build_editor_args("nvim", &[], p, None),
            vec!["/tmp/mise.toml"]
        );
    }

    #[test]
    fn finds_tool_and_task_lines_in_mise_toml() {
        let toml = r#"
[env]
FOO = "bar"

[tools]
# comment mentioning fd = "1.0"
rust = "stable"
"aqua:sharkdp/fd" = "latest"
ripgrep = { version = "14", auto_update = true }

[tools.bat]
version = "0.26"

[tasks.check]
run = "cargo test"

[tasks."exp:baseline"]
run = "python train.py"

[tasks]
lint = "cargo clippy"
"#;
        assert_eq!(find_tool_line_in_toml(toml, "rust", None), Some(7));
        assert_eq!(
            find_tool_line_in_toml(toml, "fd", Some("aqua:sharkdp/fd")),
            Some(8)
        );
        assert_eq!(find_tool_line_in_toml(toml, "fd", None), Some(8));
        assert_eq!(find_tool_line_in_toml(toml, "ripgrep", None), Some(9));
        assert_eq!(find_tool_line_in_toml(toml, "bat", None), Some(11));
        assert_eq!(find_tool_line_in_toml(toml, "nonexistent", None), None);

        assert_eq!(find_task_line_in_toml(toml, "check"), Some(14));
        assert_eq!(find_task_line_in_toml(toml, "exp:baseline"), Some(17));
        assert_eq!(find_task_line_in_toml(toml, "lint"), Some(21));
        assert_eq!(find_task_line_in_toml(toml, "missing"), None);
    }
}
