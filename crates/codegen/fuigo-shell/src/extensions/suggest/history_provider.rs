use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use arc_swap::ArcSwap;

use super::{
    RankedSuggestion, RefreshGuard, SuggestContext, SuggestionSource, stamp_whole_line_range,
};
use crate::session::prompt_history;

const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_CROSS_CWD_ENTRIES: usize = 200;
const MAX_CROSS_CWD_DIRS: usize = 20;
const MAX_SHELL_HISTORY_ENTRIES: usize = 200;
const MAX_RESULTS: usize = 10;

pub(crate) struct HistoryProvider;

impl HistoryProvider {
    pub(crate) async fn suggest(&self, ctx: &SuggestContext) -> Vec<RankedSuggestion> {
        let prefix = ctx.prefix();
        if prefix.is_empty() {
            return Vec::new();
        }

        let cwd = ctx.cwd.clone();
        let local = tokio::task::spawn_blocking(move || load_local_bash(&cwd))
            .await
            .unwrap_or_default();

        let shell_history = get_or_refresh_shell_history_cache().await;
        let cross_cwd = get_or_refresh_cross_cwd_cache().await;

        let mut results =
            rank_history_matches(prefix, &local, &shell_history.commands, &cross_cwd.prompts);
        // History carries the full command: it replaces the whole line.
        stamp_whole_line_range(&mut results, ctx.text.len());
        results
    }
}

/// Rank history matches from three tiers of history sources.
/// Priority order: local fuigo bash history, then shell history, then cross-CWD history.
fn rank_history_matches(
    prefix: &str,
    local: &[String],
    shell_history: &[String],
    cross_cwd: &[String],
) -> Vec<RankedSuggestion> {
    if prefix.is_empty() {
        return Vec::new();
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut results = Vec::new();

    for prompt in local.iter().chain(shell_history).chain(cross_cwd) {
        if !prompt.starts_with(prefix) || !seen.insert(prompt.as_str()) {
            continue;
        }

        let base_priority = (10i32).saturating_sub(results.len() as i32).max(0);
        let priority = if *prompt == *prefix {
            base_priority + 30
        } else {
            base_priority
        };

        let text = prompt.clone();
        results.push(RankedSuggestion {
            display: text.clone(),
            insert_text: text,
            description: String::new(),
            source: SuggestionSource::History,
            priority,
            is_ghost_candidate: results.is_empty(),
            replace_range: None,
            token_text: None,
            truncated: false,
        });

        if results.len() >= MAX_RESULTS {
            break;
        }
    }

    results
}

// --- Local (per-CWD) cache ---

/// History file -> its (mtime, length) when parsed, and the bash prompts.
type LocalCache = HashMap<PathBuf, ((SystemTime, u64), Arc<Vec<String>>)>;

static LOCAL_CACHE: LazyLock<Mutex<LocalCache>> = LazyLock::new(Default::default);

/// The folder's bash prompts, reparsed only when the history file changes.
fn load_local_bash(cwd: &str) -> Arc<Vec<String>> {
    let path = prompt_history::prompt_history_path(cwd);
    // Taken before the read, so an append during the read is picked up next time.
    let Some(stamp) = std::fs::metadata(&path)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())))
    else {
        return Arc::default();
    };
    let cache = || LOCAL_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((seen, prompts)) = cache().get(&path)
        && *seen == stamp
    {
        return Arc::clone(prompts);
    }
    let Ok(prompts) = prompt_history::load_bash_prompts(cwd) else {
        return Arc::default();
    };
    let prompts = Arc::new(prompts);
    let mut cache = cache();
    if cache.len() >= MAX_CROSS_CWD_DIRS {
        cache.clear();
    }
    cache.insert(path, (stamp, Arc::clone(&prompts)));
    prompts
}

// --- Cross-CWD cache ---

struct CrossCwdCache {
    prompts: Vec<String>,
    updated_at: Instant,
}

static CROSS_CWD_CACHE: OnceLock<ArcSwap<CrossCwdCache>> = OnceLock::new();
static CROSS_CWD_REFRESHING: AtomicBool = AtomicBool::new(false);

