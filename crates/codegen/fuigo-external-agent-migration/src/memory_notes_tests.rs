use super::*;

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), body).unwrap();
}

#[test]
fn slug_matches_claude_code_directory_names() {
    // Observed under a real ~/.claude/projects: the dot in `.claude` and every slash become `-`; existing `-` stays.
    assert_eq!(
        claude_project_slug(Path::new("/Users/me/.claude/skills/issue-care")),
        "-Users-me--claude-skills-issue-care"
    );
    assert_eq!(
        claude_project_slug(Path::new("/Volumes/Work/Projects/app")),
        "-Volumes-Work-Projects-app"
    );
}

#[test]
fn scan_reads_notes_and_skips_index_and_non_notes() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mem = home
        .path()
        .join(".claude/projects")
        .join(claude_project_slug(cwd.path()))
        .join("memory");
    write(&mem, "MEMORY.md", "- index");
    write(&mem, "b.md", "second");
    write(&mem, "a.md", "first");
    write(&mem, "blank.md", "  \n");
    write(&mem, "notes.txt", "not md");
    let items = scan_memory_notes(home.path(), cwd.path());
    let got: Vec<(&str, &str)> = items
        .iter()
        .map(|i| match i {
            ImportableItem::MemoryNote { name, body } => (name.as_str(), body.as_str()),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(got, vec![("a.md", "first"), ("b.md", "second")]);
}

#[test]
fn scan_reads_notes_from_a_custom_config_dir() {
    let config = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mem = config
        .path()
        .join("projects")
        .join(claude_project_slug(cwd.path()))
        .join("memory");
    write(&mem, "a.md", "first");
    let items = scan_memory_notes_in(config.path(), cwd.path());
    assert_eq!(items.len(), 1);
}

#[test]
fn scan_skips_oversize_and_missing_dir() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    assert!(scan_memory_notes(home.path(), cwd.path()).is_empty());
    let mem = home
        .path()
        .join(".claude/projects")
        .join(claude_project_slug(cwd.path()))
        .join("memory");
    write(&mem, "big.md", &"x".repeat(70 * 1024));
    assert!(scan_memory_notes(home.path(), cwd.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn scan_skips_symlinked_notes() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mem = home
        .path()
        .join(".claude/projects")
        .join(claude_project_slug(cwd.path()))
        .join("memory");
    std::fs::create_dir_all(&mem).unwrap();
    let outside = home.path().join("outside.md");
    std::fs::write(&outside, "secret").unwrap();
    std::os::unix::fs::symlink(&outside, mem.join("link.md")).unwrap();
    assert!(scan_memory_notes(home.path(), cwd.path()).is_empty());
}
