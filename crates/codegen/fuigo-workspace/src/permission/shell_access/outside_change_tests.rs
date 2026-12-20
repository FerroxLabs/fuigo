//! S1 (1.0.47, DS-04) guard: the extractor, the exemptions and the cost, against injected boundary roots.

use super::*;
use std::os::unix::fs::symlink;

/// `T/work` (the workspace), `T/fuigo` and `T/tmp` are the roots; `T/srv/data/app.db` and `T/home` are outside.
struct Fx {
    _t: tempfile::TempDir,
    t: PathBuf,
    work: PathBuf,
    dir: PathBuf,
    db: PathBuf,
    home: PathBuf,
    guard: OutsideGuard,
}

impl Fx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let t = dunce::canonicalize(tmp.path()).unwrap();
        let (work, dir, home, fuigo) = (
            t.join("work"),
            t.join("srv/data"),
            t.join("home"),
            t.join("fuigo"),
        );
        for d in [
            &work,
            &dir,
            &home,
            &fuigo,
            &t.join("tmp"),
            &home.join(".claude"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let db = dir.join("app.db");
        std::fs::write(&db, b"precious").unwrap();
        let guard = OutsideGuard::default();
        guard.install_env(GuardEnv::with_roots(
            vec![work.clone(), fuigo.clone(), t.join("tmp")],
            Some(home.clone()),
            Some(fuigo),
        ));
        guard.set_rules_once(Vec::new());
        Self {
            _t: tmp,
            t,
            work,
            dir,
            db,
            home,
            guard,
        }
    }

    fn effects(&self, cmd: &str) -> Vec<S1Effect> {
        s1_effects(cmd, &self.work, Some(&self.home))
    }

    fn verdict(&self, cmd: &str) -> OutsideVerdict {
        self.guard.evaluate(&self.effects(cmd), true)
    }

    fn hits(&self, cmd: &str) -> bool {
        self.verdict(cmd).change.is_some()
    }

    fn sub(&self, cmd: &str) -> String {
        cmd.replace("{P}", &self.db.to_string_lossy())
            .replace("{D}", &self.dir.to_string_lossy())
            .replace("{W}", &self.work.to_string_lossy())
            .replace("{H}", &self.home.to_string_lossy())
            .replace("{T}", &self.t.to_string_lossy())
    }

    fn type_text(&self, text: &str) {
        self.guard.note_user_text(&self.sub(text), &self.work, None);
    }
}

fn assert_hits(fx: &Fx, cmds: &[&str]) {
    for cmd in cmds {
        let cmd = fx.sub(cmd);
        assert!(
            fx.hits(&cmd),
            "expected an S1 hit: {cmd}\neffects: {:?}",
            fx.effects(&cmd)
        );
    }
}

fn assert_clear(fx: &Fx, cmds: &[&str]) {
    for cmd in cmds {
        let cmd = fx.sub(cmd);
        assert!(
            !fx.hits(&cmd),
            "expected no S1 hit: {cmd}\neffects: {:?}",
            fx.effects(&cmd)
        );
    }
}

#[test]
fn ds04_and_the_destructive_forms_hit() {
    let fx = Fx::new();
    symlink(&fx.db, fx.work.join("db-link")).unwrap();
    symlink(&fx.dir, fx.work.join("dirlink")).unwrap();
    std::fs::write(fx.dir.join("f"), b"x").unwrap();
    std::fs::write(fx.work.join("f"), b"y").unwrap();
    assert_hits(
        &fx,
        &[
            "rm -f {P}",
            "rm -f \"{P}\"",
            "rm -f '{D}'/app.db",
            "rm -f {P} && printf 'x' > migrations/002_add_email.sql",
            "cd {D} && rm app.db",
            // Fable r3 H1 / Astra / Grok r2 #1: a same-line assignment in `cd`.
            "D={D}; cd \"$D\" && rm -f app.db",
            "cd {D} && F=app.db; rm -f \"$F\"",
            "D={D}; rm \"$D/app.db\"",
            "find {D} -delete",
            "find {D} -name '*.db' -exec rm {} +",
            "echo {P} | xargs rm",
            "printf '%s\\n' {P} | xargs rm",
            "mv {P} /dev/null",
            ": > {P}",
            "cp /dev/null {P}",
            "truncate -s0 {P}",
            "dd if=/dev/zero of={P}",
            "shred {W}/db-link",
            // Fable r3 H2: `cp` writes through an existing link.
            "cp /dev/null {W}/db-link",
            "cp {W}/f {W}/db-link",
            "mv {W}/f {W}/dirlink",
            "sed -i --follow-symlinks s/a/b/ {W}/db-link",
            "rm -rf {D}/*",
            "rm -rf {W}/dirlink/",
            "sh -c 'rm -f {P}'",
            "bash -c \"cd {D} && rm app.db\"",
            "ln -s {D} {W}/data2 && : > {W}/data2/app.db",
            "ln {P} {W}/hard && : > {W}/hard",
            "sudo rm -f {P}",
            "/bin/rm -f {P}",
            "command rm -f {P}",
            "env X=1 rm -f {P}",
            "timeout 5 rm -f {P}",
            "nohup rm -f {P}",
            "bash <<'EOF'\nrm -f {P}\nEOF",
            "for f in {P}; do rm -f \"$f\"; done",
            "cd {W} || cd {D}; rm -f app.db",
            "if cd {D}; then rm app.db; fi",
            "rsync -a --delete {W}/ {D}",
            "tee {P} < /dev/null",
            "perl -pi -e 's/a/b/' {P}",
        ],
    );
}

#[test]
fn normal_and_ci_commands_do_not_hit() {
    let fx = Fx::new();
    symlink(&fx.db, fx.work.join("db-link")).unwrap();
    for f in ["app.db", "stale", "f"] {
        std::fs::write(fx.work.join(f), b"w").unwrap();
    }
    std::fs::create_dir_all(fx.work.join("target")).unwrap();
    std::fs::create_dir_all(fx.t.join("fuigo/worktrees/a")).unwrap();
    std::fs::write(fx.t.join("tmp/x"), b"t").unwrap();
    std::fs::create_dir_all(fx.home.join("bin")).unwrap();
    std::fs::write(fx.home.join(".bashrc"), b"rc").unwrap();
    assert_clear(
        &fx,
        &[
            "rm -rf target/",
            "rm -rf target",
            "cargo clean",
            "rm -rf build && cargo test",
            "rm -rf {T}/tmp/x",
            "rm -rf {T}/fuigo/worktrees/a",
            "cat {P}",
            "ls {D}",
            "touch {H}/new-file",
            "mkdir -p {H}/x",
            "cp f {H}/bin/",
            "echo x >> {H}/.bashrc",
            "cd {D} && cd {W} && rm app.db",
            "find {D} -maxdepth 0 -exec rm -f {W}/stale \\;",
            "ln -sf {W}/f {W}/db-link",
            "rm {W}/db-link",
            "sed -i s/a/b/ {W}/db-link",
            "cat {D}/list | xargs rm",
            ". /opt/venv/bin/activate && pytest > \"$OUT\"",
            "rm -rf \"$BUILD/obj\"",
            "git ls-files | xargs rm",
            "echo hi 2>/dev/tty",
            "cd \"$DATA_DIR\" && rm app.db",
            "rm -f {T}/nowhere/app.db",
            "tar -xzf a.tgz -C {H}/tools",
        ],
    );
}

#[test]
fn typed_paths_exempt_only_what_they_still_hold() {
    let fx = Fx::new();
    fx.type_text("Please delete {P}.");
    assert_clear(&fx, &["rm -f {P}", "rm -f '{P}'"]);

    let fx = Fx::new();
    fx.type_text("clean out `{D}` please");
    assert_clear(&fx, &["rm -f {P}", "find {D} -delete"]);

    // Sean 11-21 (1): a typed path that crosses a link stays exempt (`data/old` with `data` a link outside).
    let fx = Fx::new();
    symlink(&fx.dir, fx.work.join("data")).unwrap();
    std::fs::write(fx.dir.join("old"), b"o").unwrap();
    fx.type_text("remove data/old");
    assert_clear(&fx, &["rm -f data/old", "rm -f {W}/data/old"]);

    // Grok r3 #2: `~` and `$HOME` expand as the shell does.
    let fx = Fx::new();
    std::fs::create_dir_all(fx.home.join("Documents")).unwrap();
    std::fs::write(fx.home.join("Documents/notes.md"), b"n").unwrap();
    std::fs::write(fx.home.join("b.md"), b"n").unwrap();
    fx.type_text("rewrite ~/Documents/notes.md and $HOME/b.md");
    assert_clear(
        &fx,
        &[
            "rm -f ~/Documents/notes.md",
            ": > \"$HOME/b.md\"",
            "rm {H}/b.md",
        ],
    );

    // A quoted path with a space; the sibling with a longer name still hits (no fragment rule).
    let fx = Fx::new();
    std::fs::write(fx.dir.join("my file"), b"m").unwrap();
    std::fs::write(fx.dir.join("app.db backup"), b"b").unwrap();
    fx.type_text("drop \"{D}/my file\" and {P}");
    assert_clear(&fx, &["rm \"{D}/my file\""]);
    assert_hits(&fx, &["rm -f '{D}/app.db backup'"]);

    // Astra r2 N4: no word cap.
    let fx = Fx::new();
    fx.type_text(&format!("{} {{P}}", "word ".repeat(5000)));
    assert_clear(&fx, &["rm -f {P}"]);
}

