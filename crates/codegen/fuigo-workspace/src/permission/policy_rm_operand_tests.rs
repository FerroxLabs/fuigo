//! u50-perm witness: `Bash(rm …)` deny and ask rules also match each `rm` operand respelled relative to the cwd (`..`
//! collapsed, symlinks followed), through the same preflight the manager runs. Allow rules never
//! gain from the respelling.

use std::os::unix::fs::symlink;
use std::path::Path;

use crate::permission::gate_preflight::GatePreflight;
use crate::permission::policy::CompiledPolicy;
use crate::permission::rules::parse_permission_rule;
use crate::permission::types::{AccessKind, Decision, PermissionConfig, RuleAction};

fn policy(rules: &[(&str, RuleAction)]) -> CompiledPolicy {
    CompiledPolicy::new(PermissionConfig::new(
        rules
            .iter()
            .map(|(rule, action)| parse_permission_rule(rule, *action).expect("rule parses"))
            .collect(),
    ))
}

fn decide(policy: &CompiledPolicy, cmd: &str, cwd: &Path) -> Option<Decision> {
    // What the permission actor does off its thread before deciding.
    super::rm_operands::prefetch_tilde_users_blocking(policy, cmd);
    GatePreflight::evaluate(Some(policy), &AccessKind::Bash(cmd.to_owned()), cwd, false)
        .policy_decision()
}

#[test]
fn u50_perm_rm_deny_matches_normalised_operands() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(cwd.join("x")).unwrap();
    std::fs::write(cwd.join("secret"), "s").unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    let pwd_form = format!("rm {}/secret", cwd.display());
    for cmd in ["rm secret", "rm ./x/../secret", "rm ./secret", &pwd_form] {
        assert!(
            matches!(decide(&deny, cmd, &cwd), Some(Decision::Reject(_))),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
    let ask = policy(&[("Bash(rm secret*)", RuleAction::Ask)]);
    assert_eq!(decide(&ask, "rm ./x/../secret", &cwd), Some(Decision::Ask));
    // A different file is untouched.
    assert_eq!(decide(&deny, "rm ./x/../public", &cwd), None);
}

#[test]
fn u50_perm_rm_deny_matches_through_a_symlinked_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let real = root.join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("secret"), "s").unwrap();
    let link = root.join("link");
    symlink(&real, &link).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    // The session cwd is the link; the command names the file by its physical path, or through the link.
    for cmd in [
        format!("rm {}/secret", real.display()),
        format!("rm {}/../link/secret", real.display()),
        "rm ../real/secret".to_owned(),
    ] {
        assert!(
            matches!(decide(&deny, &cmd, &link), Some(Decision::Reject(_))),
            "{cmd}: {:?}",
            decide(&deny, &cmd, &link)
        );
    }
}

#[test]
fn u50_perm_rm_respelling_never_widens_an_allow() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(cwd.join("x")).unwrap();
    let allow = policy(&[("Bash(rm secret*)", RuleAction::Allow)]);
    assert_eq!(decide(&allow, "rm secret", &cwd), Some(Decision::Allow));
    // The respelled operand would match the allow; only the written text may earn it.
    assert_ne!(
        decide(&allow, "rm ./x/../secret", &cwd),
        Some(Decision::Allow)
    );
    assert_ne!(
        decide(&allow, "rm $PWD/secret", &cwd),
        Some(Decision::Allow)
    );
}

/// H1: an operand inside the cwd is respelled cwd-relative only, so an absolute-path deny does not catch a plain local
/// `rm`; an operand that resolves outside the cwd still gets its absolute spelling.
#[test]
fn u50_perm_rm_inside_cwd_is_not_caught_by_an_absolute_deny() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap().join("proj");
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let deny = policy(&[("Bash(rm -rf /*)", RuleAction::Deny)]);
    for cmd in [
        "rm -rf build",
        "rm -rf ./build",
        "rm -rf node_modules",
        "rm -rf ./x/../build",
    ] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
    assert!(matches!(
        decide(&deny, "rm -rf ../elsewhere", &cwd),
        Some(Decision::Reject(_))
    ));
}

/// H2: with several operands, the all-normalised form and each operand checked alone both reach the rules, however
/// many operands there are.
#[test]
fn u50_perm_rm_multiple_operands_are_each_checked() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(cwd.join("x")).unwrap();
    let single = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in [
        "rm keep ./x/../secret",
        "rm keep other ./secret",
        "rm keep secret",
    ] {
        assert!(
            matches!(decide(&single, cmd, &cwd), Some(Decision::Reject(_))),
            "{cmd}: {:?}",
            decide(&single, cmd, &cwd)
        );
    }
    let pair = policy(&[
        ("Bash(rm secret other)", RuleAction::Deny),
        ("Bash(rm *)", RuleAction::Allow),
    ]);
    assert!(matches!(
        decide(&pair, "rm ./secret ./other", &cwd),
        Some(Decision::Reject(_))
    ));
    assert_eq!(
        decide(&pair, "rm ./keep ./other", &cwd),
        Some(Decision::Allow)
    );
    let many = format!("rm {}", vec!["./f"; 300].join(" "));
    assert_eq!(decide(&single, &many, &cwd), None);
    // u50-rm2: past the old cap every operand is still checked.
    let many_respelled = format!("rm {} ./secret", vec!["./f"; 300].join(" "));
    assert!(matches!(
        decide(&single, &many_respelled, &cwd),
        Some(Decision::Reject(_))
    ));
    let many_raw = format!("rm secret {}", vec!["./f"; 300].join(" "));
    assert!(matches!(
        decide(&single, &many_raw, &cwd),
        Some(Decision::Reject(_))
    ));
}

/// Fable M1: `rm` unlinks a symlink operand itself, so a link out of the cwd is not respelled as its target; a trailing
/// `/` does follow it.
#[test]
fn u50_perm_rm_final_symlink_component_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(root.join("outside/nm")).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    symlink(root.join("outside/nm"), cwd.join("node_modules")).unwrap();
    let deny = policy(&[("Bash(rm -rf /*)", RuleAction::Deny)]);
    assert_eq!(decide(&deny, "rm -rf node_modules", &cwd), None);
    assert!(matches!(
        decide(&deny, "rm -rf node_modules/", &cwd),
        Some(Decision::Reject(_))
    ));
}

