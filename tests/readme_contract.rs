//! Validate the bilingual documentation's machine-comparable CLI/normal-mode key contract.
use std::collections::BTreeMap;

use clap::{Command, CommandFactory, Parser, ValueEnum};
use lazymise::action::Panel;
use lazymise::app::keymap::{KeyBinding, KeyScope, all_bindings};
use lazymise::cli::{Cli, StartTab};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser as Markdown, Tag, TagEnd};

const EN: &str = include_str!("../README.md");
const ZH: &str = include_str!("../README.zh-CN.md");

fn code_tokens(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

struct TableRow<'a> {
    section: &'a str,
    subsection: &'a str,
    column: String,
    details: &'a str,
}

impl TableRow<'_> {
    fn is_cli(&self) -> bool {
        matches!(self.subsection, "### CLI Usage" | "### 命令行用法")
    }

    fn flags(&self) -> Vec<String> {
        self.column
            .split(',')
            .map(|flag| flag.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn actions(&self) -> Result<&str, String> {
        self.details
            .split_once("<!-- key:")
            .and_then(|(_, tail)| tail.split_once("-->"))
            .map(|(ids, _)| ids.trim())
            .ok_or_else(|| format!("missing action ID for {}", self.column))
    }
}

fn table_rows(readme: &str) -> Vec<TableRow<'_>> {
    let mut events = Markdown::new_ext(readme, Options::ENABLE_TABLES).into_offset_iter();
    let (mut section, mut subsection) = ("", "");
    let mut rows = Vec::new();
    while let Some((event, span)) = events.next() {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H2,
                ..
            }) => {
                section = readme[span].trim();
                subsection = "";
            }
            Event::Start(Tag::Heading {
                level: HeadingLevel::H3,
                ..
            }) => subsection = readme[span].trim(),
            Event::Start(Tag::TableRow) => {
                let Some((Event::Start(Tag::TableCell), cell)) = events.next() else {
                    unreachable!("Markdown table row starts with a cell");
                };
                let mut column = String::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::End(TagEnd::TableCell) => break,
                        Event::Text(text) | Event::Code(text) => column.push_str(&text),
                        _ => {}
                    }
                }
                rows.push(TableRow {
                    section,
                    subsection,
                    column,
                    details: &readme[cell.end..span.end],
                });
            }
            _ => {}
        }
    }
    rows
}

fn check_cli_examples(readme: &str, program: &str) -> Result<(), String> {
    let mut section = readme
        .lines()
        .skip_while(|line| !matches!(*line, "### CLI Usage" | "### 命令行用法"))
        .skip(1);
    let mut count = 0;
    while let Some(line) = section.next() {
        if line.starts_with('#') {
            break;
        }
        if line != "```bash" {
            continue;
        }
        for example in section.by_ref().take_while(|line| *line != "```") {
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
    let rows: Vec<_> = table_rows(readme)
        .into_iter()
        .filter(TableRow::is_cli)
        .collect();
    check_cli_flags(&rows, &command)?;
    let tabs = rows
        .iter()
        .find(|row| row.flags().iter().any(|flag| flag == "--tab <TAB>"))
        .map(|row| code_tokens(row.details))
        .ok_or("missing --tab documentation")?;
    let expected_tabs: Vec<_> = StartTab::value_variants()
        .iter()
        .map(|tab| tab.to_possible_value().unwrap().get_name().to_owned())
        .collect();
    // The table explicitly lists each tab value, its default and the compatibility alias.
    let default = command
        .get_arguments()
        .find(|arg| arg.get_id() == "tab")
        .unwrap()
        .get_default_values()[0]
        .to_str()
        .unwrap();
    let expected: Vec<&str> = expected_tabs
        .iter()
        .map(String::as_str)
        .chain([default, "templates", "config"])
        .collect();
    if tabs != expected
        || Cli::try_parse_from(["lazymise", "--tab", "templates"])
            .map(|cli| cli.tab)
            .ok()
            != Some(StartTab::Config)
    {
        return Err("CLI tab contract differs".into());
    }
    check_cli_examples(readme, command.get_name())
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
    for row in table_rows(readme)
        .into_iter()
        .filter(|row| matches!(row.section, "## Keybindings" | "## 快捷键说明"))
    {
        let scope = Panel::ALL
            .into_iter()
            .find(|panel| row.subsection.contains(&format!("`[{}]`", panel.number())))
            .map_or(0, Panel::number);
        let ids = row.actions()?;
        let mut groups = row.column.trim().split(" / ");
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
    for readme in [EN, ZH] {
        let heading = readme
            .lines()
            .find(|line| matches!(*line, "### CLI Usage" | "### 命令行用法"))
            .unwrap();
        let with_example = |example: &str| {
            readme.replace(heading, &format!("{heading}\n\n```bash\n{example}\n```"))
        };
        for example in [
            "lazymisex --tab jobs",
            "other --tab jobs",
            "lazymise --tab bogus",
            "lazymise -C 'unclosed",
        ] {
            assert!(check_cli(&with_example(example)).is_err(), "{example}");
        }
        for example in [
            "lazymise --help",
            "lazymise --version",
            r#"lazymise -C 'two # words' -E dev\ profile # explanation"#,
        ] {
            check_cli(&with_example(example)).unwrap();
        }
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
        check_cli_flags(&table_rows(&table), &command)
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
