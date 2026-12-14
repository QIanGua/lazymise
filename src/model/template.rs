use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

const TEMPLATE_PREVIEW_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTemplate {
    pub name: String,
    pub path: PathBuf,
    pub files: Vec<String>,
    pub mise_toml_preview: String,
}

#[derive(Debug, Default)]
struct TreeNode {
    dirs: BTreeMap<String, TreeNode>,
    files: BTreeSet<String>,
}

impl TreeNode {
    fn insert(&mut self, rel_path: &str) {
        let parts: Vec<&str> = rel_path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return;
        }
        let mut cur = self;
        for dir in &parts[..parts.len() - 1] {
            cur = cur.dirs.entry((*dir).to_string()).or_default();
        }
        let leaf = parts[parts.len() - 1];
        // Hide placeholder `.gitkeep` files while preserving their parent directory in the tree
        if leaf != ".gitkeep" {
            cur.files.insert(leaf.to_string());
        }
    }

    fn render(&self, prefix: &str, out: &mut Vec<(String, bool)>) {
        let total = self.dirs.len() + self.files.len();
        let mut idx = 0usize;

        for (dir_name, child) in &self.dirs {
            idx += 1;
            let is_last = idx == total;
            let branch = if is_last { "└── " } else { "├── " };
            // Collapse single-child directory chains (e.g. `packages/core/`, `data/raw/`, `.mise/tasks/`)
            let mut label = dir_name.clone();
            let mut node = child;
            while node.files.is_empty() && node.dirs.len() == 1 {
                let (next_name, next_node) = node.dirs.iter().next().unwrap();
                label.push('/');
                label.push_str(next_name);
                node = next_node;
            }
            out.push((format!("{prefix}{branch}{label}/"), true));
            let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
            node.render(&next_prefix, out);
        }

        for file_name in &self.files {
            idx += 1;
            let is_last = idx == total;
            let branch = if is_last { "└── " } else { "├── " };
            out.push((format!("{prefix}{branch}{file_name}"), false));
        }
    }
}

impl WorkspaceTemplate {
    /// Render a clean `tree`-style project root layout from `self.files`.
    /// Returns `(line_text, is_directory)` pairs with directories first and `.gitkeep` noise collapsed.
    pub fn render_tree_lines(&self) -> Vec<(String, bool)> {
        let mut root = TreeNode::default();
        for rel in &self.files {
            root.insert(rel);
        }
        let mut out = Vec::new();
        root.render("", &mut out);
        out
    }

    /// Compact one-line summary of top-level directories and files (for menu previews).
    pub fn top_level_summary(&self) -> String {
        let mut dirs = BTreeSet::new();
        let mut files = BTreeSet::new();
        for rel in &self.files {
            let mut parts = rel.split(['/', '\\']).filter(|s| !s.is_empty());
            let Some(first) = parts.next() else {
                continue;
            };
            if parts.next().is_some() {
                dirs.insert(format!("{first}/"));
            } else if first != ".gitkeep" {
                files.insert(first);
            }
        }
        dirs.iter()
            .map(String::as_str)
            .chain(files)
            .collect::<Vec<_>>()
            .join("  ")
    }
}

/// Official `mise generate <target>` catalog entry for the `g` Generate & Scaffold modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MiseGenerateTarget {
    pub subcommand: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub default_args: &'static [&'static str],
    pub command_preview: &'static str,
    pub output_hint: &'static str,
}