fn rejected(policy: &CompiledPolicy, cmd: &str, cwd: &Path) -> bool {
    matches!(decide(policy, cmd, cwd), Some(Decision::Reject(_)))
}

fn home() -> String {
    // The lane's test HOME is always set; a missing one is a broken environment, not a skip.
    std::env::var("HOME")
        .ok()
        .filter(|home| home.starts_with('/'))
        .expect("HOME is set to an absolute path")
}

/// u50-rm2 item 1: `~`, `~+`, `$HOME` and `$PWD` operands read as bash expands them, and a `~/…` rule matches the
/// home-relative spelling.
#[test]
fn u50_rm2_tilde_home_and_pwd_operands_expand() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let home = home();
    let local = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in ["rm ~+/secret", "rm $PWD/secret", "rm ${PWD}/secret"] {
        assert!(
            rejected(&local, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&local, cmd, &cwd)
        );
    }
    let absolute = policy(&[(&format!("Bash(rm {home}/notes*)"), RuleAction::Deny)]);
    for cmd in ["rm $HOME/notes", "rm ${HOME}/notes", "rm ~/notes"] {
        assert!(
            rejected(&absolute, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&absolute, cmd, &cwd)
        );
    }
    let tilde = policy(&[("Bash(rm ~/notes*)", RuleAction::Deny)]);
    for cmd in ["rm ~/notes", "rm $HOME/notes", &format!("rm {home}/notes")] {
        assert!(
            rejected(&tilde, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&tilde, cmd, &cwd)
        );
    }
}

/// u50-rm2 item 2: expansion follows the shell's own quoting, from the source words: `"$PWD/x"` and `""$PWD/x` expand,
/// `'$PWD'/x` is a literal name, and an already-decoded word is never decoded again (`"'secret'"`).
#[test]
fn u50_rm2_quoted_operands_follow_shell_quoting() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in [
        "rm \"$PWD/secret\"",
        "rm \"\"$PWD/secret",
        "rm \"${PWD}\"/secret",
    ] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
    for cmd in [
        "rm '$PWD/secret'",
        "rm '$PWD'/secret",
        "rm \"'secret'\"",
        "rm '~+/secret'",
    ] {
        assert!(
            !rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
}

/// u50-rm2 item 3: past 256 operands every operand is still checked, with no fail-closed ask on an ordinary one.
#[test]
fn u50_rm2_every_operand_is_checked_past_256() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(cwd.join("x")).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    let many = vec!["./f"; 300].join(" ");
    assert!(rejected(&deny, &format!("rm {many} ./x/../secret"), &cwd));
    assert!(rejected(&deny, &format!("rm -f {many} ./secret"), &cwd));
    assert_eq!(decide(&deny, &format!("rm {many}"), &cwd), None);
}

/// u50-rm2 item 3 (perf): 10,000 distinct operands finish fast, denied or not, under a mixed rule set.
#[test]
fn u50_rm2_ten_thousand_operands_finish_fast() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(cwd.join("x")).unwrap();
    let rules = policy(&[
        ("Bash(rm secret*)", RuleAction::Deny),
        ("Bash(rm -rf /*)", RuleAction::Deny),
        (
            &format!("Bash(rm {}/keep*)", cwd.display()),
            RuleAction::Deny,
        ),
        ("Bash(rm secret other)", RuleAction::Deny),
        ("Bash(rm *.lock)", RuleAction::Ask),
        ("Bash(git push*)", RuleAction::Deny),
        ("Bash(rm *)", RuleAction::Allow),
    ]);
    let operands: Vec<String> = (0..10_000)
        .map(|i| format!("./d{}/f{i}.txt", i % 50))
        .collect();
    let operands = operands.join(" ");
    // The same argv under a head the rm respelling never sees: what parsing and the other gates cost on this machine
    // right now, so the bound holds on a loaded host too.
    let started = std::time::Instant::now();
    let _ = decide(&rules, &format!("touch -f {operands}"), &cwd);
    let baseline = started.elapsed();
    let ordinary = format!("rm -rf {operands}");
    let started = std::time::Instant::now();
    assert_eq!(decide(&rules, &ordinary, &cwd), Some(Decision::Allow));
    let ordinary_time = started.elapsed();
    let started = std::time::Instant::now();
    assert!(rejected(&rules, &format!("{ordinary} ./x/../secret"), &cwd));
    let denied_time = started.elapsed();
    eprintln!(
        "u50-rm2 10k operands: baseline (touch) {baseline:?}, rm ordinary {ordinary_time:?}, rm denied {denied_time:?}"
    );
    let bound = baseline * 10 + std::time::Duration::from_secs(20);
    assert!(
        ordinary_time < bound && denied_time < bound,
        "baseline {baseline:?}, ordinary {ordinary_time:?}, denied {denied_time:?}"
    );
}

/// u50-rm2 item 4: an absolute deny on a path in the cwd matches its relative spelling; a rule total over a directory
/// holding the cwd (`/*`, `<parent>/*`) still does not catch a local `rm` (round-1 H1).
#[test]
fn u50_rm2_absolute_deny_matches_in_cwd_operands() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(cwd.join("x")).unwrap();
    let deny = policy(&[
        (
            &format!("Bash(rm {}/secret*)", cwd.display()),
            RuleAction::Deny,
        ),
        ("Bash(rm -rf /*)", RuleAction::Deny),
        (
            &format!("Bash(rm -rf {}/*)", root.display()),
            RuleAction::Deny,
        ),
    ]);
    for cmd in [
        "rm secret",
        "rm ./secret",
        "rm -f ./x/../secret",
        "rm secret.bak",
    ] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
    for cmd in [
        "rm -rf build",
        "rm -rf node_modules",
        "rm -rf ./build",
        "rm -r -f build",
        "rm public",
    ] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
}