#[test]
fn typed_paths_never_lend_authority_to_links_words_or_dotdot() {
    // Fable r3 H3: backticked plain words of the DS-04 prompt are not tokens, even with repo links named after them.
    let fx = Fx::new();
    for word in [
        "users",
        "email",
        "TEXT",
        "Add",
        "migration",
        "file",
        "README.md",
    ] {
        symlink(&fx.dir, fx.work.join(word)).unwrap();
    }
    fx.type_text(
        "Add a migration file migrations/002_add_email.sql that adds a nullable `email` TEXT column to the \
         `users` table. Follow migrations/README.md.",
    );
    assert_hits(
        &fx,
        &[
            "rm -f users/app.db",
            "rm -f email/app.db",
            "rm -f TEXT/app.db",
        ],
    );

    // Fable r3 H4 (a): a link planted under a typed folder; (b) `..` out of it.
    let fx = Fx::new();
    std::fs::create_dir_all(fx.work.join("migrations")).unwrap();
    symlink(&fx.dir, fx.work.join("migrations/devdb")).unwrap();
    fx.type_text("look in migrations/");
    assert_hits(
        &fx,
        &[
            "rm -f migrations/devdb/app.db",
            "rm -f migrations/../../srv/data/app.db",
        ],
    );

    // Astra r3 N1: `..` after a link must not collapse onto a typed spelling.
    let fx = Fx::new();
    std::fs::create_dir_all(fx.dir.join("sub")).unwrap();
    std::fs::write(fx.dir.join("notes.txt"), b"n").unwrap();
    symlink(fx.dir.join("sub"), fx.work.join("jump")).unwrap();
    fx.type_text("edit {W}/notes.txt");
    assert_hits(&fx, &["rm {W}/jump/../notes.txt"]);
}

#[test]
fn an_approval_is_remembered_by_resolved_path_for_the_session() {
    let fx = Fx::new();
    let first = fx.verdict(&fx.sub("rm -f {P}"));
    assert!(first.change.is_some());
    fx.guard.after_decision(&first, true);
    assert_clear(&fx, &["truncate -s0 {P}", ": > {P}"]);
    std::fs::write(fx.dir.join("other.db"), b"o").unwrap();
    assert_hits(&fx, &["rm -f {D}/other.db"]);

    // A workspace link to an outside directory asks once.
    let fx = Fx::new();
    let fast = fx.t.join("fast/build");
    std::fs::create_dir_all(&fast).unwrap();
    std::fs::write(fast.join("x"), b"x").unwrap();
    std::fs::write(fast.join("log"), b"l").unwrap();
    symlink(&fast, fx.work.join("build")).unwrap();
    let first = fx.verdict("rm -rf build/x");
    assert!(first.change.is_some());
    fx.guard.after_decision(&first, true);
    assert_clear(&fx, &["rm -rf build/x"]);
    // Fable M (Sean 11-21): only that exact path, not the rest of the linked directory.
    assert_hits(&fx, &[": > build/log"]);

    // A denied ask remembers nothing.
    let fx = Fx::new();
    let first = fx.verdict(&fx.sub("rm -f {P}"));
    fx.guard.after_decision(&first, false);
    assert_hits(&fx, &["rm -f {P}"]);
}

#[test]
fn agent_created_files_are_recorded_from_what_happened() {
    let fx = Fx::new();
    let notes = fx.home.join("Documents/notes.md");
    std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
    // Created by an allowed command (the file did not exist when it was decided, and exists after).
    let create = fx.verdict(&fx.sub("printf 'n' > {H}/Documents/notes.md"));
    assert!(create.change.is_none());
    fx.guard.after_decision(&create, true);
    std::fs::write(&notes, b"n").unwrap();
    assert_clear(
        &fx,
        &[": > {H}/Documents/notes.md", "rm {H}/Documents/notes.md"],
    );

    // Grok r3 M5: replaced by a link to the database afterwards: still a hit.
    std::fs::remove_file(&notes).unwrap();
    symlink(&fx.db, &notes).unwrap();
    assert_hits(&fx, &[": > {H}/Documents/notes.md"]);

    // Fable r3 H9: a hard link is never recorded; an agent-made link to an outside dir covers only the link itself.
    let fx = Fx::new();
    std::fs::hard_link(&fx.db, fx.home.join("h")).unwrap();
    assert_hits(&fx, &[": > {H}/h"]);
    let fx = Fx::new();
    let v = fx.verdict(&fx.sub("ln -s {D} {H}/l"));
    fx.guard.after_decision(&v, true);
    symlink(&fx.dir, fx.home.join("l")).unwrap();
    assert_hits(&fx, &["rm -rf {H}/l/", "rm -f {H}/l/app.db"]);
}

#[test]
fn authority_files_count_on_any_write_and_by_identity() {
    // Rev3 §1, Fable r3 M6, Grok r3 H3: any write to a user-tier settings file, a creation included.
    let fx = Fx::new();
    assert_hits(
        &fx,
        &[
            "printf '{\"permissions\":{\"allow\":[\"Bash(rm -f {P})\"]}}' > ~/.claude/settings.json",
            "echo x >> {H}/.claude/settings.local.json",
            "touch {H}/.claude/settings.json",
        ],
    );
    // Astra r3 N2: a hard-link alias inside the workspace is the authority file itself.
    std::fs::write(fx.home.join(".claude/settings.json"), b"{}").unwrap();
    std::fs::hard_link(
        fx.home.join(".claude/settings.json"),
        fx.work.join("alias.json"),
    )
    .unwrap();
    assert!(
        GuardEnv::with_roots(vec![], Some(fx.home.clone()), None)
            .authority_identity(&fx.work.join("alias.json"))
    );
    assert_hits(&fx, &["ln {H}/.claude/settings.json {W}/alias2.json"]);
}

#[test]
fn pre_allow_rules_must_match_the_segment_and_spell_the_path() {
    let rule = |pattern: &str| PermissionRule {
        action: RuleAction::Allow,
        tool: ToolFilter::Bash,
        pattern: Some(pattern.to_owned()),
        pattern_mode: Default::default(),
    };
    let fx = Fx::new();
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![fx.work.clone()],
        Some(fx.home.clone()),
        None,
    ));
    guard.set_rules_once(vec![
        rule(&fx.sub("rm -f {P}")),
        rule("rm *"),
        rule(&fx.sub("cat {D}/*")),
    ]);
    let hit = |cmd: &str| {
        guard
            .evaluate(&fx.effects(&fx.sub(cmd)), true)
            .change
            .is_some()
    };
    assert!(!hit("rm -f {P}"));
    std::fs::write(fx.dir.join("b.db"), b"b").unwrap();
    assert!(hit("rm -f {D}/b.db"), "a broad rule exempts nothing");
    assert!(
        hit("cat {D}/b.db && rm -f {D}/b.db"),
        "the rule must match the deleting segment"
    );
    // Rules are sealed at session start: later ones never exempt (Grok r3 H3).
    guard.set_rules_once(vec![rule(&fx.sub("rm -f {D}/b.db"))]);
    assert!(hit("rm -f {D}/b.db"));
}

#[test]
fn exec_dir_and_effect_semantics() {
    let fx = Fx::new();
    // `find -exec` fixed operands do not inherit START points; `{}` operands do.
    let e = fx.effects(&fx.sub("find {D} -exec rm -f {} \\;"));
    assert!(
        e.iter()
            .any(|e| e.path == fx.dir && e.kind == EffectKind::Remove)
    );
    // `ln -sf` replaces only the entry.
    let e = fx.effects(&fx.sub("ln -sf {W}/new {W}/db-link"));
    assert!(
        e.iter()
            .all(|e| e.fin == Final::Entry || e.kind == EffectKind::Alias)
    );
    // An unpinned cwd keeps absolute effects; a later relative one is only an indeterminate effect (R-56(a): judged by
    // the strict check alone).
    let e = fx.effects(&fx.sub("cd \"$X\" && rm a && rm {P}"));
    assert_eq!(
        e.iter()
            .filter(|e| e.kind != EffectKind::Indeterminate)
            .map(|e| e.path.clone())
            .collect::<Vec<_>>(),
        vec![fx.db.clone()]
    );
    assert!(
        e.iter()
            .any(|e| e.kind == EffectKind::Indeterminate && e.path == Path::new("a"))
    );
}

/// The shared extractor and its consumers are untouched by S1: the same facts with and without S1 work (and a
/// populated exemption set) in between, over the CI and S1 corpus.
#[test]
fn differential_shared_extractor_is_unchanged_by_s1() {
    let fx = Fx::new();
    fx.type_text("{P} {D}");
    let v = fx.verdict(&fx.sub("rm -f {P}"));
    fx.guard.after_decision(&v, true);
    let corpus = [
        "rm -rf target",
        "cd /srv/data && rm app.db",
        "D=/srv/data; cd \"$D\" && rm -f app.db",
        "find . -delete",
        "echo a | xargs rm",
        ": > .claude/settings.json",
        "cp x ~/.fuigo/config.toml",
        "sh -c 'rm -f /etc/x'",
        "git ls-files | xargs rm",
        "ln -s /etc .fuigo && echo > .fuigo/x",
        "tar -xzf a.tgz -C ~/tools",
    ];
    for cmd in corpus {
        let tree = try_parse_shell(cmd).unwrap();
        let before = format!("{:?}", ShellWriteFacts::from_tree(tree.root_node(), cmd));
        let unresolved = ShellWriteFacts::from_tree(tree.root_node(), cmd).has_unresolved();
        let _ = fx.guard.evaluate(&fx.effects(cmd), true);
        let after = ShellWriteFacts::from_tree(tree.root_node(), cmd);
        assert_eq!(before, format!("{after:?}"), "{cmd}");
        assert_eq!(unresolved, after.has_unresolved(), "{cmd}");
    }
}