/// All supported official `mise generate` subcommands.
pub const OFFICIAL_GENERATE_TARGETS: &[MiseGenerateTarget] = &[
    MiseGenerateTarget {
        subcommand: "config",
        label: "mise.toml config",
        description: "Generate a starter mise.toml configuration file",
        default_args: &["generate", "config"],
        command_preview: "mise generate config",
        output_hint: "mise.toml",
    },
    MiseGenerateTarget {
        subcommand: "devcontainer",
        label: "Dev Container",
        description: "Generate .devcontainer/devcontainer.json with mise",
        default_args: &["generate", "devcontainer"],
        command_preview: "mise generate devcontainer",
        output_hint: ".devcontainer/devcontainer.json",
    },
    MiseGenerateTarget {
        subcommand: "github-action",
        label: "GitHub Actions workflow",
        description: "Generate a CI workflow using jdx/mise-action",
        default_args: &["generate", "github-action"],
        command_preview: "mise generate github-action",
        output_hint: ".github/workflows/ (CI workflow)",
    },
    MiseGenerateTarget {
        subcommand: "git-pre-commit",
        label: "Git pre-commit hook",
        description: "Generate a git pre-commit hook running mise tasks",
        default_args: &["generate", "git-pre-commit"],
        command_preview: "mise generate git-pre-commit",
        output_hint: ".git/hooks/pre-commit",
    },
    MiseGenerateTarget {
        subcommand: "task-docs",
        label: "Task documentation",
        description: "Generate Markdown documentation for project tasks",
        default_args: &["generate", "task-docs"],
        command_preview: "mise generate task-docs",
        output_hint: "Markdown task docs (stdout / README)",
    },
    MiseGenerateTarget {
        subcommand: "task-stubs",
        label: "Task shell stubs",
        description: "Generate standalone executable stubs for mise tasks",
        default_args: &["generate", "task-stubs"],
        command_preview: "mise generate task-stubs",
        output_hint: "bin/ executable task stubs",
    },
    MiseGenerateTarget {
        subcommand: "tool-stub",
        label: "Tool stub",
        description: "Generate a lazy tool stub file",
        default_args: &["generate", "tool-stub"],
        command_preview: "mise generate tool-stub",
        output_hint: "lazy tool stub script",
    },
];

pub fn official_generate_targets() -> &'static [MiseGenerateTarget] {
    OFFICIAL_GENERATE_TARGETS
}

/// Discriminator for entries in the unified `g` Generate & Scaffold menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScaffoldKind {
    MiseGenerate {
        command_preview: &'static str,
        output_hint: &'static str,
        args: Vec<String>,
    },
    WorkspaceTemplate {
        template_name: String,
        path: PathBuf,
    },
}

/// Unified item consumed by the `g` Generate & Scaffold modal (official generators + custom templates).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldEntry {
    pub label: String,
    pub description: String,
    pub kind: ScaffoldKind,
}

/// Combine official `mise generate` targets and discovered custom workspace templates.
pub fn build_scaffold_catalog(custom_templates: &[WorkspaceTemplate]) -> Vec<ScaffoldEntry> {
    let mut items = Vec::with_capacity(OFFICIAL_GENERATE_TARGETS.len() + custom_templates.len());

    for target in OFFICIAL_GENERATE_TARGETS {
        items.push(ScaffoldEntry {
            label: format!("mise generate {}", target.subcommand),
            description: target.description.to_string(),
            kind: ScaffoldKind::MiseGenerate {
                command_preview: target.command_preview,
                output_hint: target.output_hint,
                args: target
                    .default_args
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            },
        });
    }

    for tpl in custom_templates {
        items.push(ScaffoldEntry {
            label: format!("template: {}", tpl.name),
            description: format!("Custom workspace template ({} files)", tpl.files.len()),
            kind: ScaffoldKind::WorkspaceTemplate {
                template_name: tpl.name.clone(),
                path: tpl.path.clone(),
            },
        });
    }

    items
}

/// Discover custom templates under `$MISE_TEMPLATES_DIR` or `~/.config/mise/templates`.
pub fn discover_templates() -> Vec<WorkspaceTemplate> {
    let base = std::env::var("MISE_TEMPLATES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".config/mise/templates")
        });

    discover_templates_in(&base)
}