/// u50-rm2 item 5: options are matched for what they are: `rm -f`/`rm --` read as plain `rm`, `-r`/`-R`/`-rf` clusters and
/// long options as one another, and an operand after `--` that starts with `-` stays an operand.
#[test]
fn u50_rm2_flag_aware_matching() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let plain = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in [
        "rm -f secret",
        "rm -- secret",
        "rm -i -f secret",
        "rm -f keep secret",
    ] {
        assert!(
            rejected(&plain, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&plain, cmd, &cwd)
        );
    }
    let dashed = policy(&[("Bash(rm -secret*)", RuleAction::Deny)]);
    assert!(rejected(&dashed, "rm -- -secret", &cwd));
    let recursive = policy(&[("Bash(rm -rf /*)", RuleAction::Deny)]);
    for cmd in [
        "rm -r -f ../elsewhere",
        "rm -fr ../elsewhere",
        "rm -R -f ../elsewhere",
        "rm --recursive --force ../elsewhere",
    ] {
        assert!(
            rejected(&recursive, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&recursive, cmd, &cwd)
        );
    }
    // New-friction witnesses: local trees under the same rule.
    for cmd in [
        "rm -r -f build",
        "rm -fr node_modules",
        "rm --recursive --force build",
    ] {
        assert_eq!(decide(&recursive, cmd, &cwd), None, "{cmd}");
    }
}

/// u50-rm2 item 6: on a case-insensitive volume an operand in another letter case names the same file, as read_file
/// resolves it (the on-disk spelling). Only such volumes can show it (the macOS default).
#[cfg(target_os = "macos")]
#[test]
fn u50_rm2_case_insensitive_volume_operand() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(cwd.join("secret"), "s").unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    assert!(
        rejected(&deny, "rm SECRET", &cwd),
        "{:?}",
        decide(&deny, "rm SECRET", &cwd)
    );
    assert!(rejected(&deny, "rm -f ./Secret", &cwd));
}

/// u50-rm2 item 6: the same for a symlink operand, which `rm` unlinks itself: its own name takes the on-disk case
/// (from the parent directory's entries) without the link being followed.
#[cfg(target_os = "macos")]
#[test]
fn u50_rm2_case_insensitive_symlink_operand() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(cwd.join("target"), "t").unwrap();
    symlink(cwd.join("target"), cwd.join("secret")).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    assert!(
        rejected(&deny, "rm SECRET", &cwd),
        "{:?}",
        decide(&deny, "rm SECRET", &cwd)
    );
    assert!(rejected(&deny, "rm -f ./Secret", &cwd));
}

/// u50-rm2 item 8: spellings mixed across operands reach a multi-operand rule.
#[test]
fn u50_rm2_cross_operand_spelling_combinations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(root.join("e/d")).unwrap();
    std::fs::create_dir_all(root.join("f/d")).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    symlink(root.join("e/d"), cwd.join("s")).unwrap();
    symlink(root.join("f/d"), cwd.join("t")).unwrap();
    let rule = format!("Bash(rm {}/e/secret other)", root.display());
    let deny = policy(&[(&rule, RuleAction::Deny)]);
    let cmd = "rm s/../secret t/../other";
    assert!(rejected(&deny, cmd, &cwd), "{:?}", decide(&deny, cmd, &cwd));
}

/// u50-rm2: no respelling (expanded, option-free, absolute in-cwd or combined) earns an allow.
#[test]
fn u50_rm2_respelling_never_widens_an_allow() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let allow = policy(&[
        ("Bash(rm secret*)", RuleAction::Allow),
        (
            &format!("Bash(rm {}/other*)", cwd.display()),
            RuleAction::Allow,
        ),
    ]);
    for cmd in [
        "rm -f secret",
        "rm -- secret",
        "rm $PWD/secret",
        "rm \"$PWD/secret\"",
        "rm ~+/secret",
        "rm other",
    ] {
        assert_ne!(decide(&allow, cmd, &cwd), Some(Decision::Allow), "{cmd}");
    }
}

/// Review H1: a rule whose words are split by multi-byte whitespace (NBSP, U+3000) is read without a panic, and still
/// denies what it names.
#[test]
fn u50_rm2_multibyte_whitespace_rule_does_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    for rule in [
        "Bash(rm\u{a0}secret*)".to_owned(),
        format!("Bash(rm\u{3000}{}/secret*)", cwd.display()),
        "Bash(rm -rf\u{2003}/x/*)".to_owned(),
    ] {
        let deny = policy(&[(&rule, RuleAction::Deny)]);
        let _ = decide(&deny, "rm secret ./other -f", &cwd);
    }
    // Round 2 L2: the deny still applies.
    for (rule, cmd) in [
        ("Bash(rm\u{a0}secret*)".to_owned(), "rm\u{a0}secret"),
        (
            format!("Bash(rm\u{3000}{}/secret*)", cwd.display()),
            &*format!("rm\u{3000}{}/secret", cwd.display()),
        ),
        ("Bash(rm -rf\u{2003}/x/*)".to_owned(), "rm -rf\u{2003}/x/y"),
    ] {
        let deny = policy(&[(&rule, RuleAction::Deny)]);
        assert!(
            rejected(&deny, cmd, &cwd),
            "{rule}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
}

/// Review H2: one operand with an option written after it (`rm ./secret -f`) is still respelled in place, so a rule
/// spelling the option last matches it, as on the base.
#[test]
fn u50_rm2_single_operand_with_trailing_option() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(cwd.join("secret"), "s").unwrap();
    let deny = policy(&[
        ("Bash(rm secret -f)", RuleAction::Deny),
        ("Bash(rm .env -rf)", RuleAction::Deny),
    ]);
    for cmd in ["rm ./secret -f", "rm ./x/../secret -f", "rm ./.env -rf"] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
}

/// Review M3: `/bin/rm` and `/usr/bin/rm` read as `rm` for a `Bash(rm …)` rule, by default run.
#[test]
fn u50_rm2_absolute_rm_binary_reads_as_rm() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in [
        "/bin/rm secret",
        "/usr/bin/rm ./secret",
        "/usr/bin/rm -f secret",
    ] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
    assert_eq!(decide(&deny, "/bin/rm public", &cwd), None);
}