async fn get_or_refresh_cross_cwd_cache() -> Arc<CrossCwdCache> {
    let swap = CROSS_CWD_CACHE.get_or_init(|| {
        ArcSwap::from_pointee(CrossCwdCache {
            prompts: Vec::new(),
            updated_at: Instant::now() - CACHE_TTL - Duration::from_secs(1),
        })
    });

    refresh_cross_cwd_cache(swap, &CROSS_CWD_REFRESHING, scan_cross_cwd_prompts).await
}

/// The refresh itself, parameterised on its cache, flag and scan so a test can drive it with private ones.
async fn refresh_cross_cwd_cache(
    swap: &ArcSwap<CrossCwdCache>,
    flag: &'static AtomicBool,
    scan: impl FnOnce() -> Vec<String> + Send + 'static,
) -> Arc<CrossCwdCache> {
    let current = swap.load_full();
    if current.updated_at.elapsed() < CACHE_TTL {
        return current;
    }

    let Some(_refreshing) = RefreshGuard::try_acquire(flag) else {
        return current;
    };

    match tokio::task::spawn_blocking(scan).await {
        Ok(prompts) => {
            let new = Arc::new(CrossCwdCache {
                prompts,
                updated_at: Instant::now(),
            });
            swap.store(Arc::clone(&new));
            new
        }
        Err(_) => current,
    }
}

fn scan_cross_cwd_prompts() -> Vec<String> {
    let sessions_dir = fuigo_config::sessions_root();
    let entries = match std::fs::read_dir(&sessions_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut dirs: Vec<(std::path::PathBuf, std::time::SystemTime)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((e.path(), mtime))
        })
        .collect();

    dirs.sort_by(|a, b| b.1.cmp(&a.1));

    let mut prompts = Vec::new();
    for (dir, _) in dirs.iter().take(MAX_CROSS_CWD_DIRS) {
        if prompts.len() >= MAX_CROSS_CWD_ENTRIES {
            break;
        }

        let cwd = match crate::util::fuigo_home::decode_cwd_from_dirname(dir) {
            Some(decoded) => decoded,
            None => continue,
        };

        if let Ok(dir_prompts) = prompt_history::load_bash_prompts(&cwd) {
            let remaining = MAX_CROSS_CWD_ENTRIES - prompts.len();
            prompts.extend(dir_prompts.into_iter().take(remaining));
        }
    }

    prompts
}

// --- Shell history cache ---

struct ShellHistoryCache {
    commands: Vec<String>,
    updated_at: Instant,
}

/// Longer TTL for shell history; the file rarely changes during a session.
const SHELL_HISTORY_CACHE_TTL: Duration = Duration::from_secs(300);

static SHELL_HISTORY_CACHE: OnceLock<ArcSwap<ShellHistoryCache>> = OnceLock::new();
static SHELL_HISTORY_REFRESHING: AtomicBool = AtomicBool::new(false);

async fn get_or_refresh_shell_history_cache() -> Arc<ShellHistoryCache> {
    let swap = SHELL_HISTORY_CACHE.get_or_init(|| {
        ArcSwap::from_pointee(ShellHistoryCache {
            commands: Vec::new(),
            updated_at: Instant::now() - SHELL_HISTORY_CACHE_TTL - Duration::from_secs(1),
        })
    });

    refresh_shell_history_cache(swap, &SHELL_HISTORY_REFRESHING, load_shell_history).await
}

/// The refresh itself, parameterised on its cache, flag and loader so a test can drive it with private ones.
async fn refresh_shell_history_cache(
    swap: &ArcSwap<ShellHistoryCache>,
    flag: &'static AtomicBool,
    load: impl FnOnce() -> Vec<String> + Send + 'static,
) -> Arc<ShellHistoryCache> {
    let current = swap.load_full();
    if current.updated_at.elapsed() < SHELL_HISTORY_CACHE_TTL {
        return current;
    }

    let Some(_refreshing) = RefreshGuard::try_acquire(flag) else {
        return current;
    };

    match tokio::task::spawn_blocking(load).await {
        Ok(commands) => {
            let new = Arc::new(ShellHistoryCache {
                commands,
                updated_at: Instant::now(),
            });
            swap.store(Arc::clone(&new));
            new
        }
        Err(_) => current,
    }
}