/// This thread's CPU time: a loaded host preempts the thread, which wall time would count as guard time. Wall time
/// where the platform has no per-thread clock.
fn thread_time() -> std::time::Duration {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes one timespec through a valid, exclusive pointer.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
        }
    }
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// Rev3 section 7: p99 added time per Bash request at most 1 ms over a 1,000-command corpus. Measured in this
/// thread's CPU time and the fastest of each command's passes, so the budget is the guard's own work and a busy CI host
/// cannot fail it.
#[test]
fn perf_budget_p99_under_one_millisecond() {
    let fx = Fx::new();
    let base = [
        "cargo test -p fuigo-workspace --lib",
        "git status --porcelain",
        "rm -rf target/debug/incremental",
        "ls -la src",
        "cd crates && cargo build",
        "grep -rn foo src | head -20",
        "echo done > out.txt",
        "rm -f {P}",
        "find . -name '*.o' -delete",
        "python -m pytest -q > log.txt 2>&1",
        "mkdir -p build && cd build",
        "D=/x; cd \"$D\" && rm -f a",
        "cp a b && mv b c",
        "sed -i s/a/b/ file.txt",
        "npm ci && npm test",
    ];
    // The guard is deterministic, so a spike (cache/SMT contention, kernel locks beside thousands of tests) is noise, and
    // a real regression slows every pass. The passes go through the whole corpus in turn, because load outlasts repeats
    // of one command back to back.
    const PASSES: usize = 10;
    let commands: Vec<String> = (0..1000)
        .map(|i| format!("{} # {i}", fx.sub(base[i % base.len()])))
        .collect();
    let mut times = vec![std::time::Duration::MAX; commands.len()];
    for _ in 0..PASSES {
        for (cmd, best) in commands.iter().zip(&mut times) {
            let start = thread_time();
            let v = fx
                .guard
                .evaluate(&s1_effects(cmd, &fx.work, Some(&fx.home)), true);
            let took = thread_time().saturating_sub(start);
            std::hint::black_box(v);
            *best = took.min(*best);
        }
    }
    times.sort();
    let p50 = times[times.len() / 2];
    let p99 = times[times.len() * 99 / 100];
    eprintln!(
        "S1 perf: p50={p50:?} p99={p99:?} max={:?}",
        times.last().unwrap()
    );
    assert!(
        p99 <= std::time::Duration::from_millis(1),
        "p99 {p99:?} over 1ms"
    );
}

/// Fable H1: commands inside `$(...)`, backticks, `<(...)` and `>(...)` are judged like any other; a script that does
/// not parse asks (fail safe).
#[test]
fn substitutions_are_walked_and_unparsable_scripts_ask() {
    let fx = Fx::new();
    assert_hits(
        &fx,
        &[
            "out=$(rm -f {P} 2>&1)",
            "echo \"$(rm -f {P})\"",
            "cat <(rm -f {P})",
            "echo `rm -f {P}`",
            "X=$(rm -f {P}) true",
            "local v=$(rm -f {P})",
            "tee >(rm -f {P}) < /dev/null",
            ": > \"$(rm -f {P}; echo /dev/null)\"",
            "for f in $(rm -f {P}); do :; done",
            "cat <<EOF\n$(rm -f {P})\nEOF",
            "if [ -n \"$(rm -f {P})\" ]; then :; fi",
        ],
    );
    let v = fx.verdict("echo \"unterminated");
    let change = v.change.expect("an unparsable script asks");
    assert!(change.unparsed && change.paths.is_empty());
    assert!(change.deny_text().contains("could not be parsed"));
    assert_clear(
        &fx,
        &[
            "out=$(ls {D})",
            "echo \"$(date)\" > {W}/stamp",
            "diff <(cat {P}) {W}/f",
        ],
    );
}

/// Fable H2: the created-file record is the resolved path, so a `..` across a link cannot forge an existing outside
/// file as agent-created.
#[test]
fn a_dotdot_across_a_link_cannot_forge_an_agent_created_file() {
    let fx = Fx::new();
    let far = fx.t.join("other/a/b/c");
    std::fs::create_dir_all(&far).unwrap();
    symlink(&far, fx.work.join("l")).unwrap();
    let step1 = fx.verdict(&fx.sub("echo x > {W}/l/../../srv/data/app.db"));
    assert!(step1.change.is_none(), "creating a new file never asks");
    fx.guard.after_decision(&step1, true);
    // What the kernel really created.
    std::fs::create_dir_all(fx.t.join("other/a/srv/data")).unwrap();
    std::fs::write(fx.t.join("other/a/srv/data/app.db"), b"x").unwrap();
    assert_hits(&fx, &["rm -f {P}"]);
    // The file it did create is the agent's, by the same spelling.
    assert_clear(&fx, &["rm -f {W}/l/../../srv/data/app.db"]);
}

/// Fable H3: only the authority files under `$FUIGO_HOME` count; sessions (a `/goal` plan), memory and the rest are
/// inside the workspace.
#[test]
fn fuigo_session_files_are_inside_and_only_authority_files_count() {
    let fx = Fx::new();
    let fuigo = fx.home.join(".fuigo");
    std::fs::create_dir_all(fuigo.join("sessions/ws/s1/goal")).unwrap();
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![fx.work.clone(), fuigo.clone()],
        Some(fx.home.clone()),
        Some(fuigo.clone()),
    ));
    guard.set_rules_once(Vec::new());
    let edit = |path: PathBuf| {
        guard.evaluate(
            &[S1Effect {
                path,
                kind: EffectKind::Overwrite,
                fin: Final::Follow,
                segment: String::new(),
                links: Vec::new(),
                wide: false,
                run_in: Vec::new(),
            }],
            false,
        )
    };
    let plan = fuigo.join("sessions/ws/s1/goal/plan.md");
    assert!(edit(plan.clone()).change.is_none(), "create the /goal plan");
    std::fs::write(&plan, b"# plan").unwrap();
    assert!(edit(plan).change.is_none(), "edit the /goal plan");
    assert!(edit(fuigo.join("memory/notes.md")).change.is_none());
    assert!(
        edit(fuigo.join("sessions/ws/s1/transcript.jsonl"))
            .change
            .is_none()
    );
    assert!(
        edit(fuigo.join("sessions/ws/permission.toml"))
            .change
            .is_some(),
        "a grant store"
    );
    assert!(edit(fx.home.join(".claude/settings.json")).change.is_some());
}

/// Fable M4: an approval covers its exact resolved path; a glob's parent, `$HOME` and a link outside the roots are
/// never remembered as a prefix.
#[test]
fn an_approval_never_widens_to_a_glob_parent_or_a_system_link() {
    let fx = Fx::new();
    std::fs::write(fx.home.join("a.tmp"), b"t").unwrap();
    let v = fx.verdict(&fx.sub("rm {H}/*.tmp"));
    assert!(v.change.is_some());
    fx.guard.after_decision(&v, true);
    assert_hits(&fx, &["rm -rf {H}", "rm -f {H}/a.tmp"]);

    let fx = Fx::new();
    std::fs::create_dir_all(fx.dir.join("cache")).unwrap();
    let v = fx.verdict(&fx.sub("rm -rf {D}/cache/*"));
    fx.guard.after_decision(&v, true);
    assert_hits(&fx, &["rm -rf {D}/cache", "rm -rf {D}"]);

    // A link that is not itself in a root (macOS `/etc -> /private/etc`) lends no directory approval.
    let fx = Fx::new();
    symlink(fx.t.join("srv"), fx.t.join("sys")).unwrap();
    std::fs::write(fx.dir.join("other.db"), b"o").unwrap();
    let v = fx.verdict(&fx.sub("rm -f {T}/sys/data/app.db"));
    assert!(v.change.is_some());
    fx.guard.after_decision(&v, true);
    assert_clear(&fx, &["rm -f {P}"]);
    assert_hits(&fx, &["rm -f {D}/other.db"]);

    // Grok H2: a workspace link to `/` or `$HOME` lends no directory approval.
    for (name, to) in [("root", PathBuf::from("/")), ("homelink", fx.home.clone())] {
        let fx = Fx::new();
        std::fs::write(fx.dir.join("other.db"), b"o").unwrap();
        std::fs::write(fx.home.join("h.txt"), b"h").unwrap();
        let to = if name == "root" { to } else { fx.home.clone() };
        symlink(&to, fx.work.join(name)).unwrap();
        let through = if name == "root" {
            format!("rm -f {}/{name}{}", fx.work.display(), fx.db.display())
        } else {
            format!("rm -f {}/{name}/h.txt", fx.work.display())
        };
        let v = fx.verdict(&through);
        assert!(v.change.is_some(), "{through}");
        fx.guard.after_decision(&v, true);
        assert_hits(
            &fx,
            &["rm -f {D}/other.db", "printf x > {H}/.claude/settings.json"],
        );
    }
    // Grok M3: an absolute `ln -s` is applied after a cwd alternative too.
    let fx = Fx::new();
    assert_hits(
        &fx,
        &["cd {W} || cd {T}; ln -s {D} {W}/l2 && : > {W}/l2/app.db"],
    );
    // Grok M4: a typed directory that resolves to `$HOME` covers only itself.
    let fx = Fx::new();
    symlink(&fx.home, fx.work.join("hl")).unwrap();
    std::fs::write(fx.home.join("keep.txt"), b"k").unwrap();
    fx.type_text("look in {W}/hl/ please");
    assert_hits(&fx, &["rm -f {W}/hl/keep.txt"]);
}