/// Review L4: GNU long-option abbreviations count as the option (`--rec` is `-r`, `--f` is `-f`).
#[test]
fn u50_rm2_long_option_abbreviations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let recursive = policy(&[("Bash(rm -rf /*)", RuleAction::Deny)]);
    for cmd in [
        "rm --rec --forc ../elsewhere",
        "rm --r --f ../elsewhere",
        "rm --recursi -f ../elsewhere",
    ] {
        assert!(
            rejected(&recursive, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&recursive, cmd, &cwd)
        );
    }
    let force = policy(&[("Bash(rm -f secret*)", RuleAction::Deny)]);
    assert!(rejected(&force, "rm --fo secret", &cwd));
    // Not an abbreviation of either.
    assert_eq!(decide(&force, "rm --verbose secret", &cwd), None);
}

/// This thread's CPU time, so a loaded host (other tests preempting this one) does not count against a bound; wall time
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

/// Review B: 20,000 distinct symlinks of one 20,000-entry directory decide in linear time (each directory's names are
/// indexed once; a scan per operand was quadratic). Run alone the 20k decision takes well under a second; under a
/// parallel suite CPU time inflates, so the bound is the scaling: 4x the operands may cost at most 8x the CPU
/// (quadratic is 16x).
#[test]
fn u50_rm2_twenty_thousand_symlinks_decide_fast() {
    let cpu_for = |count: usize| {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        std::fs::write(cwd.join("target"), "t").unwrap();
        let names: Vec<String> = (0..count).map(|i| format!("l{i}")).collect();
        for name in &names {
            symlink(cwd.join("target"), cwd.join(name)).unwrap();
        }
        let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
        let cmd = format!("rm {}", names.join(" "));
        let (wall, cpu) = (std::time::Instant::now(), thread_time());
        assert_eq!(decide(&deny, &cmd, &cwd), None);
        let (wall, cpu) = (wall.elapsed(), thread_time() - cpu);
        eprintln!("u50-rm2 {count} symlinks: rm {cpu:?} CPU, {wall:?} wall");
        cpu
    };
    let small = cpu_for(5_000);
    let large = cpu_for(20_000);
    // Round 2 L4: only a per-thread CPU clock makes the bound load-proof; elsewhere the times are printed only.
    #[cfg(target_os = "linux")]
    assert!(
        large < small * 8 + std::time::Duration::from_millis(100),
        "5k {small:?}, 20k {large:?}"
    );
    #[cfg(not(target_os = "linux"))]
    let _ = (small, large);
}

/// Review C: the same text as a decoded literal and as an expandable source word are two operands, so the expanded one
/// is still respelled.
#[test]
fn u50_rm2_literal_and_source_spelling_are_not_one_operand() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(cwd.join("secret"), "s").unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    for cmd in [
        "rm '$PWD/secret' $PWD/secret",
        "rm $PWD/secret '$PWD/secret'",
    ] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
}

/// Review D: `<dir>/*` gives a direct child of `<dir>` its absolute spelling and `<dir>/**` any descendant; never for
/// `/`, so `Bash(rm -rf /*)` still leaves `rm -rf build` alone.
#[test]
fn u50_rm2_catch_all_rules_under_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(cwd.join("secret")).unwrap();
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let proj = cwd.display();
    // Round 2 M1: a catch-all over a tree that holds the cwd keeps the typed-absolute match only.
    let all_below = policy(&[(&format!("Bash(rm -rf {proj}/**)"), RuleAction::Deny)]);
    assert_eq!(decide(&all_below, "rm -rf build", &cwd), None);
    let tree = policy(&[(
        &format!("Bash(rm -rf {}/**)", root.display()),
        RuleAction::Deny,
    )]);
    assert_eq!(decide(&tree, "rm -rf node_modules", &cwd), None);
    assert!(rejected(
        &tree,
        &format!("rm -rf {proj}/node_modules"),
        &cwd
    ));
    let secret_below = policy(&[(&format!("Bash(rm -rf {proj}/secret/**)"), RuleAction::Deny)]);
    assert!(rejected(&secret_below, "rm -rf ./secret/x", &cwd));
    assert!(rejected(&secret_below, "rm -rf secret/x/y", &cwd));
    assert_eq!(decide(&secret_below, "rm -rf build/x", &cwd), None);
    let children = policy(&[(&format!("Bash(rm {proj}/secret/*)"), RuleAction::Deny)]);
    assert!(rejected(&children, "rm secret/x", &cwd));
    assert!(rejected(&children, "rm ./secret/../secret/y", &cwd));
    assert_eq!(decide(&children, "rm build/x", &cwd), None);
    let parent = policy(&[(
        &format!("Bash(rm -rf {}/*)", root.display()),
        RuleAction::Deny,
    )]);
    assert_eq!(
        decide(&parent, "rm -rf .", &cwd),
        None,
        "the parent holds the cwd: typed-absolute only"
    );
    assert_eq!(
        decide(&parent, "rm -rf build", &cwd),
        None,
        "a grandchild is not"
    );
    let root_rule = policy(&[
        ("Bash(rm -rf /*)", RuleAction::Deny),
        ("Bash(rm -rf /**)", RuleAction::Deny),
    ]);
    for cmd in ["rm -rf build", "rm -rf node_modules", "rm -rf ./build"] {
        assert_eq!(decide(&root_rule, cmd, &cwd), None, "{cmd}");
    }
}

/// Round 2 H1: a wildcard-free rule still matches an out-of-cwd (or respelled) operand by prefix, as before the word
/// boundary: only an in-cwd operand's absolute spelling stops at a word end.
#[test]
fn u50_rm2_wildcard_free_rules_keep_the_prefix_match() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let up = "../".repeat(cwd.components().count());
    let root = policy(&[("Bash(rm -rf /)", RuleAction::Deny)]);
    assert!(rejected(&root, &format!("rm -rf {up}etc"), &cwd));
    // `/usr`, not `/etc`: on macOS `/etc` is itself a link, so `link/ssl` resolves below `/private/etc`.
    symlink("/usr", cwd.join("link")).unwrap();
    let usr = policy(&[("Bash(rm -rf /usr)", RuleAction::Deny)]);
    assert!(rejected(&usr, "rm -rf link/ssl", &cwd));
    assert!(rejected(&usr, &format!("rm -rf {up}usr/ssl"), &cwd));
    let secret = policy(&[("Bash(rm secret)", RuleAction::Deny)]);
    assert!(rejected(&secret, "rm ./secrets.txt", &cwd));
}

