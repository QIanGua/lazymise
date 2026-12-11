//! Validate the bilingual documentation's machine-comparable CLI/normal-mode key contract.
use std::collections::BTreeMap;

use clap::{CommandFactory, Parser, ValueEnum};
use lazymise::action::Panel;
use lazymise::app::keymap::{KeyScope, all_bindings};
use lazymise::cli::{Cli, StartTab};

const EN: &str = include_str!("../README.md");
const ZH: &str = include_str!("../README.zh-CN.md");

fn code_tokens(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

fn cli_rows(readme: &str) -> Vec<&str> {
    readme
        .lines()
        .filter(|line| line.starts_with("| `-") && !line.contains("<!-- key:"))
        .collect()
}

fn shell_commands(readme: &str) -> Vec<&str> {
    let mut shell = false;
    let mut commands = Vec::new();
    for line in readme.lines() {
        if line.starts_with("```") {
            shell = line == "```bash";
        } else if shell {
            let command = line.split('#').next().unwrap().trim();
            if !command.is_empty() {
                commands.push(command);
            }
        }
    }
    commands
}

fn check_cli(readme: &str) -> Result<(), String> {
    let mut command = Cli::command();
    command.build();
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
    let rows = cli_rows(readme);
    let mut actual_flags: Vec<_> = rows
        .iter()
        .map(|row| code_tokens(row.split('|').nth(1).unwrap()))
        .collect();
    expected_flags.sort();
    actual_flags.sort();
    if actual_flags != expected_flags {
        return Err(format!(
            "CLI flags differ: {actual_flags:?} vs {expected_flags:?}"
        ));
    }
    let tabs = rows
        .iter()
        .map(|row| code_tokens(row))
        .find(|row| row.contains(&"--tab <TAB>"))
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
    let expected: Vec<&str> = ["-t", "--tab <TAB>"]
        .into_iter()
        .chain(expected_tabs.iter().map(String::as_str))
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
    for example in shell_commands(readme)
        .into_iter()
        .filter(|cmd| cmd.starts_with("lazymise"))
    {
        Cli::try_parse_from(example.split_whitespace())
            .map_err(|err| format!("invalid CLI example {example}: {err}"))?;
    }
    Ok(())
}

fn check_keys(readme: &str) -> Result<(), String> {
    // Compare action IDs and all documented aliases against the executable typed registry.
    let mut expected = BTreeMap::new();
    for binding in all_bindings() {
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
    let mut scope = None;
    let mut in_keys = false;
    for line in readme.lines() {
        if line == "## Keybindings" || line == "## 快捷键说明" {
            in_keys = true;
            continue;
        }
        if line.starts_with("## ") {
            in_keys = false;
        }
        if !in_keys {
            continue;
        }
        if line.starts_with("### ") {
            scope = Some(
                Panel::ALL
                    .into_iter()
                    .find(|panel| line.contains(&format!("`[{}]`", panel.number())))
                    .map_or(0, Panel::number),
            );
        }
        if !line.starts_with("| `") {
            continue;
        }
        let scope = scope.ok_or("key row outside section")?;
        let column = line.split(" | ").next().ok_or("missing key column")?;
        let ids = line
            .split_once("<!-- key:")
            .and_then(|(_, tail)| tail.split_once(" -->"))
            .map(|(ids, _)| ids)
            .ok_or("missing key action ID")?;
        let mut groups = column.split(" / ");
        for id in ids.split(',') {
            let keys = expected
                .remove(&(scope, id.to_owned()))
                .ok_or_else(|| format!("unknown or duplicate action {id} in scope {scope}"))?;
            let group = groups
                .next()
                .ok_or_else(|| format!("missing keys for {id}"))?;
            if code_tokens(group) != keys {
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
        check_keys(readme).unwrap();
    }
}

#[test]
fn checker_rejects_semantic_drift_even_with_unchanged_table_counts() {
    for readme in [EN, ZH] {
        assert!(check_cli(&readme.replace("--dir <DIR>", "--wrong <DIR>")).is_err());
        assert!(check_cli(&readme.replace("--dir <DIR>", "--dir <WRONG>")).is_err());
        let swapped = readme
            .replace("`-E`,", "`-C`,")
            .replace("`-C`, `--dir", "`-E`, `--dir");
        assert!(check_cli(&swapped).is_err());
        let help = cli_rows(readme)
            .into_iter()
            .find(|row| row.contains("`--help`"))
            .unwrap();
        assert!(check_cli(&readme.replace(help, &format!("{help}\n{help}"))).is_err());
        assert!(check_cli(&format!("{readme}\n```bash\nlazymise --tab bogus\n```")).is_err());
        assert!(
            check_keys(&readme.replace("`j` (`↓`) / `k` (`↑`)", "`k` (`↓`) / `j` (`↑`)")).is_err()
        );
        assert!(
            check_keys(
                &readme
                    .replace("`←`", "`→`")
                    .replace("`l` (`→`)", "`l` (`←`)")
            )
            .is_err()
        );
        assert!(check_keys(&readme.replace("| `g` |", "| `z` |")).is_err());
        assert!(
            check_keys(&readme.replace(
                "<!-- key:ConfigOpenGenerate -->",
                "<!-- key:ConfigFormat -->"
            ))
            .is_err()
        );
    }
}