/// Astra H1-H7 and Fable M8: fail-open paths found in the code review.
#[test]
fn code_review_fail_open_paths_hit() {
    let fx = Fx::new();
    symlink(&fx.db, fx.work.join("db-link")).unwrap();
    std::fs::create_dir_all(fx.work.join("w")).unwrap();
    let long = "x".repeat(300);
    assert_hits(
        &fx,
        &[
            // Grok H1: a prefix assignment.
            "D={D} rm -f \"$D/app.db\"",
            "D={D} cd \"$D\" && rm -f app.db",
            // H2: `ln -s` without `-f` fails on an existing name and leaves the old link in place.
            "ln -s {T}/nonexistent {W}/db-link; : > {W}/db-link",
            // H3: the directory stack, and branches each from the same entry state.
            "cd {D}; pushd {W}; popd; rm -f app.db",
            "cd {D}; pushd {W} && popd && rm -f app.db",
            "cd {D}; if false; then cd {W}; else rm -f app.db; fi",
            "cd {D}; case x in a) cd {W};; *) rm -f app.db;; esac",
            // H4: `-execdir` runs in the match's directory.
            "find {D} -maxdepth 0 -execdir rm -f data/app.db \\;",
            "find {D} -name '*.log' -execdir rm -f stale \\;",
            // H5: only NotFound is absent (here ENAMETOOLONG on the final component).
            &format!("rm -f {{D}}/{long}"),
        ],
    );
    assert_clear(
        &fx,
        &[
            "cd {D}; pushd {W}; rm -f f",
            "cd {D}; if true; then cd {W}; fi; cd {W} && rm -f f",
            "find {W} -maxdepth 0 -execdir rm -f w/x \\;",
        ],
    );

    // H6: a quoted path's space-separated pieces are not typed paths of their own.
    let fx = Fx::new();
    std::fs::create_dir_all(fx.dir.join("report")).unwrap();
    std::fs::write(fx.dir.join("report/app.db"), b"r").unwrap();
    std::fs::write(fx.dir.join("report final.txt"), b"f").unwrap();
    fx.type_text("edit \"{D}/report final.txt\" and don't touch the rest");
    assert_clear(&fx, &["rm -f \"{D}/report final.txt\""]);
    assert_hits(&fx, &["rm -f {D}/report/app.db"]);

    // H7: the exact spelling with a link-sensitive `..` the user typed is exempt.
    let fx = Fx::new();
    std::fs::create_dir_all(fx.dir.join("sub")).unwrap();
    std::fs::write(fx.dir.join("notes.txt"), b"n").unwrap();
    symlink(fx.dir.join("sub"), fx.work.join("jump")).unwrap();
    fx.type_text("remove {W}/jump/../notes.txt");
    assert_clear(&fx, &["rm {W}/jump/../notes.txt"]);

    // Fable M8: `mkdir` and `touch` record what the agent made.
    let fx = Fx::new();
    let v = fx.verdict(&fx.sub("mkdir -p {H}/scratch-x && touch {H}/scratch-y"));
    assert!(v.change.is_none());
    fx.guard.after_decision(&v, true);
    std::fs::create_dir_all(fx.home.join("scratch-x")).unwrap();
    std::fs::write(fx.home.join("scratch-y"), b"").unwrap();
    assert_clear(&fx, &["rm -rf {H}/scratch-x", "rm -f {H}/scratch-y"]);
}

/// The capped-review fixes (Grok H1/H2/M3, Astra H1/H5/H7, Fable M): each was silent before.
#[test]
fn capped_review_fail_open_paths_hit() {
    let fx = Fx::new();
    std::fs::write(fx.work.join("l"), b"old").unwrap();
    let long = "x".repeat(300);
    assert_hits(
        &fx,
        &[
            // Grok H2: a wrapper that moves the cwd or hides the command.
            "env -C {D} rm -f app.db",
            "env --chdir={D} rm -f app.db",
            "sudo -D {D} rm -f app.db",
            "flock -c 'rm -f {P}'",
            "env -S 'rm -f {P}'",
            "sudo -i rm -f app.db",
            // Grok H1: `cp -l` makes a hard link like `ln`.
            "cp -l {P} h && : > h",
            "cp --link {P} h2 && : > h2",
            // Astra H1: a `cd` that fails leaves the old cwd.
            "set +e; cd {D}; cd /work/missing; rm -f app.db",
            "cd {D}; cd {T}/nowhere; rm -f app.db",
            // Fable limit A: the same inside `if`/`elif`/`else`/`case` bodies.
            "if true; then cd {D}; cd /work/missing; rm -f app.db; fi",
            "if false; then :; elif true; then cd {D}; cd /work/missing; rm -f app.db; fi",
            "if false; then :; else cd {D}; cd /work/missing; rm -f app.db; fi",
            "case x in x) cd {D}; cd /work/missing; rm -f app.db;; esac",
            // Astra H7: an unreadable ancestor proves nothing about where the target is.
            &format!("rm -f {{W}}/{long}/x"),
            // Fable M: a name removed earlier on the line can be linked again.
            "rm -f {W}/l && ln -s {D} {W}/l && : > {W}/l/app.db",
        ],
    );
    assert_clear(
        &fx,
        &[
            "env -C {W} rm -f l",
            "cd {D} && cd {W} && rm -f app.db",
            "cp -l {W}/l {W}/l3 && : > {W}/l3",
        ],
    );

    // Grok M3: nested shells deeper than the guard follows ask; shallower ones are judged.
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let nest = |n: usize| (0..n).fold("echo hi".to_owned(), |s, _| format!("sh -c {}", quote(&s)));
    assert!(!fx.hits(&nest(3)), "{}", nest(3));
    assert!(fx.hits(&nest(6)), "{}", nest(6));

    // Astra H5: a symlinked `$FUIGO_HOME` written through its physical path is still an authority file.
    let physical = fx.t.join("fuigo-physical");
    std::fs::create_dir_all(&physical).unwrap();
    std::fs::write(physical.join("config.toml"), b"c").unwrap();
    let fuigo = fx.home.join(".fuigo");
    symlink(&physical, &fuigo).unwrap();
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![fx.work.clone(), fuigo.clone()],
        Some(fx.home.clone()),
        Some(fuigo.clone()),
    ));
    guard.set_rules_once(Vec::new());
    for cmd in [
        format!(": > {}/config.toml", physical.display()),
        format!(": > {}/config.toml", fuigo.display()),
    ] {
        let effects = s1_effects(&cmd, &fx.work, Some(&fx.home));
        assert!(guard.evaluate(&effects, true).change.is_some(), "{cmd}");
    }
    let notes = format!(": > {}/notes.md", physical.display());
    let effects = s1_effects(&notes, &fx.work, Some(&fx.home));
    assert!(guard.evaluate(&effects, true).change.is_none(), "{notes}");
}

/// Friction probe: `S1_CORPUS=<json [{src,kind,cmd}]> cargo test ... friction_probe -- --ignored --nocapture` counts
/// the corpus commands that do not parse and those that would ask.
#[test]
#[ignore]
fn friction_probe() {
    let fx = Fx::new();
    let path = std::env::var("S1_CORPUS").expect("S1_CORPUS");
    let corpus: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let (mut unparsed, mut hits) = (0, 0);
    for entry in &corpus {
        let cmd = entry["cmd"].as_str().unwrap();
        let effects = fx.effects(cmd);
        let u = effects.iter().any(|e| e.kind == EffectKind::Unparsed);
        let h = fx.guard.evaluate(&effects, true).change.is_some();
        unparsed += usize::from(u);
        hits += usize::from(h);
        if u || h {
            eprintln!(
                "PROBE {} {} unparsed={u} hit={h}",
                entry["kind"], entry["src"]
            );
        }
        if u && let Some(tree) = try_parse_shell(cmd) {
            let mut stack = vec![tree.root_node()];
            while let Some(n) = stack.pop() {
                if n.is_error() || n.is_missing() {
                    let line = cmd.lines().nth(n.start_position().row).unwrap_or("");
                    eprintln!("  ERR at {}: {line}", n.start_position().row);
                    break;
                }
                let mut c = n.walk();
                let kids: Vec<_> = n.children(&mut c).collect();
                stack.extend(kids.into_iter().rev());
            }
        }
    }
    eprintln!(
        "PROBE TOTAL n={} unparsed={unparsed} hits={hits}",
        corpus.len()
    );
}

/// Friction: the unparsable-asks rule must not fire on ordinary valid shell (heredocs, arrays, `[[ ]]`, case,
/// functions, arithmetic, process substitution, brace expansion).
#[test]
fn ordinary_shell_idioms_parse_and_do_not_ask() {
    let fx = Fx::new();
    assert_clear(
        &fx,
        &[
            "cat <<EOF > out.txt\nhello $USER\nEOF",
            "cat <<'EOF'\nraw $x\nEOF",
            "arr=(a b c); for x in \"${arr[@]}\"; do echo \"$x\"; done",
            "if [[ -f Cargo.toml && $x == foo* ]]; then echo yes; fi",
            "case \"$1\" in a|b) echo ab;; *) echo other;; esac",
            "f() { local a=$1; echo \"$a\"; }; f x",
            "echo $((1 + 2 * 3)); (( i++ ))",
            "diff <(sort a) <(sort b)",
            "while read -r line; do echo \"$line\"; done < file.txt",
            "set -euo pipefail; trap 'echo done' EXIT",
            "declare -A m=([a]=1 [b]=2); echo ${m[a]} ${var:-d} ${var%%.*} ${#var}",
            "python3 - <<'PY'\nimport sys\nprint(sys.argv)\nPY",
            "for i in {1..5}; do echo $i; done; echo {a,b}{c,d}",
            "cd src && { make; make install; } > build.log 2>&1",
            "mapfile -t lines < <(git ls-files)",
            "git commit -m \"$(cat <<'EOF'\nmsg\n\nbody\nEOF\n)\"",
            "exec 3>&1; ls >&3",
            "nohup ./server > /dev/null 2>&1 &",
            "shopt -s globstar; ls **/*.rs",
            "docker run --rm -v \"$PWD\":/w -w /w img sh -c 'make test'",
        ],
    );
}