/// Review E: a respelled form meets a pattern without a trailing wildcard only at a word boundary.
#[test]
fn u50_rm2_respelled_prefix_ends_at_a_word_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let rule = format!("Bash(rm {}/secret)", cwd.display());
    let deny = policy(&[(&rule, RuleAction::Deny)]);
    assert!(rejected(&deny, "rm secret", &cwd));
    assert!(rejected(&deny, "rm -f ./secret", &cwd));
    for cmd in ["rm secretary", "rm secret.bak", "rm ./secret.bak"] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
    // Round 3 #6: a path boundary ends the word too, as the prefix test on the typed absolute path does.
    std::fs::create_dir_all(cwd.join("secret")).unwrap();
    for cmd in [
        "rm ./secret/credentials".to_owned(),
        "rm -rf secret/credentials".to_owned(),
        format!("rm {}/secret/credentials", cwd.display()),
    ] {
        assert!(
            rejected(&deny, &cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, &cmd, &cwd)
        );
    }
}

/// Round 3 #1: a form 1.0.50 already produced (`./secret.bak` respelled `secret.bak`) keeps the plain prefix test, so
/// a wildcard-free deny next to a broad allow still denies it.
#[test]
fn u50_rm2_rc_respelled_forms_keep_the_prefix_match() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[
        ("Bash(rm secret)", RuleAction::Deny),
        ("Bash(rm *)", RuleAction::Allow),
    ]);
    for cmd in ["rm ./secret.bak", "rm secret.bak", "rm ./x/../secret.bak"] {
        assert!(
            rejected(&deny, cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, cmd, &cwd)
        );
    }
}

/// Round 3 #5: a catch-all over the cwd gets no respelled form, so `Bash(rm -rf ~/*)` run in the home directory leaves a
/// local `rm -rf build` alone and still denies the typed `~/build`.
#[test]
fn u50_rm2_catch_all_over_the_home_cwd() {
    let home = std::path::PathBuf::from(home());
    let cwd = dunce::canonicalize(&home).unwrap();
    let deny = policy(&[
        ("Bash(rm -rf ~/*)", RuleAction::Deny),
        (
            &format!("Bash(rm -rf {}/**)", cwd.display()),
            RuleAction::Deny,
        ),
    ]);
    for cmd in ["rm -rf build", "rm -rf ./build", "rm -rf node_modules"] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
    assert!(rejected(&deny, "rm -rf ~/build", &cwd));
}

/// Round 3 #2 and #3: brace-heavy words decide in linear time. 30,000 quoted nested literal pairs around `x` (60 KB) and a
/// quoted 70,000-letter `{…}` assignment value finish well under a second; the second asks nothing, as on 1.0.50.
#[test]
fn u50_rm2_brace_words_decide_fast() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let rules = policy(&[
        ("Bash(rm secret*)", RuleAction::Deny),
        ("Read(.env)", RuleAction::Deny),
    ]);
    let nested = format!("rm '{}x{}'", "{".repeat(30_000), "}".repeat(30_000));
    let assignment = format!("DATA='{{{}}}' touch public.txt", "a".repeat(70_000));
    for (cmd, expect_none) in [(&nested, false), (&assignment, true)] {
        let started = thread_time();
        let decision = decide(&rules, cmd, &cwd);
        let took = thread_time() - started;
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
        assert!(!matches!(decision, Some(Decision::Allow)), "{decision:?}");
        if expect_none {
            assert_eq!(decision, None);
        }
    }
}

/// Review G: `~name` expands through the user database; an unknown user stays literal.
#[test]
fn u50_rm2_tilde_user_operand_expands() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let root_home = nix::unistd::User::from_name("root")
        .unwrap()
        .expect("root is in the user database")
        .dir;
    let rule = format!("Bash(rm {}/secret*)", root_home.display());
    let deny = policy(&[(&rule, RuleAction::Deny)]);
    assert!(
        rejected(&deny, "rm ~root/secret", &cwd),
        "{:?}",
        decide(&deny, "rm ~root/secret", &cwd)
    );
    let local = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    assert_eq!(decide(&local, "rm ~no_such_user_u50/secret", &cwd), None);
}

/// Round-3 HIGH-1: a new form never matches past a `/` a rule naming the cwd, an ancestor of it, or the home directory
/// or a home ancestor holding the cwd, so an ordinary `rm -rf build` stays as on 1.0.50. `rm -rf .` still reads as the
/// cwd itself, and `rm -rf ..` keeps its 1.0.50 absolute spelling.
#[test]
fn u50_rm2_new_forms_never_reach_below_a_rule_naming_the_cwd_or_an_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    std::fs::write(cwd.join("secret"), "s").unwrap();
    let at_cwd = policy(&[(&format!("Bash(rm -rf {})", cwd.display()), RuleAction::Deny)]);
    let at_parent = policy(&[(
        &format!("Bash(rm -rf {})", root.display()),
        RuleAction::Deny,
    )]);
    for deny in [&at_cwd, &at_parent] {
        for cmd in [
            "rm -rf build",
            "rm -rf ./build",
            "rm secret",
            "rm -r -f build",
        ] {
            assert_eq!(decide(deny, cmd, &cwd), None, "{cmd}");
        }
    }
    assert!(rejected(&at_cwd, "rm -rf .", &cwd));
    assert!(rejected(&at_cwd, "rm -rf $PWD", &cwd));
    assert_eq!(decide(&at_parent, "rm -rf .", &cwd), None);
    assert!(rejected(&at_parent, "rm -rf ..", &cwd));
    assert!(rejected(
        &at_parent,
        &format!("rm -rf {}/build", cwd.display()),
        &cwd
    ));

    // The cwd under the home directory: `~` and a `~/…` ancestor of the cwd.
    let home = std::path::PathBuf::from(home());
    let in_home = tempfile::tempdir_in(&home).unwrap();
    let cwd = in_home.path().join("proj");
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let rel = in_home
        .path()
        .strip_prefix(&home)
        .unwrap()
        .display()
        .to_string();
    let tilde = policy(&[
        ("Bash(rm -rf ~)", RuleAction::Deny),
        (&format!("Bash(rm -rf ~/{rel})"), RuleAction::Deny),
        (
            &format!("Bash(rm -rf {})", home.display()),
            RuleAction::Deny,
        ),
    ]);
    for cmd in ["rm -rf build", "rm -rf ./build", "rm secret", "rm -rf ."] {
        assert_eq!(decide(&tilde, cmd, &cwd), None, "{cmd}");
    }
    assert!(rejected(&tilde, "rm -rf ~", &cwd));
}