/// Detect the user's shell and load history from the appropriate file.
///
/// Returns the most recent commands in reverse chronological order, capped at [`MAX_SHELL_HISTORY_ENTRIES`].
fn load_shell_history() -> Vec<String> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell_name = std::path::Path::new(&shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let home = match home_dir() {
        Some(h) => h,
        None => return Vec::new(),
    };

    // Respect HISTFILE if set, otherwise use shell-specific defaults.
    let histfile = std::env::var("HISTFILE").ok().map(PathBuf::from);

    match shell_name {
        "zsh" => {
            let path = histfile.unwrap_or_else(|| home.join(".zsh_history"));
            load_zsh_history(&path)
        }
        "fish" => load_fish_history(&home.join(".local/share/fish/fish_history")),
        // Default to bash (covers "bash" and unknown shells)
        _ => {
            let path = histfile.unwrap_or_else(|| home.join(".bash_history"));
            load_bash_history(&path)
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    fuigo_dirs::home_dir()
}

/// Keep only the most recent `max` entries, reverse to most-recent-first, and deduplicate consecutive identical entries.
fn trim_to_recent(commands: &mut Vec<String>, max: usize) {
    let start = commands.len().saturating_sub(max);
    commands.drain(..start);
    commands.reverse();
    commands.dedup();
}

/// Load bash history (one command per line).
///
/// Skips `#<timestamp>` lines emitted by `HISTTIMEFORMAT`.
fn load_bash_history(path: &std::path::Path) -> Vec<String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let reader = BufReader::new(file);
    let mut commands = Vec::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let trimmed = line.trim();
        // Skip empty lines and HISTTIMEFORMAT timestamp markers (`#1700000000`)
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        commands.push(trimmed.to_owned());
    }

    trim_to_recent(&mut commands, MAX_SHELL_HISTORY_ENTRIES);
    commands
}

/// Load zsh history.
/// Lines may be in extended format (`: timestamp:0;command`) or plain format (one command per line).
///
/// TODO: zsh represents multiline commands with backslash-newline continuations in the history file.
/// Currently each continuation line is treated as a separate command, yielding broken fragments for multiline entries.
fn load_zsh_history(path: &std::path::Path) -> Vec<String> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };

    // zsh history may contain invalid UTF-8 (from metafied bytes); use lossy conversion
    let content = String::from_utf8_lossy(&data);
    let mut commands = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Extended history format: `: 1234567890:0;actual command`
        let cmd = if let Some(rest) = trimmed.strip_prefix(": ") {
            // Find the `;` separator after the timestamp:duration part
            rest.find(';').map(|pos| &rest[pos + 1..]).unwrap_or(rest)
        } else {
            trimmed
        };

        if !cmd.is_empty() {
            commands.push(cmd.to_owned());
        }
    }

    trim_to_recent(&mut commands, MAX_SHELL_HISTORY_ENTRIES);
    commands
}