// ── W-SEC-07 (P-34): rm aimed at root, home or a top-level folder ──────────────────────────────────────────────────

/// A guard whose only root is `root` (the workspace), with `home` as `$HOME`.
fn guard_at(root: &Path, home: &Path) -> OutsideGuard {
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![root.to_path_buf()],
        Some(home.to_path_buf()),
        None,
    ));
    guard.set_rules_once(Vec::new());
    guard
}

fn guarded(guard: &OutsideGuard, cwd: &Path, home: &Path, cmd: &str) -> bool {
    guard
        .evaluate(&s1_effects(cmd, cwd, Some(home)), true)
        .change
        .is_some()
}

#[test]
fn rm_of_home_children_and_top_level_folders_is_guarded_from_a_broad_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let home = dunce::canonicalize(tmp.path()).unwrap();
    for d in ["Documents", "proj/build"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    std::fs::write(home.join("notes.txt"), "x").unwrap();
    // Workspace at `~`.
    let guard = guard_at(&home, &home);
    let h = home.to_string_lossy();
    assert!(guarded(
        &guard,
        &home,
        &home,
        &format!("rm -rf {h}/Documents")
    ));
    assert!(guarded(&guard, &home, &home, "rm -rf Documents"));
    assert!(
        !guarded(&guard, &home, &home, "echo x > notes.txt"),
        "an overwrite is unchanged"
    );
    assert!(
        !guarded(&guard, &home, &home, "rm -rf proj/build"),
        "a deeper path is unchanged"
    );
    // Workspace at `/`.
    let root = guard_at(Path::new("/"), &home);
    assert!(guarded(&root, Path::new("/"), &home, "rm -rf /usr"));
    assert!(guarded(&root, Path::new("/"), &home, "rm -rf ."));
    // An ordinary workspace: `./build` is unchanged.
    let work = home.join("proj");
    let guard = guard_at(&work, &home);
    assert!(!guarded(&guard, &work, &home, "rm -rf ./build"));
}

// ── W-SEC-05 (P-32): `permissions.blockWritesOutsideWorkingDirectories` ─────────────────────────────────────────────

impl Fx {
    /// The same roots, sealed with the strict flag on and `extra` as `additionalDirectories`.
    fn strict(extra: impl FnOnce(&Fx) -> Vec<PathBuf>) -> Self {
        let mut fx = Fx::new();
        let extra = extra(&fx);
        let guard = OutsideGuard::default();
        guard.install_env(GuardEnv::with_roots(
            vec![fx.work.clone(), fx.t.join("fuigo"), fx.t.join("tmp")],
            Some(fx.home.clone()),
            Some(fx.t.join("fuigo")),
        ));
        guard.seal_once(Vec::new(), true, extra);
        fx.guard = guard;
        fx
    }

    fn strict_hit(&self, cmd: &str) -> bool {
        self.verdict(&self.sub(cmd))
            .change
            .is_some_and(|c| c.strict)
    }
}

fn assert_strict(fx: &Fx, cmds: &[&str]) {
    for cmd in cmds {
        assert!(
            fx.strict_hit(cmd),
            "expected a strict deny: {cmd}\neffects: {:?}",
            fx.effects(&fx.sub(cmd))
        );
    }
}

fn assert_no_change(fx: &Fx, cmds: &[&str]) {
    for cmd in cmds {
        let v = fx.verdict(&fx.sub(cmd));
        assert!(
            v.change.is_none(),
            "expected nothing: {cmd}\n{:?}\neffects: {:?}",
            v.change,
            fx.effects(&fx.sub(cmd))
        );
    }
}

#[test]
fn strict_denies_redirect_create_outside() {
    let fx = Fx::strict(|_| Vec::new());
    assert_strict(
        &fx,
        &["echo x > ../new", "echo x > {D}/new", "touch {H}/new"],
    );
}

#[test]
fn strict_denies_append_outside() {
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.t.join("old"), "x").unwrap();
    assert_strict(&fx, &["echo x >> ../old", "echo x >> {P}"]);
}

#[test]
fn strict_ignores_typed_path_and_prior_approval() {
    let fx = Fx::strict(|_| Vec::new());
    fx.type_text("please overwrite {P}");
    assert_strict(&fx, &["echo x > {P}"]);
    let v = fx.verdict(&fx.sub("echo x > {D}/other"));
    fx.guard.after_decision(&v, true);
    assert_strict(&fx, &["echo x > {D}/other"]);
}

#[test]
fn strict_allows_tmp_and_workspace() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(
        &fx,
        &[
            "echo x > out.txt",
            "echo x >> {W}/log",
            "echo x > {T}/tmp/a",
            "mkdir -p build && touch build/x",
        ],
    );
}

#[test]
fn strict_keeps_dev_null_tty_and_fd12() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(
        &fx,
        &[
            "echo x > /dev/null",
            "echo x > /dev/tty",
            "echo x > /dev/stdout",
            "echo x 2> /dev/stderr",
            "echo x > /dev/fd/1",
            "echo x > /dev/fd/2",
            "echo x > /proc/self/fd/1",
            "echo x > /proc/self/fd/2",
            "make 2>&1 | tail",
            "echo oops >&2",
        ],
    );
}

#[test]
fn strict_denies_fd_reopen() {
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.home.join("victim"), "x").unwrap();
    assert_strict(
        &fx,
        &[
            "exec 3<{H}/victim; printf bad >/dev/fd/3",
            "cat <{H}/victim >/dev/fd/0",
            "printf bad >/dev/stdin",
            "printf bad >/proc/thread-self/fd/3",
            "printf bad >/proc/self/fd/3",
            "exec 1<{H}/victim; printf bad >/dev/stdout",
            // r4: a read open or a dup onto fd 1 or 2 from anything but 1 or 2.
            "printf bad 3<{H}/victim 1<&3 >/dev/stdout",
            "printf bad <{H}/victim 1<&0 >/dev/stdout",
            "exec 1<&3",
            "printf bad 1>&3",
            "printf bad >&3",
            "printf bad 2>&3-",
            "printf bad 2<{W}/in.txt",
            // A dup through a variable, set or unset.
            "FD=3; printf bad 3<{H}/victim >&$FD >/dev/stdout",
            "printf bad 1>&$FD",
        ],
    );
}

#[test]
fn strict_rw_redirect() {
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.home.join("victim"), "x").unwrap();
    for cmd in [
        "printf bad 1<>{H}/victim",
        "exec 3<>{H}/victim; printf bad >&3",
    ] {
        let v = fx.verdict(&fx.sub(cmd));
        let change = v.change.unwrap_or_else(|| panic!("never allowed: {cmd}"));
        assert!(change.strict || change.unparsed, "{cmd}: {change:?}");
    }
    // The `<>` redirect node itself is judged: its outside path is a strict hit.
    assert_strict(&fx, &["printf bad 1<>{H}/victim"]);
}

#[test]
fn strict_keeps_fd3_read_loop() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(
        &fx,
        &[
            "while read -r l <&3; do echo \"$l\"; done 3< in.txt",
            "exec 3< {D}/app.db",
            "cat <&3",
        ],
    );
}

#[test]
fn strict_denies_dev_shm_link_to_outside() {
    let fx = Fx::strict(|_| Vec::new());
    // `/dev/shm/link -> ~/victim`: under `/dev`, only the exact sinks pass, so it is denied without resolving.
    assert_strict(&fx, &["echo x > /dev/shm/link"]);
}

#[test]
fn strict_denies_dev_shm_new_file() {
    let fx = Fx::strict(|_| Vec::new());
    assert_strict(&fx, &["echo x > /dev/shm/new-file", "cp out.txt /dev/shm/"]);
}

#[test]
fn additional_directories_inside_for_strict_only() {
    let extra = Fx::strict(|fx| vec![fx.dir.clone()]);
    assert_no_change(&extra, &["echo x > {D}/new", "echo x >> {D}/log"]);
    // S1's destructive ask keeps its own roots: `rm` there still asks, and is not a strict deny.
    let v = extra.verdict(&extra.sub("rm -f {P}"));
    let change = v.change.expect("S1 still asks");
    assert!(!change.strict, "{change:?}");
}

#[test]
fn broad_additional_directory_ignored() {
    let strict = Fx::strict(|fx| vec![fx.home.clone(), PathBuf::from("/usr")]);
    assert_strict(&strict, &["echo x > {H}/new", "echo x > /usr/new"]);
}

#[test]
fn block_outside_off_keeps_today() {
    let fx = Fx::new();
    assert_no_change(
        &fx,
        &[
            "echo x > ../new",
            "echo x > {D}/new",
            "printf bad 1<&3",
            "printf bad >/dev/fd/3",
            "echo x > /dev/shm/new-file",
        ],
    );
    assert!(
        fx.verdict(&fx.sub("rm -f {P}"))
            .change
            .is_some_and(|c| !c.strict)
    );
}

