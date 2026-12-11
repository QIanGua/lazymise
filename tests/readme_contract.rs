//! Validate the bilingual documentation's machine-comparable CLI/normal-mode key contract.
use std::collections::BTreeMap;

use clap::{Command, CommandFactory, Parser, ValueEnum};
use lazymise::action::Panel;
use lazymise::app::keymap::{KeyBinding, KeyScope, all_bindings};
use lazymise::cli::{Cli, StartTab};
use pulldown_cmark::{
    CodeBlockKind, Event, HeadingLevel, Options, Parser as Markdown, Tag, TagEnd,
};

const EN: &str = include_str!("../README.md");
const ZH: &str = include_str!("../README.zh-CN.md");

struct TableRow<'a> {
    section: String,
    subsection: String,
    cells: Vec<String>,
    source: &'a str,
}

impl TableRow<'_> {
    fn is_cli(&self) -> bool {
        cli_heading(&self.subsection)
    }

    fn flags(&self) -> Vec<String> {
        self.cells[0]
            .split(',')
            .map(|flag| flag.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn actions(&self) -> Result<&str, String> {
        self.source
            .split_once("<!-- key:")
            .and_then(|(_, tail)| tail.split_once("-->"))
            .map(|(ids, _)| ids.trim())
            .ok_or_else(|| format!("missing action ID for {}", self.cells[0]))
    }
}

fn cli_heading(heading: &str) -> bool {
    matches!(heading, "CLI Usage" | "命令行用法")
}

fn visible_text<'a>(
    events: &mut impl Iterator<Item = (Event<'a>, std::ops::Range<usize>)>,
    end: TagEnd,
) -> String {
    let mut text = String::new();
    for (event, _) in events {
        match event {
            Event::End(tag) if tag == end => break,
            Event::Text(value) | Event::Code(value) => text.push_str(&value),
            Event::HardBreak | Event::SoftBreak => text.push(' '),
            _ => {}
        }
    }
    text
}

#[derive(Default)]
struct Readme<'a> {
    rows: Vec<TableRow<'a>>,
    cli_blocks: Vec<String>,
}

fn parse_readme(source: &str) -> Readme<'_> {
    let mut events = Markdown::new_ext(source, Options::ENABLE_TABLES).into_offset_iter();
    let (mut section, mut subsection) = (String::new(), String::new());
    let mut doc = Readme::default();
    while let Some((event, span)) = events.next() {
        match event {
            Event::Start(Tag::Heading { level, .. }) if level <= HeadingLevel::H3 => {
                let name = visible_text(&mut events, TagEnd::Heading(level));
                if level == HeadingLevel::H3 {
                    subsection = name;
                } else {
                    section = name;
                    subsection.clear();
                }
            }
            Event::Start(Tag::TableRow) => {
                let mut cells = Vec::new();
                while let Some((part, _)) = events.next() {
                    match part {
                        Event::Start(Tag::TableCell) => {
                            cells.push(visible_text(&mut events, TagEnd::TableCell))
                        }
                        Event::End(TagEnd::TableRow) => break,
                        _ => {}
                    }
                }
                doc.rows.push(TableRow {
                    section: section.clone(),
                    subsection: subsection.clone(),
                    cells,
                    source: &source[span],
                });
            }
            Event::Start(Tag::CodeBlock(kind)) if cli_heading(&subsection) => {
                let language = match &kind {
                    CodeBlockKind::Indented => "",
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or(""),
                };
                if matches!(
                    language.to_ascii_lowercase().as_str(),
                    "" | "sh" | "shell" | "bash" | "zsh" | "fish" | "ksh" | "dash"
                ) {
                    doc.cli_blocks
                        .push(visible_text(&mut events, TagEnd::CodeBlock));
                }
            }
            _ => {}
        }
    }
    doc
}