/// Load fish history. The file uses a YAML-like format:
/// ```text
/// - cmd: some command
///   when: 1234567890
/// - cmd: another command
///   when: 1234567891
/// ```
fn load_fish_history(path: &std::path::Path) -> Vec<String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let reader = BufReader::new(file);
    let mut commands = Vec::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        // Fish history entries start with "- cmd: "
        if let Some(cmd) = line.strip_prefix("- cmd: ") {
            let cmd = cmd.trim();
            if !cmd.is_empty() {
                commands.push(cmd.to_owned());
            }
        }
    }

    trim_to_recent(&mut commands, MAX_SHELL_HISTORY_ENTRIES);
    commands
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn exact_prefix_match_gets_bonus() {
        let local = vec!["git commit".into(), "git checkout".into()];
        let results = rank_history_matches("git commit", &local, &[], &[]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].insert_text, "git commit");
        assert!(
            results[0].priority >= 30,
            "exact match priority {} should be >= 30",
            results[0].priority
        );
    }

    #[test]
    fn partial_matches_decay_by_position() {
        let local = vec![
            "git commit -m fix".into(),
            "git checkout main".into(),
            "git cherry-pick abc".into(),
        ];
        let results = rank_history_matches("git c", &local, &[], &[]);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].priority, 10);
        assert_eq!(results[1].priority, 9);
        assert_eq!(results[2].priority, 8);
    }

    #[test]
    fn priorities_decrease_per_position() {
        let local: Vec<String> = (0..5).map(|i| format!("test_{i}")).collect();
        let results = rank_history_matches("test", &local, &[], &[]);
        assert_eq!(results.len(), 5);
        let priorities: Vec<i32> = results.iter().map(|r| r.priority).collect();
        assert_eq!(priorities, &[10, 9, 8, 7, 6]);
    }

    #[test]
    fn deduplicates_across_local_and_cross_cwd() {
        let local = vec!["git push".into(), "git pull".into()];
        let cross = vec!["git pull".into(), "git fetch".into()];
        let results = rank_history_matches("git p", &local, &[], &cross);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].insert_text, "git push");
        assert_eq!(results[1].insert_text, "git pull");
    }

    #[test]
    fn local_takes_priority_over_cross_cwd() {
        let local = vec!["git push origin main".into()];
        let cross = vec!["git push origin dev".into()];
        let results = rank_history_matches("git push", &local, &[], &cross);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].insert_text, "git push origin main");
        assert!(results[0].priority > results[1].priority);
    }

    #[test]
    fn first_match_is_ghost_candidate() {
        let local = vec!["ls -la".into(), "ls -lh".into()];
        let results = rank_history_matches("ls", &local, &[], &[]);
        assert!(results[0].is_ghost_candidate);
        assert!(!results[1].is_ghost_candidate);
    }

    #[test]
    fn empty_prefix_returns_nothing() {
        let local = vec!["git commit".into()];
        assert!(rank_history_matches("", &local, &[], &[]).is_empty());
    }

    #[test]
    fn no_matching_prefix_returns_empty() {
        let local = vec!["git commit".into()];
        assert!(rank_history_matches("docker", &local, &[], &[]).is_empty());
    }

    #[test]
    fn caps_at_max_results() {
        let local: Vec<String> = (0..20).map(|i| format!("test_cmd_{i}")).collect();
        let results = rank_history_matches("test", &local, &[], &[]);
        assert_eq!(results.len(), MAX_RESULTS);
    }

    #[test]
    fn cross_cwd_duplicates_filtered() {
        let local = vec!["make build".into()];
        let cross = vec!["make build".into(), "make test".into()];
        let results = rank_history_matches("make", &local, &[], &cross);
        let texts: Vec<&str> = results.iter().map(|r| r.insert_text.as_str()).collect();
        assert_eq!(texts, &["make build", "make test"]);
    }

    #[test]
    fn exact_match_among_partial_matches() {
        let local = vec![
            "cargo build --release".into(),
            "cargo build".into(),
            "cargo bench".into(),
        ];
        let results = rank_history_matches("cargo build", &local, &[], &[]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].priority, 10);
        assert_eq!(results[1].priority, 9 + 30);
        assert!(results[1].priority > results[0].priority);
    }

    #[test]
    fn empty_local_and_cross_cwd() {
        assert!(rank_history_matches("git", &[], &[], &[]).is_empty());
    }

    #[test]
    fn single_char_prefix() {
        let local = vec!["git commit".into(), "grep foo".into(), "ls".into()];
        let results = rank_history_matches("g", &local, &[], &[]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].insert_text, "git commit");
        assert_eq!(results[1].insert_text, "grep foo");
    }

    // --- Shell history priority ordering ---

    #[test]
    fn shell_history_ranked_between_local_and_cross_cwd() {
        let local = vec!["git push origin main".into()];
        let shell = vec!["git push origin staging".into()];
        let cross = vec!["git push origin dev".into()];
        let results = rank_history_matches("git push", &local, &shell, &cross);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].insert_text, "git push origin main");
        assert_eq!(results[1].insert_text, "git push origin staging");
        assert_eq!(results[2].insert_text, "git push origin dev");
        // Priority decreases: local, then shell, then cross
        assert!(results[0].priority > results[1].priority);
        assert!(results[1].priority > results[2].priority);
    }

    #[test]
    fn shell_history_deduplicates_with_local() {
        let local = vec!["ls -la".into()];
        let shell = vec!["ls -la".into(), "ls -lh".into()];
        let results = rank_history_matches("ls", &local, &shell, &[]);
        let texts: Vec<&str> = results.iter().map(|r| r.insert_text.as_str()).collect();
        assert_eq!(texts, &["ls -la", "ls -lh"]);
    }

    // --- Bash history parsing ---

    #[test]
    fn parse_bash_history_basic() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ls -la").unwrap();
        writeln!(f, "cd /tmp").unwrap();
        writeln!(f, "echo hello").unwrap();
        let commands = load_bash_history(f.path());
        // Commands come back in reverse chronological order
        assert_eq!(commands, &["echo hello", "cd /tmp", "ls -la"]);
    }

    #[test]
    fn parse_bash_history_skips_empty_lines() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ls").unwrap();
        writeln!(f).unwrap();
        writeln!(f, "   ").unwrap();
        writeln!(f, "pwd").unwrap();
        let commands = load_bash_history(f.path());
        assert_eq!(commands, &["pwd", "ls"]);
    }

    #[test]
    fn parse_bash_history_caps_at_limit() {
        let mut f = NamedTempFile::new().unwrap();
        for i in 0..300 {
            writeln!(f, "cmd_{i}").unwrap();
        }
        let commands = load_bash_history(f.path());
        assert_eq!(commands.len(), MAX_SHELL_HISTORY_ENTRIES);
        // The most recent command comes first
        assert_eq!(commands[0], "cmd_299");
    }

    #[test]
    fn parse_bash_history_deduplicates() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ls").unwrap();
        writeln!(f, "pwd").unwrap();
        writeln!(f, "ls").unwrap();
        let commands = load_bash_history(f.path());
        // Dedup removes only consecutive duplicates, and "ls", "pwd", "ls" has none, so all three survive
        assert_eq!(commands, &["ls", "pwd", "ls"]);
    }

    #[test]
    fn parse_bash_history_skips_timestamp_markers() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "#1700000000").unwrap();
        writeln!(f, "ls -la").unwrap();
        writeln!(f, "#1700000001").unwrap();
        writeln!(f, "cd /tmp").unwrap();
        let commands = load_bash_history(f.path());
        assert_eq!(commands, &["cd /tmp", "ls -la"]);
    }

    #[test]
    fn parse_bash_history_comment_only_lines() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "#1700000000").unwrap();
        writeln!(f, "# this is also a comment").unwrap();
        writeln!(f, "#not-a-timestamp-but-still-skipped").unwrap();
        writeln!(f, "echo hello").unwrap();
        let commands = load_bash_history(f.path());
        assert_eq!(commands, &["echo hello"]);
    }

    #[test]
    fn parse_bash_history_missing_file() {
        let commands = load_bash_history(std::path::Path::new("/nonexistent/.bash_history"));
        assert!(commands.is_empty());
    }

    // --- Zsh history parsing ---

    #[test]
    fn parse_zsh_history_extended_format() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, ": 1700000000:0;ls -la").unwrap();
        writeln!(f, ": 1700000001:0;cd /tmp").unwrap();
        writeln!(f, ": 1700000002:0;echo hello world").unwrap();
        let commands = load_zsh_history(f.path());
        assert_eq!(commands, &["echo hello world", "cd /tmp", "ls -la"]);
    }

    #[test]
    fn parse_zsh_history_plain_format() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ls -la").unwrap();
        writeln!(f, "cd /tmp").unwrap();
        let commands = load_zsh_history(f.path());
        assert_eq!(commands, &["cd /tmp", "ls -la"]);
    }

    #[test]
    fn parse_zsh_history_mixed_format() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "plain command").unwrap();
        writeln!(f, ": 1700000000:0;extended command").unwrap();
        let commands = load_zsh_history(f.path());
        assert_eq!(commands, &["extended command", "plain command"]);
    }

    #[test]
    fn parse_zsh_history_skips_empty_lines() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, ": 1700000000:0;ls").unwrap();
        writeln!(f).unwrap();
        writeln!(f, ": 1700000001:0;pwd").unwrap();
        let commands = load_zsh_history(f.path());
        assert_eq!(commands, &["pwd", "ls"]);
    }

    #[test]
    fn parse_zsh_history_caps_at_limit() {
        let mut f = NamedTempFile::new().unwrap();
        for i in 0..300 {
            writeln!(f, ": {i}:0;cmd_{i}").unwrap();
        }
        let commands = load_zsh_history(f.path());
        assert_eq!(commands.len(), MAX_SHELL_HISTORY_ENTRIES);
        assert_eq!(commands[0], "cmd_299");
    }

    #[test]
    fn parse_zsh_history_missing_file() {
        let commands = load_zsh_history(std::path::Path::new("/nonexistent/.zsh_history"));
        assert!(commands.is_empty());
    }

    #[test]
    fn parse_zsh_history_extended_with_semicolon_in_command() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, ": 1700000000:0;echo foo; echo bar").unwrap();
        let commands = load_zsh_history(f.path());
        // The command includes everything after the first `;`
        assert_eq!(commands, &["echo foo; echo bar"]);
    }

    // --- Fish history parsing ---

    #[test]
    fn parse_fish_history_basic() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "- cmd: ls -la").unwrap();
        writeln!(f, "  when: 1700000000").unwrap();
        writeln!(f, "- cmd: cd /tmp").unwrap();
        writeln!(f, "  when: 1700000001").unwrap();
        let commands = load_fish_history(f.path());
        assert_eq!(commands, &["cd /tmp", "ls -la"]);
    }

    #[test]
    fn parse_fish_history_no_when() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "- cmd: ls").unwrap();
        writeln!(f, "- cmd: pwd").unwrap();
        let commands = load_fish_history(f.path());
        assert_eq!(commands, &["pwd", "ls"]);
    }

    #[test]
    fn parse_fish_history_skips_non_cmd_lines() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "- cmd: ls").unwrap();
        writeln!(f, "  when: 12345").unwrap();
        writeln!(f, "  paths:").unwrap();
        writeln!(f, "    - /some/path").unwrap();
        writeln!(f, "- cmd: pwd").unwrap();
        let commands = load_fish_history(f.path());
        assert_eq!(commands, &["pwd", "ls"]);
    }

    #[test]
    fn parse_fish_history_caps_at_limit() {
        let mut f = NamedTempFile::new().unwrap();
        for i in 0..300 {
            writeln!(f, "- cmd: cmd_{i}").unwrap();
            writeln!(f, "  when: {i}").unwrap();
        }
        let commands = load_fish_history(f.path());
        assert_eq!(commands.len(), MAX_SHELL_HISTORY_ENTRIES);
        assert_eq!(commands[0], "cmd_299");
    }

    #[test]
    fn parse_fish_history_missing_file() {
        let commands = load_fish_history(std::path::Path::new("/nonexistent/fish/fish_history"));
        assert!(commands.is_empty());
    }

    #[test]
    fn parse_fish_history_empty_cmd_skipped() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "- cmd: ").unwrap();
        writeln!(f, "- cmd: ls").unwrap();
        let commands = load_fish_history(f.path());
        assert_eq!(commands, &["ls"]);
    }

    /// A refresh dropped mid-scan (a cancelled completion) must free its flag, or every later refresh is skipped.
    ///
    /// Deterministic: the test owns its cache and flag (the process-wide ones are shared with every test that runs a
    /// suggestion, so another test could legitimately hold the global flag at the moment of the assertion), and the
    /// scan blocks on a channel until released, so the first poll is always parked mid-scan.
    #[tokio::test]
    async fn cross_cwd_refresh_dropped_mid_scan_frees_its_flag() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let stale = || CrossCwdCache {
            prompts: Vec::new(),
            updated_at: Instant::now() - CACHE_TTL - Duration::from_secs(1),
        };
        let swap = ArcSwap::from_pointee(stale());
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let mut refresh = Box::pin(refresh_cross_cwd_cache(&swap, &FLAG, move || {
            let _ = parked.recv();
            Vec::new()
        }));
        tokio::select! {
            biased;
            _ = &mut refresh => panic!("the refresh finished before its scan was released"),
            _ = std::future::ready(()) => {}
        }
        assert!(
            FLAG.load(std::sync::atomic::Ordering::Acquire),
            "a parked refresh must hold the flag"
        );
        drop(refresh);
        assert!(
            !FLAG.load(std::sync::atomic::Ordering::Acquire),
            "a dropped refresh left the refresh flag set"
        );
        drop(release);
        let again = refresh_cross_cwd_cache(&swap, &FLAG, || vec!["fresh".to_string()]).await;
        assert_eq!(
            again.prompts,
            ["fresh"],
            "a later refresh must run, not be skipped"
        );
    }

    /// Same property for the shell-history refresh; see the cross-cwd test above for why it is deterministic.
    #[tokio::test]
    async fn shell_history_refresh_dropped_mid_scan_frees_its_flag() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let stale = || ShellHistoryCache {
            commands: Vec::new(),
            updated_at: Instant::now() - SHELL_HISTORY_CACHE_TTL - Duration::from_secs(1),
        };
        let swap = ArcSwap::from_pointee(stale());
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let mut refresh = Box::pin(refresh_shell_history_cache(&swap, &FLAG, move || {
            let _ = parked.recv();
            Vec::new()
        }));
        tokio::select! {
            biased;
            _ = &mut refresh => panic!("the refresh finished before its scan was released"),
            _ = std::future::ready(()) => {}
        }
        assert!(
            FLAG.load(std::sync::atomic::Ordering::Acquire),
            "a parked refresh must hold the flag"
        );
        drop(refresh);
        assert!(
            !FLAG.load(std::sync::atomic::Ordering::Acquire),
            "a dropped refresh left the refresh flag set"
        );
        drop(release);
        let again = refresh_shell_history_cache(&swap, &FLAG, || vec!["fresh".to_string()]).await;
        assert_eq!(
            again.commands,
            ["fresh"],
            "a later refresh must run, not be skipped"
        );
    }
}