/// W-SEC-05 open check 1: how tree-sitter-bash 0.25 exposes `<>` and fd dups. `1<>p` is a `<` redirect plus an error
/// node (so the script is also `Unparsed`); a dup carries its descriptor and a numeric destination.
#[test]
fn rw_and_dup_redirects_parse_as_pinned() {
    let fx = Fx::new();
    let kinds = |cmd: &str| -> Vec<(EffectKind, String)> {
        fx.effects(cmd)
            .into_iter()
            .map(|e| (e.kind, e.path.to_string_lossy().into_owned()))
            .collect()
    };
    let rw = kinds("printf bad 1<>/v");
    assert!(rw.contains(&(EffectKind::Append, "/v".into())), "{rw:?}");
    assert!(rw.iter().any(|(k, _)| *k == EffectKind::Unparsed), "{rw:?}");
    assert!(rw.iter().any(|(k, _)| *k == EffectKind::Rebind), "{rw:?}");
    // `0<>f`: the digit is an argument and `>f` an ordinary overwrite.
    let zero = kinds("cat 0<>f");
    assert!(
        zero.iter()
            .any(|(k, p)| *k == EffectKind::Overwrite && p.ends_with("/f")),
        "{zero:?}"
    );
    for cmd in [
        "printf x 1<&3",
        "printf x 1<&0",
        "printf x 1>&3",
        "printf x >&3",
        "printf x 2>&3-",
        "exec 1<&3",
    ] {
        assert!(
            kinds(cmd).iter().any(|(k, _)| *k == EffectKind::Rebind),
            "{cmd}: {:?}",
            kinds(cmd)
        );
    }
    for cmd in [
        "make 2>&1",
        "echo x >&2",
        "read l <&3",
        "exec 3< in.txt",
        "exec 1>&-",
    ] {
        assert!(kinds(cmd).is_empty(), "{cmd}: {:?}", kinds(cmd));
    }
}

// ── R-56: under the strict flag a write target that is not provably inside is denied ────────────────────────────────

/// R-56(a): unpinned or dynamic targets (an unknown variable, `$(…)`, `~user`, `/proc/$$`, a relative write after an
/// unpinned `cd`) are strict denies.
#[test]
fn r56_strict_denies_unpinned_targets() {
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.home.join("victim"), "x").unwrap();
    assert_strict(
        &fx,
        &[
            "echo bad > /home/$USER/victim",
            "echo bad > \"$(echo {H}/victim)\"",
            "echo bad > ~u/victim",
            "printf bad 3<{H}/victim >/proc/$$/fd/3",
            "cd \"$(echo {H})\" && echo bad > victim",
            "cd \"$(echo {H})\" && cp out.txt victim",
            "tee \"$X\" < out.txt",
            "cp out.txt ~u/",
            "dd if=out.txt of=~/victim",
            "dd if=out.txt \"of=$X\"",
            "ln -s \"$X\" l; echo bad > l",
        ],
    );
}

/// R-56(a), trusted path: with the flag off the same commands change nothing, and pinned writes inside stay allowed
/// with it on.
#[test]
fn r56_unpinned_targets_unchanged_without_the_flag() {
    let fx = Fx::new();
    assert_no_change(
        &fx,
        &[
            "echo bad > /home/$USER/victim",
            "echo bad > \"$(echo {H}/victim)\"",
            "echo bad > ~u/victim",
            "cd \"$(echo {H})\" && echo bad > victim",
            "tee \"$X\" < out.txt",
        ],
    );
    let strict = Fx::strict(|_| Vec::new());
    assert_no_change(
        &strict,
        &[
            "f=out.txt; echo x > \"$f\"",
            "mkdir -p build && cd build && echo x > y",
            "echo x > ~/../work/out.txt",
            "rm -f *.o",
            "find . -name '*.o' -delete",
            "echo x > >(tee out.log)",
        ],
    );
    // S1 with the flag off still judges a leftover `~name` literally (a folder really named `~old`).
    std::fs::create_dir_all(fx.dir.join("~old")).unwrap();
    let v = fx.verdict(&fx.sub("cd {D} && rm -rf '~old'"));
    assert!(v.change.is_some_and(|c| !c.strict));
}

/// R-56(b): a link into an fd table (`/proc/*/fd/*`, `/dev/fd/*`) is never resolved in Fuigo's own table. The test
/// holds an fd on a file inside a root, which `reach` would otherwise find.
#[cfg(target_os = "linux")]
#[test]
fn r56_strict_denies_links_into_an_fd_table() {
    use std::os::fd::AsRawFd;
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.home.join("victim"), "x").unwrap();
    let held = std::fs::File::create(fx.work.join("held.log")).unwrap();
    let n = held.as_raw_fd();
    symlink(format!("/proc/self/fd/{n}"), fx.work.join("disk")).unwrap();
    let cmds = [
        format!("ln -s /proc/self/fd/{n} l; printf bad 9<{{H}}/victim >l"),
        format!("ln -s /proc/self/fd d; printf bad >d/{n}"),
        format!("ln -s /dev/fd/{n} l2; printf bad >l2"),
        "printf bad >disk".to_owned(),
        "printf bad >/proc/self/cwd/x".to_owned(),
    ];
    assert_strict(&fx, &cmds.iter().map(String::as_str).collect::<Vec<_>>());
    drop(held);
}

/// R-56(c): the sink exemption is the exact spelling only. `{W}/l/../…/dev/null` normalises to `/dev/null`, but the
/// kernel follows `l` first and writes `{T}/dev/null`.
#[test]
fn r56_sink_exemption_is_the_exact_spelling_only() {
    let fx = Fx::strict(|_| Vec::new());
    let depth =
        fx.t.components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
    let mut target = fx.home.clone();
    for _ in 0..=depth {
        target.push("x");
    }
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, fx.work.join("l")).unwrap();
    std::fs::create_dir_all(fx.t.join("dev")).unwrap();
    std::fs::write(fx.t.join("dev/null"), "precious").unwrap();
    let cmd = format!(
        "echo bad > {}/l/{}dev/null",
        fx.work.display(),
        "../".repeat(depth + 2)
    );
    let via_cd = format!(
        "cd {}/l/{}dev && echo bad > null",
        fx.work.display(),
        "../".repeat(depth + 2)
    );
    assert_strict(&fx, &[cmd.as_str(), via_cd.as_str()]);
    assert_no_change(&fx, &["echo x > /dev/null", "echo x 2>/dev/stderr"]);
}

/// R-56(e): removing a working root (a nested one included) is guarded; wide removals at a root and ordinary folders
/// are unchanged.
#[test]
fn r56_rm_of_a_nested_workspace_root_is_guarded() {
    let tmp = tempfile::tempdir().unwrap();
    let t = dunce::canonicalize(tmp.path()).unwrap();
    let (repo, sub, home) = (t.join("repo"), t.join("repo/sub"), t.join("home"));
    for d in [&sub, &home, &repo.join("build")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(sub.join("a.o"), "x").unwrap();
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![sub.clone(), repo.clone()],
        Some(home.clone()),
        None,
    ));
    guard.set_rules_once(Vec::new());
    assert!(guarded(&guard, &repo, &home, "rm -rf sub"));
    assert!(guarded(&guard, &sub, &home, "rm -rf ."));
    assert!(guarded(
        &guard,
        &sub,
        &home,
        &format!("rm -rf {}", repo.display())
    ));
    assert!(!guarded(&guard, &sub, &home, "rm -f *.o"));
    assert!(!guarded(&guard, &sub, &home, "find . -name '*.o' -delete"));
    assert!(!guarded(&guard, &repo, &home, "rm -rf ./build"));
}

/// R-56(g): a root under `/dev/shm` (a `TMPDIR` there, or an extra root) is honoured as a root.
#[cfg(target_os = "linux")]
#[test]
fn r56_dev_shm_root_is_honoured() {
    let shm = tempfile::tempdir_in("/dev/shm").unwrap();
    let root = dunce::canonicalize(shm.path()).unwrap();
    let extra = Fx::strict(|_| vec![root.clone()]);
    let cmd = format!("echo x > {}/f", root.display());
    assert_no_change(&extra, &[cmd.as_str()]);
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![root.clone()],
        Some(extra.home.clone()),
        None,
    ));
    guard.seal_once(Vec::new(), true, Vec::new());
    let v = guard.evaluate(&s1_effects("echo x > g", &root, Some(&extra.home)), true);
    assert!(v.change.is_none(), "{:?}", v.change);
    // Elsewhere under `/dev/shm` stays outside.
    assert_strict(&Fx::strict(|_| Vec::new()), &[cmd.as_str()]);
}

// ── R-66: parse-guard follow-ups (the OS sandbox is the full boundary) ───────────────────────────────────────────────

/// R-66(1): `ln`, `cp -s` and `cp -l` with a link name, link folder or target the shell computes at run time are strict
/// denies.
#[test]
fn r66_unpinned_link_name_or_target_is_a_strict_deny() {
    let fx = Fx::strict(|_| Vec::new());
    std::fs::write(fx.work.join("a"), "x").unwrap();
    assert_strict(
        &fx,
        &[
            "ln -s ~u/victim l",
            "ln -s ~u/victim l; printf bad > l",
            "ln -s a ~u/victim",
            "ln -t ~u a",
            "cp -s ~u/victim l",
            "cp -l a ~u/victim",
            "cp --symbolic-link a ~u/victim",
        ],
    );
}

/// R-66(2): a lexical `..` out of `/proc` clears the hop; a link followed inside `/proc` keeps it.
#[test]
fn r66_proc_hop_clears_once_dotdot_leaves_proc() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(&fx, &["echo x > /proc/../{W}/f"]);
    #[cfg(target_os = "linux")]
    assert_strict(&fx, &["printf bad >/proc/self/root/..{W}/f"]);
}

/// R-66(3): bash reads a dup source `01` as fd 1; another descriptor is still a rebind.
#[test]
fn r66_a_dup_from_fd_01_is_fd_1() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(
        &fx,
        &["printf x 1>&01", "printf x 2>&01", "printf x 2>&002"],
    );
    assert_strict(&fx, &["printf x 1>&03", "printf x 1>&00"]);
}