/// Discover custom workspace templates inside an explicit directory.
#[allow(clippy::disallowed_methods)] // explicit I/O boundary
pub fn discover_templates_in(base: &Path) -> Vec<WorkspaceTemplate> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };

    let mut shared_files = Vec::new();
    let shared_dir = base.join("_shared");
    if shared_dir.is_dir() {
        collect_rel_files(&shared_dir, &shared_dir, &mut shared_files);
    }

    let mut templates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('_') || name.starts_with('.') {
            continue;
        }

        let mut files = shared_files.clone();
        collect_rel_files(&path, &path, &mut files);
        files.sort();
        files.dedup();

        let mise_toml_preview = read_preview_bounded(&path.join("mise.toml"))
            .unwrap_or_else(|| "(no mise.toml in template)".to_string());

        templates.push(WorkspaceTemplate {
            name,
            path,
            files,
            mise_toml_preview,
        });
    }

    templates.sort_by(|a, b| a.name.cmp(&b.name));
    templates
}

#[allow(clippy::disallowed_methods)] // explicit I/O boundary
fn read_preview_bounded(path: &Path) -> Option<String> {
    #[cfg(test)]
    crate::render_contract::record_io();
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(TEMPLATE_PREVIEW_MAX_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[allow(clippy::disallowed_methods)] // explicit I/O boundary
fn collect_rel_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    #[cfg(test)]
    crate::render_contract::record_io();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname == ".DS_Store" {
            continue;
        }
        if p.is_dir() {
            collect_rel_files(root, &p, out);
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().to_string());
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // isolated filesystem fixtures
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn official_generate_catalog_covers_all_seven_targets() {
        let subcommands: Vec<&str> = official_generate_targets()
            .iter()
            .map(|t| t.subcommand)
            .collect();
        assert_eq!(
            subcommands,
            vec![
                "config",
                "devcontainer",
                "github-action",
                "git-pre-commit",
                "task-docs",
                "task-stubs",
                "tool-stub",
            ]
        );
    }

    #[test]
    fn discovers_custom_templates_and_builds_unified_scaffold_catalog() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("lazymise-templates-{}-{nanos}", std::process::id()));
        let rust_tpl = base.join("rust-cli");
        let ignored_hidden = base.join(".git");
        let ignored_underscore = base.join("_shared");

        fs::create_dir_all(rust_tpl.join("src")).unwrap();
        fs::create_dir_all(&ignored_hidden).unwrap();
        fs::create_dir_all(&ignored_underscore).unwrap();
        fs::write(rust_tpl.join("mise.toml"), "[tools]\nrust = \"stable\"\n").unwrap();
        fs::write(rust_tpl.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(rust_tpl.join(".DS_Store"), "junk").unwrap();

        let discovered = discover_templates_in(&base);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "rust-cli");
        assert_eq!(discovered[0].files, vec!["mise.toml", "src/main.rs"]);
        assert!(
            discovered[0]
                .mise_toml_preview
                .contains("rust = \"stable\"")
        );

        let catalog = build_scaffold_catalog(&discovered);
        assert_eq!(catalog.len(), OFFICIAL_GENERATE_TARGETS.len() + 1);
        assert_eq!(catalog.last().unwrap().label, "template: rust-cli");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn renders_clean_project_root_tree_collapsing_gitkeep_and_single_child_dirs() {
        let tpl = WorkspaceTemplate {
            name: "research".into(),
            path: PathBuf::from("/tmp/templates/research"),
            files: vec![
                ".gitignore".into(),
                ".mise/tasks/tidy".into(),
                "AGENTS.md".into(),
                "data/raw/.gitkeep".into(),
                "data/raw/.gitkeep".into(),
                "mise.toml".into(),
                "docs/.gitkeep".into(),
                "mise.toml".into(),
            ],
            mise_toml_preview: String::new(),
        };

        let tree: Vec<String> = tpl
            .render_tree_lines()
            .into_iter()
            .map(|(l, _)| l)
            .collect();
        assert_eq!(
            tree,
            vec![
                "├── .mise/tasks/",
                "│   └── tidy",
                "├── data/raw/",
                "├── docs/",
                "├── .gitignore",
                "├── AGENTS.md",
                "└── mise.toml",
            ]
        );
        assert_eq!(
            tpl.top_level_summary(),
            ".mise/  data/  docs/  .gitignore  AGENTS.md  mise.toml"
        );
    }
}