#[cfg(test)]
mod local_cache_tests {
    use super::*;
    use crate::session::prompt_history::{PromptEntry, append_prompt, prompt_history_path};

    /// Same mtime and length: the second request must be served from the cache, not reread.
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: rewrites a history file in a test-owned folder"
    )]
    #[tokio::test]
    async fn an_unchanged_history_file_is_not_reread() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cwd = tmp.path().join("p").to_string_lossy().into_owned();
        let entry = PromptEntry {
            timestamp: chrono::Utc::now(),
            session_id: "s".into(),
            prompt: "zqxcache aaa".into(),
            is_bash: true,
        };
        append_prompt(&cwd, &entry).unwrap();
        let ctx = SuggestContext {
            text: "zqxcache".into(),
            cursor: 8,
            cwd: cwd.clone(),
        };
        let texts =
            |r: Vec<RankedSuggestion>| r.into_iter().map(|s| s.insert_text).collect::<Vec<_>>();
        let first = texts(HistoryProvider.suggest(&ctx).await);
        assert_eq!(first, ["zqxcache aaa"]);

        let path = prompt_history_path(&cwd);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let rewritten = std::fs::read_to_string(&path)
            .unwrap()
            .replace("aaa", "bbb");
        std::fs::write(&path, rewritten).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(mtime).unwrap();
        assert_eq!(texts(HistoryProvider.suggest(&ctx).await), first);

        append_prompt(
            &cwd,
            &PromptEntry {
                prompt: "zqxcache new".into(),
                ..entry
            },
        )
        .unwrap();
        assert!(texts(HistoryProvider.suggest(&ctx).await).contains(&"zqxcache new".to_string()));
    }
}