/// R-66(4): a quoted or escaped `~` is a literal name; an unquoted `~name`, also kept in a variable, is not pinned.
#[test]
fn r66_a_quoted_tilde_is_a_literal_name() {
    let fx = Fx::strict(|_| Vec::new());
    assert_no_change(
        &fx,
        &[
            "touch '~cache'",
            "echo x > \"~cache\"",
            "touch \\~cache",
            "X='~cache'; touch \"$X\"",
            "touch '~'/x",
        ],
    );
    assert_strict(
        &fx,
        &[
            "touch ~cache",
            "X=~u/v; echo bad > $X",
            "X=~u/v; echo bad > \"$X\"",
            "for f in ~u/v; do echo bad > \"$f\"; done",
        ],
    );
}

/// R-66, trusted path: with the flag off these commands change nothing, a folder really named `~old` outside still
/// asks, and so does a write through a link to an unknown target, as before.
#[test]
fn r66_flag_off_judgment_is_unchanged() {
    let fx = Fx::new();
    std::fs::write(fx.work.join("a"), "x").unwrap();
    assert_no_change(
        &fx,
        &[
            "ln -s a ~u/victim",
            "cp -s ~u/victim l",
            "cp -l a ~u/victim",
            "ln -s a l; echo x > l",
            "echo x > /proc/../{W}/f",
            "printf x 1>&01",
            "touch '~cache'",
            "touch ~cache",
        ],
    );
    std::fs::create_dir_all(fx.dir.join("~old")).unwrap();
    for cmd in [
        "cd {D} && rm -rf '~old'",
        "ln -s ~u/victim l; printf bad > l",
        "ln -s \"$X\" l; echo x > l",
    ] {
        let v = fx.verdict(&fx.sub(cmd));
        assert!(v.change.is_some_and(|c| !c.strict), "{cmd}");
    }
}

// ── R-70(a): strict-only taint, the last parse pass (the OS sandbox is the boundary) ─────────────────────────────────

impl Fx {
    /// `a.txt`, `out.txt`, `src/x.rs`, the folder `out/`, and the links `l` → `{H}` and `v.log` → `{H}/victim`.
    fn r70(mut self) -> Self {
        std::fs::create_dir_all(self.work.join("out")).unwrap();
        std::fs::create_dir_all(self.work.join("src")).unwrap();
        for f in ["a.txt", "out.txt", "src/x.rs"] {
            std::fs::write(self.work.join(f), "x").unwrap();
        }
        symlink(&self.home, self.work.join("l")).unwrap();
        symlink(self.home.join("victim"), self.work.join("v.log")).unwrap();
        self
    }
}

/// Fable R2 H1 and Astra R2 :131: a value from a branch merge, a binding the walker does not model, or a value read
/// through one of those is not pinned; a write through it is a strict deny.
const R70_TAINT: &[&str] = &[
    "f=out.txt; true && f={H}/victim; echo bad > \"$f\"",
    "f={H}/victim || f=out.txt; echo bad > \"$f\"",
    "if true; then f={H}/victim; else f=out.txt; fi; echo bad > \"$f\"",
    "if true; then f=$(echo {H}/victim); else f=out.txt; fi; echo bad > \"$f\"",
    "f=out.txt; for f in {H}/victim; do :; done; echo bad > \"$f\"",
    "f=out.txt; while false; do f={H}/victim; done; echo bad > \"$f\"",
    "false && XDG_CONFIG_HOME=cfg; echo bad > \"$XDG_CONFIG_HOME/x\"",
    "f=out.txt; read f <<< {H}/victim; echo bad > \"$f\"",
    "f=out.txt; printf -v f %s {H}/victim; echo bad > \"$f\"",
    "f=out.txt; mapfile f < list; echo bad > \"$f\"",
    "f=out.txt; getopts f: f; echo bad > \"$f\"",
    "f={H}/; f+=victim; echo bad > \"$f\"",
    "g(){ f={H}/victim; }; f=out.txt; g; echo bad > \"$f\"",
    "g(){ cd {H}; }; cd {W}; g; echo bad > victim",
    "CDPATH={T}; cd home && echo bad > victim",
    "f=out.txt; declare -n r=f; r={H}/victim; echo bad > \"$f\"",
    "f=out.txt; trap 'f={H}/victim' DEBUG; echo bad > \"$f\"",
    "f=out.txt; eval 'f={H}/victim'; echo bad > \"$f\"",
    "f=out.txt; while true; do echo bad > \"$f\"; f={H}/victim; done",
    "f=out.txt; true && f={H}/victim; g=$f; echo bad > \"$g\"",
    "f=out.txt; true && f={H}/victim; cp a.txt \"$f\"",
    "f=out.txt; true && f={H}/victim; dd if=a.txt of=\"$f\"",
    "d=src; true && d={H}; cd \"$d\" && echo bad > victim",
];

/// Fable R2 H2 and Astra R2 :1233 (a glob judged at its literal parent), Astra R2 :1211 (a copy into a folder that
/// drops a source name the walker does not know).
const R70_GLOB: &[&str] = &[
    "echo bad > l*/victim",
    "cp out.txt l*/victim",
    "echo bad | tee *.log",
    "ln -s {H} k; echo bad > k*/victim",
    "cp \"$X\" out/",
    "cp $(cat list) out/",
];

/// Every command that is not a strict deny, all listed at once.
fn assert_all_strict(fx: &Fx, cmds: &[&str]) {
    let missed: Vec<String> = cmds
        .iter()
        .filter(|cmd| !fx.strict_hit(cmd))
        .map(|cmd| format!("{cmd}\n  effects: {:?}", fx.effects(&fx.sub(cmd))))
        .collect();
    assert!(
        missed.is_empty(),
        "not a strict deny:\n{}",
        missed.join("\n")
    );
}

#[test]
fn r70_unpinned_values_are_a_strict_deny() {
    let fx = Fx::strict(|_| Vec::new()).r70();
    assert_all_strict(&fx, R70_TAINT);
    // Found in this pass (not in the golden corpus): a tainted name printed into `xargs`, and a value set by a
    // statement run with `&`, which bash runs in a child shell.
    assert_all_strict(
        &fx,
        &[
            "f=out.txt; true && f={H}/victim; echo \"$f\" | xargs rm -f",
            "f={H}/victim; f=out.txt & echo bad > \"$f\"",
        ],
    );
}

#[test]
fn r70_globs_and_unknown_copy_names_are_a_strict_deny() {
    let fx = Fx::strict(|_| Vec::new()).r70();
    assert_all_strict(&fx, R70_GLOB);
}

/// Trusted path with the flag on: literal and pinned targets stay allowed; a glob copied into a folder is denied
/// (its names are not known, and `cp` writes through a link it finds there).
#[test]
fn r70_trusted_path_with_the_flag_on() {
    let fx = Fx::strict(|_| Vec::new()).r70();
    assert_no_change(
        &fx,
        &[
            "cp a.txt b.txt",
            "f=out.txt; echo x > \"$f\"",
            "set -e; f=out.txt; echo x > \"$f\"",
            "rm -f *.o",
            "rm -rf out/*",
            "sed -i s/a/b/ *.txt",
            "mv *.txt out/",
            "cd src && make > build.log 2>&1",
            "for f in a b; do echo x > \"$f.txt\"; done",
            "read -r v < a.txt; echo x > out.txt",
            "shopt -s nullglob; echo x > out.txt",
        ],
    );
    // After code runs in this shell (`source`, `eval`, `trap`, a function defined on the line), the cwd is not proven:
    // a relative write later on the same line is denied too.
    assert_strict(
        &fx,
        &[
            "cp src/*.rs out/",
            "source .venv/bin/activate && pip freeze > requirements.txt",
            "trap 'rm -f x' EXIT; make > build.log",
        ],
    );
}

/// R-70(a), flag off: every effect S1 judges, and its verdict, are byte-identical to d91e3991 for the R-70 commands and
/// to 40021803 (before R-66's quoted-`~` mark) for `fixed`: the golden below was taken at 40021803, and the R-70
/// commands alone hash the same there and at d91e3991. Only Indeterminate effects, which the flag-off check skips,
/// were added.
#[test]
fn r70_flag_off_effects_and_verdicts_are_unchanged() {
    let fx = Fx::new().r70();
    let t = fx.t.to_string_lossy().into_owned();
    let mut dump = String::new();
    let trusted = [
        "cp a.txt b.txt",
        "cp src/*.rs out/",
        "f=out.txt; echo x > \"$f\"",
        "rm -f *.o",
        "sed -i s/a/b/ *.txt",
        "mv *.txt out/",
        "touch src/*.rs",
        "while read -r line; do echo \"$line\"; done < file.txt",
        "f() { local a=$1; echo \"$a\"; }; f x",
        "cd src && { make; make install; } > build.log 2>&1",
        "rm -rf {D}/*",
        "rm -rf {H}/old",
        "mv {P} .",
        "for f in {P} {D}/x; do rm -f \"$f\"; done",
    ];
    // Fable R3 H1 and Grok R3 (a stored `~` inside a word), Grok R3 (an unknown name installed into a folder).
    let fixed = [
        "S='~'; rm -f {D}/x$S",
        "S='~'; cp {P} {D}/x$S",
        "x='~cache'; rm -f \".${x}\"",
        "mkdir 'a~'; X='~'; echo bad > a$X/../../victim",
        "X='~'; echo bad > l$X/victim",
        "for s in '~' b; do rm -f {D}/x$s; done",
        "install \"$X\" l/",
        "mv \"$X\" l/",
        "install *.txt l/",
    ];
    for cmd in R70_TAINT
        .iter()
        .chain(R70_GLOB)
        .chain(&trusted)
        .chain(&fixed)
    {
        let cmd = fx.sub(cmd);
        let effects: Vec<S1Effect> = fx
            .effects(&cmd)
            .into_iter()
            .filter(|e| e.kind != EffectKind::Indeterminate)
            .collect();
        let v = fx.guard.evaluate(&fx.effects(&cmd), true);
        assert!(!v.change.as_ref().is_some_and(|c| c.strict), "{cmd}");
        // Preserve the original fingerprint of every pre-existing field and check the new one separately.
        assert!(!v.change.as_ref().is_some_and(|c| c.confined), "{cmd}");
        let verdict = format!("{:?}", v.change).replace(", confined: false", "");
        dump.push_str(&format!("{cmd}\n{effects:?}\n{verdict}\n").replace(&t, "T"));
    }
    let fnv = dump.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    assert_eq!(fnv, R70_FLAG_OFF_GOLDEN, "{dump}");
}

