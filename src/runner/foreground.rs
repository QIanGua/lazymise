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

/// Explicit 5-state shell quoting automaton (replaces 4 parallel booleans = 16 combinations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    EscapedPlain,
    EscapedDouble,
}

/// Parse a POSIX-like command string (such as `$EDITOR="code --wait"` or task arguments)
/// into program + argument tokens, handling single quotes, double quotes, and backslash escapes.
pub fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let (words, complete) = draft_shell_words(input);
    if !complete {
        anyhow::bail!("unterminated quote in command: `{input}`");
    }
    Ok(words)
}

pub(crate) fn draft_shell_words(input: &str) -> (Vec<String>, bool) {
    let mut words = Vec::new();
    let mut current: Option<String> = None;
    let mut state = QuoteState::Plain;

    for ch in input.chars() {
        match (state, ch) {
            (QuoteState::EscapedPlain, ch) => {
                current.get_or_insert_default().push(ch);
                state = QuoteState::Plain;
            }
            (QuoteState::EscapedDouble, ch) => {
                let buf = current.get_or_insert_default();
                match ch {
                    '"' | '\\' | '$' | '`' => buf.push(ch),
                    other => {
                        buf.push('\\');
                        buf.push(other);
                    }
                }
                state = QuoteState::DoubleQuoted;
            }
            (QuoteState::SingleQuoted, '\'') => {
                state = QuoteState::Plain;
            }
            (QuoteState::SingleQuoted, ch) => {
                current.get_or_insert_default().push(ch);
            }
            (QuoteState::DoubleQuoted, '"') => {
                state = QuoteState::Plain;
            }
            (QuoteState::DoubleQuoted, '\\') => {
                state = QuoteState::EscapedDouble;
            }
            (QuoteState::DoubleQuoted, ch) => {
                current.get_or_insert_default().push(ch);
            }
            (QuoteState::Plain, '\\') => {
                current.get_or_insert_default();
                state = QuoteState::EscapedPlain;
            }
            (QuoteState::Plain, '\'') => {
                current.get_or_insert_default();
                state = QuoteState::SingleQuoted;
            }
            (QuoteState::Plain, '"') => {
                current.get_or_insert_default();
                state = QuoteState::DoubleQuoted;
            }
            (QuoteState::Plain, c) if c.is_whitespace() => {
                if let Some(tok) = current.take() {
                    words.push(tok);
                }
            }
            (QuoteState::Plain, ch) => {
                current.get_or_insert_default().push(ch);
            }
        }
    }

    if matches!(state, QuoteState::EscapedPlain) {
        current.get_or_insert_default().push('\\');
    }
    if let Some(tok) = current {
        words.push(tok);
    }
    (
        words,
        matches!(state, QuoteState::Plain | QuoteState::EscapedPlain),
    )
}

