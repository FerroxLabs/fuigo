//! One rule parser for Cursor `.mdc`, Claude Code `paths:` and plain `.md` rules.
//!
//! Classifies a rule file by its frontmatter: always on, file-glob scoped, agent-fetched (description only) or manual.
//! The loader (`fuigo-agent`'s `agents_md`) and the touch tracker share this one parser.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleKind {
    Global,
    FileGlobbed(Vec<String>),
    AgentFetched,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRule {
    pub full_path: PathBuf,
    pub scope_dir: PathBuf,
    pub body: String,
    pub kind: RuleKind,
    /// The frontmatter `description`, when one is set and not blank.
    pub description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleFrontmatter {
    #[serde(default)]
    always_apply: Option<bool>,
    #[serde(default)]
    globs: Option<GlobField>,
    /// Claude Code's key; same meaning as `globs`.
    #[serde(default)]
    paths: Option<GlobField>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum GlobField {
    String(String),
    List(Vec<String>),
}

fn split_commas(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl GlobField {
    fn into_patterns(self) -> Vec<String> {
        match self {
            Self::String(value) => split_commas(&value).collect(),
            Self::List(values) => values.iter().flat_map(|v| split_commas(v)).collect(),
        }
    }
}

/// Classify one rule file. `.md` with no frontmatter, or none of the keys, is `Global` (today's behaviour); the same
/// state in a `.mdc` is `Manual`, as Cursor treats it.
pub fn parse_rule(scope_dir: PathBuf, full_path: PathBuf, content: &str) -> ParsedRule {
    let is_md = full_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    let (frontmatter, body) = split_frontmatter(content)
        .map(|(frontmatter, body)| (Some(frontmatter), body.to_owned()))
        .unwrap_or((None, content.to_owned()));

    let fm = frontmatter.and_then(parse_frontmatter);
    let (kind, description) = match fm {
        None => (
            if is_md {
                RuleKind::Global
            } else {
                RuleKind::Manual
            },
            None,
        ),
        Some(fm) => {
            let description = fm.description.filter(|d| !d.trim().is_empty());
            let globs: Vec<String> = fm
                .globs
                .into_iter()
                .chain(fm.paths)
                .flat_map(GlobField::into_patterns)
                .collect();
            let kind = if fm.always_apply == Some(true) {
                RuleKind::Global
            } else if !globs.is_empty() {
                RuleKind::FileGlobbed(globs)
            } else if description.is_some() {
                // R-61: description-only is agent-fetched only for `.mdc`, the source format's own meaning. A `.md`
                // rule keeps loading always, as in 1.0.50.
                if is_md {
                    RuleKind::Global
                } else {
                    RuleKind::AgentFetched
                }
            } else if is_md {
                // R-81(6): a `.md` rule is never Manual (`alwaysApply: false` alone, or an empty `globs:`), as in 1.0.50.
                RuleKind::Global
            } else {
                RuleKind::Manual
            };
            (kind, description)
        }
    };

    ParsedRule {
        full_path,
        scope_dir,
        body: body.trim_start().to_owned(),
        kind,
        description,
    }
}

fn parse_frontmatter(yaml: &str) -> Option<RuleFrontmatter> {
    if let Ok(parsed) = serde_yaml::from_str::<RuleFrontmatter>(yaml) {
        return Some(parsed);
    }

    let mut parsed = RuleFrontmatter::default();
    let mut saw_field = false;
    for line in yaml.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key {
            "alwaysApply" => {
                parsed.always_apply = Some(value.eq_ignore_ascii_case("true"));
                saw_field = true;
            }
            "globs" if !value.is_empty() => {
                parsed.globs = Some(GlobField::String(value.to_owned()));
                saw_field = true;
            }
            "paths" if !value.is_empty() => {
                parsed.paths = Some(GlobField::String(value.to_owned()));
                saw_field = true;
            }
            "description" if !value.is_empty() => {
                parsed.description = Some(value.to_owned());
                saw_field = true;
            }
            _ => {}
        }
    }

    saw_field.then_some(parsed)
}

fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))?;

    for delimiter in ["\n---\n", "\n---\r\n", "\r\n---\r\n", "\r\n---\n"] {
        if let Some(index) = rest.find(delimiter) {
            let body_start = index + delimiter.len();
            return Some((&rest[..index], &rest[body_start..]));
        }
    }

    if rest.trim_end() == "---" {
        return Some(("", ""));
    }

    None
}