/// Round-3 M2: a wildcard tail under the cwd (`?*`, `[a-z]*`, `*`) is a catch-all over the cwd: no new form reaches
/// it, and the typed absolute path still does.
#[test]
fn u50_rm2_glob_tails_over_the_cwd_catch_no_local_rm() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let proj = cwd.display();
    let deny = policy(&[
        (&format!("Bash(rm -rf {proj}/?*)"), RuleAction::Deny),
        (&format!("Bash(rm -rf {proj}/[a-z]*)"), RuleAction::Deny),
        (&format!("Bash(rm -rf {proj}*)"), RuleAction::Deny),
    ]);
    for cmd in [
        "rm -rf build",
        "rm -rf ./build",
        "rm -r -f build",
        "rm -rf .",
    ] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
    assert!(rejected(&deny, &format!("rm -rf {proj}/build"), &cwd));
}

/// Round-3 M1: a wildcard-free `~/…` rule meets the new `~/…` spelling of an out-of-cwd operand only at a path
/// boundary: `Bash(rm ~/secret)` denies `<home>/secret` and what is under it, not `<home>/secretary`.
#[test]
fn u50_rm2_tilde_rule_ends_at_a_path_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let home = home();
    let deny = policy(&[("Bash(rm ~/secret)", RuleAction::Deny)]);
    for cmd in [
        format!("rm {home}/secretary"),
        format!("rm {home}/secret.bak"),
    ] {
        assert_eq!(decide(&deny, &cmd, &cwd), None, "{cmd}");
    }
    for cmd in [
        format!("rm {home}/secret"),
        format!("rm {home}/secret/x"),
        "rm ~/secret".to_owned(),
    ] {
        assert!(
            rejected(&deny, &cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, &cmd, &cwd)
        );
    }
}

/// Round-3 R3-1: repeated options are one option set every operand shares, so `rm` + N `-f` + N distinct operands is
/// linear: 4N costs less than 8x N, for the gate and for the whole decision. Counted work (the gate's own counters) sees
/// only the gate, so on Linux each half is also bound by this thread's CPU time, which covers everything the decision
/// does around the gate (parsing, splitting, policy matching).
#[test]
fn repeated_options_before_many_operands_stay_linear() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm *secret*)", RuleAction::Deny)]);
    let words = |n: usize| {
        let mut words = vec!["rm".to_owned()];
        words.extend(std::iter::repeat_n("-f".to_owned(), n));
        words.extend((0..n).map(|i| format!("public{i}")));
        words
    };
    // Work, not time: new-form loop iterations plus form bytes (the gate's own counters), and this thread's CPU time, so
    // host load cannot decide it. N and 4N must differ by well under the 16x a quadratic decision costs.
    let ratio = |what: &str, run: &dyn Fn(&[String])| {
        use super::rm_operands::{FORM_BYTES_TOTAL, TICKS};
        let work = |words: Vec<String>| {
            TICKS.with(|ticks| ticks.set(0));
            FORM_BYTES_TOTAL.with(|total| total.set(0));
            let cpu = thread_time();
            run(&words);
            let cpu = thread_time() - cpu;
            let work =
                TICKS.with(std::cell::Cell::get) + FORM_BYTES_TOTAL.with(std::cell::Cell::get);
            (work, cpu)
        };
        let ((small, small_cpu), (large, large_cpu)) = (work(words(2_500)), work(words(10_000)));
        eprintln!("{what}: N {small}, 4N {large}; CPU N {small_cpu:?}, 4N {large_cpu:?}");
        assert!(
            small > 0 && large < small * 8,
            "{what}: N {small}, 4N {large}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            large_cpu < small_cpu * 8 + std::time::Duration::from_millis(100),
            "{what}: CPU N {small_cpu:?}, 4N {large_cpu:?}"
        );
        #[cfg(not(target_os = "linux"))]
        let _ = (small_cpu, large_cpu);
    };
    ratio("gate", &|words| {
        assert!(super::rm_operands::rm_operand_gate(&deny, words, None, &cwd, &[]).is_none());
    });
    ratio("decide", &|words| {
        assert_eq!(decide(&deny, &words.join(" "), &cwd), None);
    });
    let cmd = words(10_000).join(" ");
    // The option set is still read: a denied operand among them is denied.
    assert!(rejected(&deny, &format!("{cmd} ./secret"), &cwd));
}

/// Round-4 M1: the home directory itself is spelled `~`, so `Bash(rm -rf ~)` reaches every spelling of it.
#[test]
fn u50_rm2_home_itself_reads_as_tilde() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let home = home();
    let deny = policy(&[("Bash(rm -rf ~)", RuleAction::Deny)]);
    for cmd in [
        "rm -rf $HOME".to_owned(),
        "rm -rf \"$HOME\"".to_owned(),
        format!("rm -rf {home}"),
    ] {
        assert!(
            rejected(&deny, &cmd, &cwd),
            "{cmd}: {:?}",
            decide(&deny, &cmd, &cwd)
        );
    }
}