fn check_cli_examples(blocks: &[String], program: &str) -> Result<(), String> {
    let mut count = 0;
    for block in blocks {
        for example in block.lines() {
            let args =
                shlex::split(example).ok_or_else(|| format!("invalid shell quoting: {example}"))?;
            let Some(name) = args.first() else { continue };
            if name != program {
                return Err(format!("expected {program} in CLI example: {example}"));
            }
            if let Err(err) = Cli::try_parse_from(args)
                && err.exit_code() != 0
            {
                return Err(format!("invalid CLI example {example}: {err}"));
            }
            count += 1;
        }
    }
    if count == 0 {
        return Err("missing CLI usage examples".into());
    }
    Ok(())
}

fn check_cli_flags(rows: &[TableRow<'_>], command: &Command) -> Result<(), String> {
    let mut expected_flags: Vec<_> = command
        .get_arguments()
        .map(|arg| {
            let mut flags = Vec::new();
            if let Some(short) = arg.get_short() {
                flags.push(format!("-{short}"));
            }
            if let Some(long) = arg.get_long() {
                let mut flag = format!("--{long}");
                if let Some(names) = arg.get_value_names() {
                    for name in names {
                        flag.push_str(&format!(" <{name}>"));
                    }
                }
                flags.push(flag);
            }
            flags
        })
        .collect();
    let mut actual_flags: Vec<_> = rows.iter().map(TableRow::flags).collect();
    expected_flags.sort();
    actual_flags.sort();
    if actual_flags != expected_flags {
        return Err(format!(
            "CLI flags differ: {actual_flags:?} vs {expected_flags:?}"
        ));
    }
    Ok(())
}

fn check_cli(readme: &str) -> Result<(), String> {
    let mut command = Cli::command();
    command.build();
    let doc = parse_readme(readme);
    let rows: Vec<_> = doc.rows.into_iter().filter(TableRow::is_cli).collect();
    check_cli_flags(&rows, &command)?;
    let tabs = rows
        .iter()
        .find(|row| row.flags().iter().any(|flag| flag == "--tab <TAB>"))
        .ok_or("missing --tab documentation")?;
    check_tab(tabs, &command)?;
    check_cli_examples(&doc.cli_blocks, command.get_name())
}

fn check_tab(row: &TableRow<'_>, command: &Command) -> Result<(), String> {
    let [_, values, description] = row.cells.as_slice() else {
        return Err("missing tab columns".into());
    };
    let (default_marker, open, close, alias_separator, alias_suffix) =
        if row.subsection == "命令行用法" {
            ("（默认 ", '（', '）', " 作为 ", " 的兼容别名")
        } else {
            ("(default: ", '(', ')', " accepted as an alias for ", "")
        };
    let (choices, default) = values
        .trim()
        .strip_suffix(close)
        .and_then(|s| s.split_once(default_marker))
        .ok_or("missing tab default")?;
    let expected_choices: Vec<_> = StartTab::value_variants()
        .iter()
        .map(|tab| tab.to_possible_value().unwrap().get_name().to_owned())
        .collect();
    if choices.split('|').map(str::trim).collect::<Vec<_>>() != expected_choices {
        return Err("tab choices differ".into());
    }
    let tab = command
        .get_arguments()
        .find(|arg| arg.get_id() == "tab")
        .unwrap();
    if Some(default.trim()) != tab.get_default_values()[0].to_str() {
        return Err("tab default differs".into());
    }
    let (alias, target) = description
        .trim()
        .strip_suffix(close)
        .and_then(|s| s.split_once(open))
        .and_then(|(_, clause)| clause.strip_suffix(alias_suffix))
        .and_then(|s| s.split_once(alias_separator))
        .ok_or("missing tab alias")?;
    let parsed =
        Cli::try_parse_from([command.get_name(), "--tab", alias]).map_err(|e| e.to_string())?;
    if alias != "templates"
        || parsed.tab != StartTab::Config
        || parsed.tab.to_possible_value().unwrap().get_name() != target
    {
        return Err("tab alias differs".into());
    }
    Ok(())
}

fn matches_key_group(group: &str, keys: &[String]) -> bool {
    let Some((primary, aliases)) = keys.split_first() else {
        return false;
    };
    let Some(mut rest) = group.trim().strip_prefix(primary) else {
        return false;
    };
    for alias in aliases {
        rest = rest.trim_start();
        if let Some(parenthesized) = rest.strip_prefix('(') {
            let Some((key, tail)) = parenthesized.split_once(')') else {
                return false;
            };
            if key.trim() != alias {
                return false;
            }
            rest = tail;
        } else {
            let Some(tail) = [",", "or ", "或"]
                .iter()
                .find_map(|sep| rest.strip_prefix(sep))
                .and_then(|tail| tail.trim_start().strip_prefix(alias))
            else {
                return false;
            };
            rest = tail;
        }
    }
    rest.trim().is_empty()
}

fn check_keys(readme: &str, bindings: &[KeyBinding]) -> Result<(), String> {
    // Compare action IDs and all documented aliases against the executable typed registry.
    let mut expected = BTreeMap::new();
    for binding in bindings {
        let scope = match binding.scope {
            KeyScope::Global => 0,
            KeyScope::Panel(panel) => panel.number(),
        };
        expected.insert(
            (scope, format!("{:?}", binding.action)),
            binding
                .keys
                .iter()
                .map(|seq| seq.display())
                .collect::<Vec<_>>(),
        );
    }
    for row in parse_readme(readme)
        .rows
        .into_iter()
        .filter(|row| matches!(row.section.as_str(), "Keybindings" | "快捷键说明"))
    {
        let scope = Panel::ALL
            .into_iter()
            .find(|panel| row.subsection.contains(&format!("[{}]", panel.number())))
            .map_or(0, Panel::number);
        let ids = row.actions()?;
        let mut groups = row.cells[0].trim().split(" / ");
        for id in ids.split(',') {
            let keys = expected
                .remove(&(scope, id.to_owned()))
                .ok_or_else(|| format!("unknown or duplicate action {id} in scope {scope}"))?;
            let group = groups
                .next()
                .ok_or_else(|| format!("missing keys for {id}"))?;
            if !matches_key_group(group, &keys) {
                return Err(format!("key mismatch for {id}: {group} vs {keys:?}"));
            }
        }
        if groups.next().is_some() {
            return Err(format!("extra key group for {ids}"));
        }
    }
    if !expected.is_empty() {
        return Err(format!("undocumented keys: {expected:?}"));
    }
    Ok(())
}

#[test]
fn bilingual_readmes_match_cli_and_key_registry() {
    for readme in [EN, ZH] {
        check_cli(readme).unwrap();
        check_keys(readme, all_bindings()).unwrap();
    }
}

#[test]
fn cli_examples_check_the_program_and_shell_arguments() {
    for heading in ["CLI Usage", "命令行用法"] {
        let check = |block| {
            let markdown = format!(
                "### {heading}\n\n```bash\nlazymise\n```\n\n{block}\n\n## Development\n\n```sh\nmise run build\n```"
            );
            check_cli_examples(&parse_readme(&markdown).cli_blocks, "lazymise")
        };
        for block in [
            "```bash\nlazymisex --tab jobs\n```",
            "~~~shell\nother --tab jobs\n~~~",
            "````sh\nlazymise --tab bogus\n````",
            "```zsh\nlazymise -C 'unclosed\n```",
            "    lazymise --tab bogus",
        ] {
            assert!(check(block).is_err(), "{block}");
        }
        check("~~~sh\nlazymise --help\nlazymise --version\nlazymise -C 'two # words' -E dev\\ profile # explanation\n~~~").unwrap();
    }
}

#[test]
fn tab_columns_check_visible_choices_default_and_alias_separately() {
    let mut command = Cli::command();
    command.build();
    for (heading, default, alias) in [
        (
            "CLI Usage",
            "(default: tasks)",
            "Focus (templates accepted as an alias for config)",
        ),
        (
            "命令行用法",
            "（默认 tasks）",
            "面板（templates 作为 config 的兼容别名）",
        ),
    ] {
        let check = |choices: &str, default: &str, alias: &str| {
            let md = format!(
                "### {heading}\n\n| Flag | Values | Description |\n| --- | --- | --- |\n| --tab | {choices} {default} | {alias} |"
            );
            check_tab(&parse_readme(&md).rows[0], &command)
        };
        let choices = r"tasks \| tools \| env \| config \| `jobs`";
        check(choices, default, alias).unwrap();
        assert!(check(&format!(r"{choices} \| debug"), default, alias).is_err());
        assert!(check(choices, &default.replace("tasks", "jobs"), alias).is_err());
        assert!(check(choices, default, &alias.replace("config", "jobs")).is_err());
        assert!(check(choices, default, &alias.replace("templates", "jobs")).is_err());
    }
}

#[test]
fn checker_rejects_undocumented_flags_and_wrong_associations() {
    let mut command = Command::new("fixture")
        .arg(clap::arg!(-C --dir <DIR>))
        .arg(clap::arg!(-E --env <ENV>));
    command.build();
    let check = |rows: &[&str]| {
        let mut table = String::from("| Flag | Description |\n| --- | --- |\n");
        for column in rows {
            table.push_str(&format!("| {column} | Option |\n"));
        }
        check_cli_flags(&parse_readme(&table).rows, &command)
    };
    let dir = "-C, `--dir <DIR>`";
    let env = "-E, `--env <ENV>`";
    let help = "-h, --help";
    check(&[dir, env, help]).unwrap();
    for rows in [
        vec!["-C, `--wrong <DIR>`", env, help],
        vec!["-C, `--dir <WRONG>`", env, help],
        vec!["-E, `--dir <DIR>`", "-C, `--env <ENV>`", help],
        vec![dir, env, help, help],
        vec![dir, env, help, "--debug"],
        vec!["`-C`, `--dir <DIR>`, --debug", env, help],
    ] {
        assert!(check(&rows).unwrap_err().starts_with("CLI flags differ"));
    }
}

#[test]
fn checker_validates_every_key_and_alias_in_each_action_group() {
    use lazymise::action::Action;
    let bindings: Vec<_> = all_bindings()
        .iter()
        .filter(|b| {
            matches!(
                b.action,
                Action::MoveDown | Action::MoveUp | Action::ConfigOpenGenerate
            )
        })
        .cloned()
        .collect();
    let check = |keys, extra, generate| {
        let doc = format!(
            "## Keybindings\n### Global\n| Key | Action |\n| --- | --- |\n| {keys} | Down / up <!-- key:MoveDown,MoveUp --> |\n{extra}\n### Panel `[4]` Config\n| Key | Action |\n| --- | --- |\n{generate}\n"
        );
        check_keys(&doc, &bindings)
    };
    let nav = "j, ↓ / k, ↑";
    let generate = "| g | Generate <!-- key:ConfigOpenGenerate --> |";
    check(nav, "", generate).unwrap();
    check("`j` (`↓`) / `k` (`↑`)", "", generate).unwrap();
    for keys in [
        "k (↓) / j (↑)",
        "j (↑) / k (↓)",
        "`j` (`↓`), B / `k` (`↑`)",
        "j (↓), or / k (↑)",
    ] {
        assert!(
            check(keys, "", generate)
                .unwrap_err()
                .starts_with("key mismatch")
        );
    }
    assert!(
        check(nav, "| B | Undocumented |", generate)
            .unwrap_err()
            .starts_with("missing action ID")
    );
    assert!(
        check(nav, "", "| z | Generate <!-- key:ConfigOpenGenerate --> |")
            .unwrap_err()
            .starts_with("key mismatch")
    );
    assert!(
        check(nav, "", "| g | Generate <!-- key:ConfigFormat --> |")
            .unwrap_err()
            .starts_with("unknown or duplicate action")
    );
}