/// Whether `read_path` matches any of a rule's globs (relative globs are matched against `scope_dir`).
pub fn file_globs_match(scope_dir: &Path, read_path: &Path, globs: &[String]) -> bool {
    let absolute_read_path = path_to_unix(read_path);
    let relative_candidate = read_path
        .strip_prefix(scope_dir)
        .ok()
        .map(path_to_unix)
        .unwrap_or_default();

    globs.iter().any(|glob| {
        let normalized = glob.replace('\\', "/");
        if Path::new(&normalized).is_absolute() {
            return glob_matches(&normalized, &absolute_read_path);
        }
        glob_matches(&normalized, &relative_candidate)
            || glob_matches(&normalize_relative_glob(&normalized), &relative_candidate)
    })
}

fn normalize_relative_glob(glob: &str) -> String {
    if !glob.contains('/') || glob.ends_with('/') {
        format!("**/{glob}")
    } else {
        glob.to_owned()
    }
}

fn glob_matches(pattern: &str, candidate: &str) -> bool {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .is_ok_and(|glob| glob.compile_matcher().is_match(candidate))
}

fn path_to_unix(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(name: &str, content: &str) -> ParsedRule {
        parse_rule(PathBuf::from("/r"), PathBuf::from("/r").join(name), content)
    }

    #[test]
    fn mdc_always_apply_is_global() {
        assert_eq!(
            parse("a.mdc", "---\nalwaysApply: true\n---\nx").kind,
            RuleKind::Global
        );
    }

    #[test]
    fn mdc_globs_comma_string_and_list() {
        let want = RuleKind::FileGlobbed(vec!["*.rs".into(), "*.toml".into()]);
        assert_eq!(
            parse("a.mdc", "---\nglobs: \"*.rs, *.toml\"\n---\nx").kind,
            want
        );
        assert_eq!(
            parse("a.mdc", "---\nglobs: [\"*.rs\", \"*.toml\"]\n---\nx").kind,
            want
        );
    }

    #[test]
    fn mdc_description_only_is_agent_fetched() {
        let r = parse("a.mdc", "---\ndescription: Use for db work\n---\nx");
        assert_eq!(r.kind, RuleKind::AgentFetched);
        assert_eq!(r.description.as_deref(), Some("Use for db work"));
    }

    #[test]
    fn mdc_without_keys_is_manual() {
        assert_eq!(parse("a.mdc", "just text").kind, RuleKind::Manual);
        assert_eq!(
            parse("a.mdc", "---\nfoo: bar\n---\nx").kind,
            RuleKind::Manual
        );
    }

    #[test]
    fn md_description_only_stays_global() {
        let r = parse("a.md", "---\ndescription: Use for db work\n---\nx");
        assert_eq!(r.kind, RuleKind::Global);
        assert_eq!(r.description.as_deref(), Some("Use for db work"));
    }

    #[test]
    fn md_rule_without_frontmatter_or_keys_stays_global() {
        assert_eq!(parse("a.md", "just text").kind, RuleKind::Global);
        assert_eq!(
            parse("a.md", "---\nfoo: bar\n---\nx").kind,
            RuleKind::Global
        );
    }

    /// R-81(6): a `.md` rule is never Manual; `alwaysApply: false` alone or an empty `globs:` keeps it Global (1.0.50).
    #[test]
    fn md_with_always_apply_false_or_empty_globs_stays_global() {
        for fm in [
            "alwaysApply: false",
            "globs: \"\"",
            "globs: []",
            "alwaysApply: false\nglobs: \"\"",
        ] {
            assert_eq!(
                parse("a.md", &format!("---\n{fm}\n---\nx")).kind,
                RuleKind::Global,
                "{fm}"
            );
        }
        assert_eq!(
            parse("a.mdc", "---\nalwaysApply: false\n---\nx").kind,
            RuleKind::Manual
        );
    }

    #[test]
    fn claude_paths_key_is_file_globbed() {
        assert_eq!(
            parse("a.md", "---\npaths:\n  - \"src/**/*.ts\"\n---\nx").kind,
            RuleKind::FileGlobbed(vec!["src/**/*.ts".into()])
        );
    }

    #[test]
    fn globs_match_relative_to_scope() {
        let g = vec!["*.rs".to_string()];
        assert!(file_globs_match(
            Path::new("/r"),
            Path::new("/r/a/b.rs"),
            &g
        ));
        assert!(!file_globs_match(
            Path::new("/r"),
            Path::new("/r/a/b.py"),
            &g
        ));
    }
}