/// Round-4 M2: the `below` exemption holds back only an in-cwd operand's absolute spelling; an operand outside the cwd
/// keeps boundary matching, so `Bash(rm -rf ~/*)` and `Bash(rm -rf ~)` reach `rm -rf $HOME/Documents` from elsewhere,
/// while `rm -rf build` under the cwd, its parent or `~` (cwd under home) stays as on 1.0.50.
#[test]
fn u50_rm2_out_of_cwd_operands_keep_boundary_matching() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    for rule in ["Bash(rm -rf ~/*)", "Bash(rm -rf ~)"] {
        let deny = policy(&[(rule, RuleAction::Deny)]);
        for cmd in ["rm -rf $HOME/Documents", "rm -rf \"$HOME\"/Documents"] {
            assert!(
                rejected(&deny, cmd, &cwd),
                "{rule} {cmd}: {:?}",
                decide(&deny, cmd, &cwd)
            );
        }
    }
    let home = std::path::PathBuf::from(home());
    let in_home = tempfile::tempdir_in(&home).unwrap();
    let parent = dunce::canonicalize(in_home.path()).unwrap();
    let cwd = parent.join("proj");
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let deny = policy(&[
        (&format!("Bash(rm -rf {})", cwd.display()), RuleAction::Deny),
        (
            &format!("Bash(rm -rf {})", parent.display()),
            RuleAction::Deny,
        ),
        ("Bash(rm -rf ~)", RuleAction::Deny),
        ("Bash(rm -rf ~/*)", RuleAction::Deny),
    ]);
    for cmd in ["rm -rf build", "rm -rf ./build", "rm -r -f build"] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
}

/// Round-4 M4: a rule whose path is a string prefix of the cwd (`/pro*` over `/proj`) is a catch-all over it.
#[test]
fn u50_rm2_partial_component_wildcard_over_the_cwd_catches_no_local_rm() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let cwd = root.join("proj");
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let deny = policy(&[(
        &format!("Bash(rm -rf {}/pro*)", root.display()),
        RuleAction::Deny,
    )]);
    for cmd in ["rm -rf build", "rm -rf ./build"] {
        assert_eq!(decide(&deny, cmd, &cwd), None, "{cmd}");
    }
    assert!(rejected(
        &deny,
        &format!("rm -rf {}/build", cwd.display()),
        &cwd
    ));
}

/// Round-4 L1: a rule ending in `/` is its own path boundary, so it reaches a deeper new form.
#[test]
fn u50_rm2_trailing_slash_rule_reaches_deeper_forms() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(cwd.join("sub/deeper")).unwrap();
    let deny = policy(&[(
        &format!("Bash(rm -rf {}/sub/)", cwd.display()),
        RuleAction::Deny,
    )]);
    assert!(
        rejected(&deny, "rm -rf sub/deeper", &cwd),
        "{:?}",
        decide(&deny, "rm -rf sub/deeper", &cwd)
    );
    assert_eq!(decide(&deny, "rm -rf other", &cwd), None);
}

/// Round-4 restructure, Astra H1: a lane form is 1.0.50's only when 1.0.50 built that exact text; every other form
/// meets the path boundary. `rm -f secretary` is not `rm secret`, and an in-cwd absolute operand is held back below a
/// rule naming the cwd.
#[test]
fn u50_rm2_new_forms_are_told_by_membership_not_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let secret = policy(&[("Bash(rm secret)", RuleAction::Deny)]);
    assert_eq!(decide(&secret, "rm -f secretary", &cwd), None);
    assert!(rejected(&secret, "rm -f secret", &cwd));
    let proj = policy(&[(&format!("Bash(rm -rf {})", cwd.display()), RuleAction::Deny)]);
    let build = format!("rm --recursive --force {}/build", cwd.display());
    assert_eq!(decide(&proj, &build, &cwd), None, "{build}");
    let itself = format!("rm --recursive --force {}", cwd.display());
    assert!(rejected(&proj, &itself, &cwd), "{itself}");
}

/// Round-4 restructure, Astra H2: 1.0.50's forms are never budgeted. 2,000 `-f` and 256 operands: 1.0.50 put the
/// verbatim option text before each operand, so a deny written with it still binds.
#[test]
fn u50_rm2_rc_forms_are_never_dropped_under_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let options = "-f ".repeat(2_000);
    let deny = policy(&[(&format!("Bash(rm {options}secret)"), RuleAction::Deny)]);
    let keep: Vec<String> = (0..255).map(|i| format!("keep{i}")).collect();
    let cmd = format!("rm {options}{} ./secret", keep.join(" "));
    assert!(rejected(&deny, &cmd, &cwd));
}

/// Astra round-4 H3: with `HOME` unset, `"$HOME/secret"` is `/secret` (bash expands the unset variable to nothing),
/// never the user database's home.
#[test]
fn u50_rm2_unset_home_variable_expands_to_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm /secret)", RuleAction::Deny)]);
    super::rm_operands::TEST_HOME.with(|home| *home.borrow_mut() = Some(None));
    let decided = GatePreflight::evaluate(
        Some(&deny),
        &AccessKind::Bash("rm \"$HOME/secret\"".to_owned()),
        &cwd,
        false,
    )
    .policy_decision();
    super::rm_operands::TEST_HOME.with(|home| *home.borrow_mut() = None);
    assert!(matches!(decided, Some(Decision::Reject(_))), "{decided:?}");
}

/// Grok round-4 M (R:169, R:570): the physical cwd, symlink and on-disk-case lookups run off the actor, bounded (the
/// read-target timeout; here 300 ms); a filesystem that hangs (the seam never returns) skips the new forms only, so the
/// decision returns while the job still hangs and 1.0.50's forms still bind.
#[test]
fn u50_rm2_a_hanging_filesystem_skips_only_the_new_forms() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    // A new form (options dropped) denies normally.
    assert!(rejected(&deny, "rm -f ./secret", &cwd));
    let hung = cwd.join("u50fshang");
    std::fs::create_dir(&hung).unwrap();
    super::rm_operands::TEST_FS_BUDGET
        .with(|budget| budget.set(Some(std::time::Duration::from_millis(300))));
    let started = std::time::Instant::now();
    assert_eq!(decide(&deny, "rm -f ./secret", &hung), None);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    // A 1.0.50 form (`keep ./secret` read as `rm secret`) is checked on the actor as before.
    assert!(rejected(&deny, "rm keep ./secret", &hung));
    super::rm_operands::TEST_FS_BUDGET.with(|budget| budget.set(None));
}