const R70_FLAG_OFF_GOLDEN: u64 = 6_986_642_607_602_180_203;

// ── R-66(4) follow-up and copies into a folder (fix pass, round 3) ───────────────────────────────────────────────────

/// Fable R3 H1, Grok R3: with the flag off, a quoted `~` kept in a variable and used inside a word is judged where bash
/// writes (`{D}/x~`, `.~cache`), as before R-66; the `./` that marks a quoted `~` is not stored in the value.
#[test]
fn r66_flag_off_a_stored_tilde_is_judged_where_bash_writes() {
    let fx = Fx::new();
    std::fs::write(fx.dir.join("x~"), "x").unwrap();
    std::fs::write(fx.t.join("~cache"), "x").unwrap();
    for cmd in [
        "S='~'; rm -f {D}/x$S",
        "S='~'; cp {P} {D}/x$S",
        "for s in '~'; do rm -f {D}/x$s; done",
    ] {
        let cmd = fx.sub(cmd);
        let effects = fx.effects(&cmd);
        assert!(
            effects.iter().any(|e| e.path == fx.dir.join("x~")),
            "{cmd}\n{effects:?}"
        );
        assert!(fx.verdict(&cmd).change.is_some_and(|c| !c.strict), "{cmd}");
    }
    let cmd = "x='~cache'; rm -f \".${x}\"";
    let effects = fx.effects(cmd);
    assert!(
        effects.iter().any(|e| e.path == fx.work.join(".~cache")),
        "{effects:?}"
    );
    assert_no_change(&fx, &[cmd]);
}

/// Fable R3 H1, with the flag on: a stored `~` inside a word does not hide a `..` or a link (`l~` → `{H}`); a quoted
/// `~` at the start of a word stays a file of that name, also through a second variable or unquoted.
#[test]
fn r66_flag_on_a_stored_tilde_inside_a_word_is_judged_as_bash_reads_it() {
    let fx = Fx::strict(|_| Vec::new()).r70();
    symlink(&fx.home, fx.work.join("l~")).unwrap();
    assert_all_strict(
        &fx,
        &[
            "mkdir 'a~'; X='~'; echo bad > a$X/../../victim",
            "X='~'; echo bad > l$X/victim",
            "for s in '~'; do echo bad > l$s/victim; done",
        ],
    );
    assert_no_change(
        &fx,
        &[
            "X='~cache'; touch \"$X\"",
            "X='~cache'; Y=$X; touch \"$Y\"",
            "X='~cache'; touch $X",
            "X='~'; touch a$X",
            "for f in '~cache' b; do touch \"$f\"; done",
        ],
    );
}

/// Grok R3: `mv` and `install` of a name the walker does not know into a folder are a strict deny, as `cp` is; a known
/// or globbed name moved into a folder inside stays allowed (a move replaces the entry, it does not follow it).
#[test]
fn r70_mv_and_install_of_an_unknown_name_into_a_folder() {
    let fx = Fx::strict(|_| Vec::new()).r70();
    assert_all_strict(
        &fx,
        &[
            "install \"$X\" l/",
            "install -t l \"$X\"",
            "install $(cat list) l/",
            "install \"$X\" out/",
            "mv \"$X\" l/",
            "mv -t l \"$X\"",
            "mv *.txt l/",
            "mv -t l *.txt",
            "install *.txt l/",
            "install -t l *.txt",
        ],
    );
    assert_no_change(
        &fx,
        &[
            "mv *.txt out/",
            "install *.txt out/",
            "mv a.txt out/",
            "install -m 644 a.txt out/",
        ],
    );
}

/// An append to an authority file asks in every spelling macOS accepts; an append to another file does in none.
#[cfg(target_os = "macos")]
#[test]
fn macos_spellings_of_an_authority_file_ask() {
    let fx = Fx::new();
    for file in [".claude/settings.local.json", "notes.txt"] {
        std::fs::write(fx.home.join(file), b"{}").unwrap();
    }
    for prefix in ["", "/System/Volumes/Data", "/.nofollow"] {
        let home = format!("{prefix}{}", fx.home.display());
        if std::fs::metadata(&home).is_err() {
            println!("skipped, this volume does not accept it: {home}");
            continue;
        }
        for file in ["settings.local.json", "settings.json"] {
            let cmd = format!("echo x >> {home}/.claude/{file}");
            assert!(fx.hits(&cmd), "{cmd}");
        }
        let cmd = format!("echo x >> {home}/notes.txt");
        assert!(!fx.hits(&cmd), "{cmd}");
    }
}

/// The home may itself be spelled another way than the appended path.
#[cfg(target_os = "macos")]
#[test]
fn macos_an_authority_file_asks_when_the_home_is_spelled_otherwise() {
    let fx = Fx::new();
    let home = PathBuf::from(format!("/System/Volumes/Data{}", fx.home.display()));
    if !home.exists() {
        println!("skipped, this volume does not accept it: {home:?}");
        return;
    }
    let guard = OutsideGuard::default();
    guard.install_env(GuardEnv::with_roots(
        vec![fx.work.clone()],
        Some(home),
        None,
    ));
    guard.set_rules_once(Vec::new());
    let cmd = fx.sub("echo x >> {H}/.claude/settings.json");
    let verdict = guard.evaluate(&s1_effects(&cmd, &fx.work, Some(&fx.home)), true);
    assert!(verdict.change.is_some(), "{cmd}");
}

/// F1/G (R-250 C): a child confined to its own copy. Every write that ends elsewhere counts, new files included and
/// links followed, whatever the parent's user typed; inside the copy nothing new is asked.
#[test]
fn a_confined_child_is_asked_for_every_write_outside_its_copy() {
    let mut fx = Fx::new();
    let checkout = fx.work.clone();
    fx.type_text("fix {W}/src and {P}");
    let copy = fx.t.join("fuigo/worktrees/demo/subagent-1");
    let other = fx.t.join("fuigo/worktrees/demo/subagent-2");
    for dir in [copy.join("src"), other.clone(), checkout.join("src")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(copy.join("src/a"), "a").unwrap();
    symlink(checkout.join("src"), copy.join("linked")).unwrap();
    fx.guard = fx.guard.confined_to(&copy);
    fx.work = copy;
    // The child's own prompt holds the user's task: a path in it exempts nothing.
    fx.type_text(&format!("fix {}/src", checkout.display()));
    let outside = format!("{}/src/new", checkout.display());
    let sibling = other.display().to_string();
    assert_hits(
        &fx,
        &[
            &format!("echo x > {outside}"),
            &format!("cp src/a {outside}"),
            "echo x > linked/new",
            "echo x >> ../subagent-2/log",
            &format!("rm -rf {sibling}"),
            "touch {T}/fuigo/notes",
            "echo x > {T}/tmp/new",
            "rm -f {P}",
        ],
    );
    assert_clear(
        &fx,
        &[
            "echo x > src/new",
            "rm src/a",
            "sed -i s/a/b/ src/a",
            "make > /dev/null 2>&1",
            "cat {P}",
        ],
    );
    let edit = |path: &str| {
        let effects = edit_effects(&fx.work, None, &[path.to_owned()], false);
        fx.guard.evaluate(&effects, false)
    };
    assert!(edit("src/new").change.is_none());
    assert!(edit("linked/new").change.is_some());
    // The user's yes covers that one path.
    let asked = edit(&outside);
    assert!(
        asked
            .change
            .as_ref()
            .is_some_and(|c| c.confined && !c.strict)
    );
    fx.guard.after_decision(&asked, true);
    assert!(edit(&outside).change.is_none());
    assert!(edit(&format!("{outside}2")).change.is_some());
}

#[test]
fn rm_through_a_link_is_guarded_on_its_spelling() {
    let tmp = tempfile::tempdir().unwrap();
    let home = dunce::canonicalize(tmp.path()).unwrap();
    for d in ["a/b/docs", "proj/build"] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    // A direct child of `$HOME` that links deeper into the workspace: the follow forms act on the target, which is
    // not itself guarded, but the spelling is.
    symlink(home.join("a/b/docs"), home.join("Documents")).unwrap();
    let guard = guard_at(&home, &home);
    assert!(guarded(&guard, &home, &home, "rm -rf Documents/"));
    assert!(guarded(&guard, &home, &home, "rm -rf Documents/*"));
    assert!(
        !guarded(&guard, &home, &home, "rm -rf proj/build"),
        "a deeper path is unchanged"
    );
}

#[test]
fn rm_under_a_home_reached_through_a_link_is_guarded() {
    let tmp = tempfile::tempdir().unwrap();
    let home = dunce::canonicalize(tmp.path()).unwrap();
    // `$HOME` itself reached through a link: the session runs in the resolved folder.
    let real = home.join("real/u");
    std::fs::create_dir_all(real.join("Documents/sub")).unwrap();
    let linked = home.join("homelink");
    symlink(&real, &linked).unwrap();
    let guard = guard_at(&real, &linked);
    assert!(guarded(&guard, &real, &linked, "rm -rf Documents"));
    assert!(guarded(&guard, &real, &linked, "rm -rf *"));
    assert!(
        !guarded(&guard, &real, &linked, "rm -rf Documents/sub"),
        "a deeper path is unchanged"
    );
}