pub fn join_shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            if !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_alphanumeric() || "_@%+=:,./-".contains(c))
            {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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

#[allow(clippy::disallowed_methods)] // explicit I/O boundary
fn is_executable_file(path: &Path) -> bool {
    #[cfg(test)]
    crate::render_contract::record_io();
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
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn find_tool_line_in_file(
    path: &Path,
    tool_name: &str,
    backend: Option<&str>,
) -> Option<usize> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let content = std::fs::read_to_string(path).ok()?;
    find_tool_line_in_toml(&content, tool_name, backend)
}

/// Pure TOML scanner locating a tool entry under `[tools]`, `[tools.<key>]`, or `tools.<key> =`.
pub fn find_tool_line_in_toml(
    content: &str,
    tool_name: &str,
    backend: Option<&str>,
) -> Option<usize> {
    find_definition(content, "tools", tool_name, backend)
}

/// Find the 1-based line number of a task definition inside a `mise.toml` file.
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn find_task_line_in_file(path: &Path, task_name: &str) -> Option<usize> {
    #[cfg(test)]
    crate::render_contract::record_io();
    if path.extension().and_then(|e| e.to_str()) != Some("toml") {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    find_task_line_in_toml(&content, task_name)
}

/// Pure TOML scanner locating `[tasks.<name>]` or `<name> =` inside `[tasks]`.
pub fn find_task_line_in_toml(content: &str, task_name: &str) -> Option<usize> {
    find_definition(content, "tasks", task_name, None)
}

fn find_definition(
    content: &str,
    section: &str,
    name: &str,
    backend: Option<&str>,
) -> Option<usize> {
    let mut table = Vec::new();
    let mut multiline = None;
    let mut depth = 0usize;
    let mut fallback = None;
    let mut ambiguous = false;
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        let header = line.starts_with('[') && multiline.is_none() && depth == 0;
        let mut reading_key = multiline.is_none() && depth == 0;
        let mut path = Vec::new();
        let mut start = 0;
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if let Some(q) = multiline {
                if q == b'"' && c == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i..].starts_with(&[q; 3]) {
                    multiline = None;
                    while bytes.get(i) == Some(&q) {
                        i += 1;
                    }
                    continue;
                }
            } else {
                match c {
                    b'#' => break,
                    b'"' | b'\'' => {
                        if bytes[i..].starts_with(&[c; 3]) {
                            multiline = Some(c);
                            i += 3;
                            continue;
                        }
                        i += 1;
                        while *bytes.get(i)? != c {
                            if c == b'"' && bytes[i] == b'\\' {
                                i += 1;
                            }
                            i += 1;
                        }
                    }
                    b'[' | b'{' => {
                        depth += 1;
                        if reading_key {
                            start = i + 1;
                        }
                    }
                    b']' | b'}' | b'=' | b'.' => {
                        if c == b']' || c == b'}' {
                            depth = depth.checked_sub(1)?;
                        }
                        if reading_key {
                            let key = line[start..i].trim();
                            let key = if let Some(s) = key.strip_prefix('"') {
                                s.strip_suffix('"')?
                            } else if let Some(s) = key.strip_prefix('\'') {
                                s.strip_suffix('\'')?
                            } else {
                                key
                            };
                            path.push(key);
                            start = i + 1;
                            reading_key = c == b'.';
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        if header && (depth != 0 || reading_key) {
            return None;
        }
        if path.is_empty() {
            continue;
        }
        let key = if header || table.is_empty() {
            path.get(1).copied().filter(|_| path[0] == section)
        } else if table.as_slice() == [section] {
            Some(path[0])
        } else {
            None
        };
        if header {
            table = path;
        }
        if let Some(key) = key {
            if key == name || backend == Some(key) {
                return Some(idx + 1);
            }
            if section == "tools" && tool_key_matches_suffix(key, name) {
                ambiguous |= fallback.replace(idx + 1).is_some();
            }
        }
    }
    fallback.filter(|_| !ambiguous && multiline.is_none() && depth == 0)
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
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn run_foreground(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    workdir: &Path,
    program: &str,
    args: &[String],
    display_args: &[String],
    wait_for_enter: bool,
    mouse_enabled: bool,
) -> Result<(i32, u128)> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let _guard = TerminalGuard::suspend(terminal, mouse_enabled)?;

    let display_args: Vec<String> = display_args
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
        assert!(!command_exists(
            "definitely_nonexistent_binary_lazymise_xyz"
        ));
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
    fn review_editor_ignores_script_text_and_nested_tools() {
        let toml = r#"[tasks.build]
run = """
[tasks.deploy]
[tools.node]
"""
tools.node = "local"
other = '''
[tools]
node = "fake"
'''
[tools."org.tool"]
version = "1"
[tools.node]
version = "2"
[tasks."deploy"]"#;
        assert_eq!(find_task_line_in_toml(toml, "deploy"), Some(15));
        assert_eq!(find_tool_line_in_toml(toml, "node", None), Some(13));
        assert_eq!(find_tool_line_in_toml(toml, "org.tool", None), Some(11));
        assert_eq!(find_tool_line_in_toml(toml, "org", None), None);
        assert_eq!(
            find_tool_line_in_toml("tools.'a.b' = '1'", "a.b", None),
            Some(1)
        );
        assert_eq!(find_task_line_in_toml("run = '''\n[tasks.x]", "x"), None);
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
        assert_eq!(
            find_task_line_in_toml("[tasks.build]\n[tasks.\"web:build\"]", "web:build"),
            Some(2)
        );
        assert_eq!(
            find_task_line_in_toml("[tasks]\nbuild = 1\n'web:build' = 2", "web:build"),
            Some(3)
        );
    }
}