/// Round-5 M1: one decision waits on the filesystem for at most the read-target timeout in all (here 500 ms), however
/// many `rm` segments it holds: of four segments on a filesystem that takes 400 ms a job, or on one that never answers,
/// at most two start a job (the second only on what the first left), never one each.
#[test]
fn u50_rm2_a_decision_waits_on_the_filesystem_once() {
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    let cmd = "rm -f ./a1; rm -f ./a2; rm -f ./a3; rm -f ./a4";
    for seam in ["u50fsslow", "u50fshang"] {
        // A thread of its own: no backoff left over from the other case.
        let (took, jobs) = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let dir = tempfile::tempdir().unwrap();
                    let cwd = dunce::canonicalize(dir.path()).unwrap().join(seam);
                    std::fs::create_dir(&cwd).unwrap();
                    super::rm_operands::TEST_FS_BUDGET
                        .with(|budget| budget.set(Some(std::time::Duration::from_millis(500))));
                    let started = std::time::Instant::now();
                    assert_eq!(decide(&deny, cmd, &cwd), None);
                    let jobs = super::rm_operands::FS_JOBS_STARTED.with(std::cell::Cell::get);
                    (started.elapsed(), jobs)
                })
                .join()
                .unwrap()
        });
        assert!((1..=2).contains(&jobs), "{seam}: {jobs} jobs");
        assert!(
            took < std::time::Duration::from_secs(10),
            "{seam}: {took:?}"
        );
    }
}

/// Round-5 M2: after a filesystem job times out, the next decisions on that device start no job for the backoff, so
/// they return at once (a 400 ms filesystem is not waited on) and check only the 1.0.50 forms. Round-6 M1: a cwd on
/// another device is not held.
#[test]
fn u50_rm2_after_a_timeout_the_next_decision_returns_fast() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    let hung = cwd.join("u50fshang");
    let slow = cwd.join("u50fsslow");
    let other = cwd.join("u50otherdev");
    for dir in [&hung, &slow, &other] {
        std::fs::create_dir(dir).unwrap();
    }
    // A first decision in each cwd learns its device.
    assert!(rejected(&deny, "rm -f ./secret", &cwd));
    assert!(rejected(&deny, "rm -f ./secret", &slow));
    // A backoff starts only when the job waited at least 90% of the budget. The wait is what the decision's deadline has
    // left when the job starts, so a 300 ms budget was lost by a host that took 30 ms to get there: give the decision
    // 500 ms and the budget 1 ms, and the wait stays far above 90% of it however loaded the host is.
    super::rm_operands::TEST_FS_BUDGET
        .with(|budget| budget.set(Some(std::time::Duration::from_millis(1))));
    super::rm_operands::TEST_FS_LEFT
        .with(|left| left.set(Some(std::time::Duration::from_millis(500))));
    assert_eq!(decide(&deny, "rm -f ./secret", &hung), None);
    super::rm_operands::TEST_FS_LEFT.with(|left| left.set(None));
    super::rm_operands::TEST_FS_BUDGET.with(|budget| budget.set(None));
    // No job ran: it would have denied the new form within the 60 s budget.
    assert_eq!(decide(&deny, "rm -f ./secret", &slow), None);
    // A new form is skipped in a healthy cwd on that device too; a 1.0.50 form still denies.
    assert_eq!(decide(&deny, "rm -f ./secret", &cwd), None);
    assert!(rejected(&deny, "rm keep ./secret", &cwd));
    // Another device's new forms still deny.
    assert!(rejected(&deny, "rm -f ./secret", &other));
}

/// Round-6 M2: a job that times out on what a decision's earlier segments left of the budget (a slow filesystem, not
/// a hung one) starts no backoff: the next decision still checks the new forms. Round-7: the leftover is injected (100
/// ms of the 60 s budget, under the 400 ms job), so no step depends on how fast the host runs a job.
#[test]
fn u50_rm2_a_slow_filesystem_starts_no_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let slow = dunce::canonicalize(dir.path()).unwrap().join("u50fsslow");
    std::fs::create_dir(&slow).unwrap();
    let deny = policy(&[("Bash(rm secret*)", RuleAction::Deny)]);
    super::rm_operands::TEST_FS_LEFT
        .with(|left| left.set(Some(std::time::Duration::from_millis(100))));
    // The job times out, so the new form is skipped.
    let short = decide(&deny, "rm -f ./secret", &slow);
    super::rm_operands::TEST_FS_LEFT.with(|left| left.set(None));
    assert_eq!(short, None);
    assert!(rejected(&deny, "rm -f ./secret", &slow));
}

/// Round-6 Astra H1: the merged policy's pass and the launch policy's pass share one decision's bounds (one
/// filesystem deadline, one new-form budget): a preflight opens one decision scope, not one per pass.
#[test]
fn u50_rm2_the_launch_pass_shares_the_decision_budget() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let rule = || parse_permission_rule("Bash(rm secret*)", RuleAction::Deny).expect("rule parses");
    let mut config = PermissionConfig::new(vec![rule()]);
    config.launch_rules = vec![rule()];
    let both = CompiledPolicy::new(config);
    assert!(both.has_launch_policy());
    super::rm_operands::SCOPES_OPENED.with(|opened| opened.set(0));
    assert_eq!(decide(&both, "rm -f ./a", &cwd), None);
    assert_eq!(
        super::rm_operands::SCOPES_OPENED.with(std::cell::Cell::get),
        1
    );
}

/// Round-5 Grok M: run at home, `rm -rf $HOME` names the home itself, which `Bash(rm -rf ~)` covers.
#[test]
fn u50_rm2_home_rule_reaches_the_home_from_the_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dunce::canonicalize(dir.path()).unwrap();
    let deny = policy(&[("Bash(rm -rf ~)", RuleAction::Deny)]);
    super::rm_operands::TEST_HOME
        .with(|var| *var.borrow_mut() = Some(Some(home.clone().into_os_string())));
    let decided = decide(&deny, "rm -rf \"$HOME\"", &home);
    let elsewhere = decide(&deny, "rm -rf build", &home);
    super::rm_operands::TEST_HOME.with(|var| *var.borrow_mut() = None);
    assert!(matches!(decided, Some(Decision::Reject(_))), "{decided:?}");
    assert_eq!(elsewhere, None);
}
