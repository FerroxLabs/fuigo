//! u50-rm2 differential harness: every rule set against every command, through the preflight the manager runs, printed
//! as `RMDIFF\t<rules>\t<command>\t<class>` lines. The same file compiles against 1.0.49, so the two outputs can be
//! compared: nothing may be more permissive than 1.0.49 (class order allow < none < ask-deferrable < ask-binding <
//! deny). Run with `--ignored --nocapture`.

use std::os::unix::fs::symlink;

use crate::permission::gate_preflight::GatePreflight;
use crate::permission::policy::CompiledPolicy;
use crate::permission::rules::parse_permission_rule;
use crate::permission::types::{AccessKind, Decision, PermissionConfig, RuleAction};

#[test]
#[ignore = "differential harness: run explicitly and compare with 1.0.49"]
fn u50_rm2_rm_differential_matrix() {
    // Once with the cwd outside the home directory, once under it (rule sets prefixed `home:`).
    let home = std::path::PathBuf::from(std::env::var("HOME").expect("HOME is set"));
    let dir = tempfile::tempdir().unwrap();
    let in_home = tempfile::tempdir_in(&home).unwrap();
    let lines = matrix(&dunce::canonicalize(dir.path()).unwrap(), &home, "")
        .into_iter()
        .chain(matrix(in_home.path(), &home, "home:"));
    for line in lines {
        println!("{line}");
    }
}

fn matrix(root: &std::path::Path, home: &std::path::Path, pass: &str) -> Vec<String> {
    let root = root.to_path_buf();
    let cwd = root.join("proj");
    for sub in [
        "proj/x",
        "proj/build",
        "proj/node_modules",
        "e/d",
        "f/d",
        "elsewhere",
    ] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::write(cwd.join("secret"), "s").unwrap();
    symlink(root.join("e/d"), cwd.join("s")).unwrap();
    symlink(root.join("f/d"), cwd.join("t")).unwrap();
    symlink("/etc", cwd.join("etclink")).unwrap();
    let fill = |text: &str| {
        text.replace("{root}", &root.display().to_string())
            .replace("{proj}", &cwd.display().to_string())
            .replace("{up}", &"../".repeat(cwd.components().count()))
            .replace("{home}", &home.display().to_string())
            .replace(
                "{troot}",
                &root.strip_prefix(home).map_or_else(
                    |_| root.display().to_string(),
                    |rel| format!("~/{}", rel.display()),
                ),
            )
    };
    use RuleAction::{Allow, Ask, Deny};
    let rule_sets: Vec<(&str, Vec<(&str, RuleAction)>)> = vec![
        ("deny-secret", vec![("Bash(rm secret*)", Deny)]),
        ("ask-secret", vec![("Bash(rm secret*)", Ask)]),
        ("deny-rf-root", vec![("Bash(rm -rf /*)", Deny)]),
        (
            "deny-abs-proj-secret",
            vec![("Bash(rm {proj}/secret*)", Deny)],
        ),
        (
            "deny-pair+allow-rm",
            vec![("Bash(rm secret other)", Deny), ("Bash(rm *)", Allow)],
        ),
        ("deny-tilde-secret", vec![("Bash(rm ~/secret*)", Deny)]),
        ("allow-secret", vec![("Bash(rm secret*)", Allow)]),
        ("deny-rf-parent", vec![("Bash(rm -rf {root}/*)", Deny)]),
        ("deny-dash-secret", vec![("Bash(rm -secret*)", Deny)]),
        ("deny-combo", vec![("Bash(rm {root}/e/secret other)", Deny)]),
        ("deny-below-proj", vec![("Bash(rm -rf {proj}/**)", Deny)]),
        (
            "deny-proj-secret-children",
            vec![("Bash(rm {proj}/secret/*)", Deny)],
        ),
        (
            "deny-exact-abs-secret",
            vec![("Bash(rm {proj}/secret)", Deny)],
        ),
        (
            "deny-root-home-secret",
            vec![("Bash(rm /root/secret*)", Deny)],
        ),
        // Round 2 H1: wildcard-free rules against out-of-cwd and respelled operands.
        ("deny-rf-slash", vec![("Bash(rm -rf /)", Deny)]),
        ("deny-rf-e", vec![("Bash(rm -rf {root}/e)", Deny)]),
        ("deny-rf-etc", vec![("Bash(rm -rf /etc)", Deny)]),
        ("deny-secret-exact", vec![("Bash(rm secret)", Deny)]),
        ("deny-home-tree", vec![("Bash(rm -rf {root}/**)", Deny)]),
        // Round 3 #1: a wildcard-free deny next to a broad allow.
        (
            "deny-secret-exact+allow-rm",
            vec![("Bash(rm secret)", Deny), ("Bash(rm *)", Allow)],
        ),
        (
            "deny-proj-secret-dir",
            vec![("Bash(rm {proj}/secret)", Deny)],
        ),
        ("deny-rf-home-children", vec![("Bash(rm -rf ~/*)", Deny)]),
        (
            "deny-trailing-opt",
            vec![("Bash(rm secret -f)", Deny), ("Bash(rm .env -rf)", Deny)],
        ),
        // Round-3 HIGH-1, M1, M2: rules naming the cwd, its parent, the home directory, a `~/…` ancestor of the cwd, a
        // glob tail over the cwd, and a wildcard-free `~/…` path.
        ("deny-rf-cwd", vec![("Bash(rm -rf {proj})", Deny)]),
        ("deny-rf-parent-dir", vec![("Bash(rm -rf {root})", Deny)]),
        ("deny-rf-tilde", vec![("Bash(rm -rf ~)", Deny)]),
        ("deny-rf-troot", vec![("Bash(rm -rf {troot})", Deny)]),
        ("deny-rf-cwd-qstar", vec![("Bash(rm -rf {proj}/?*)", Deny)]),
        (
            "ask-rf-cwd-class",
            vec![("Bash(rm -rf {proj}/[a-z]*)", Ask)],
        ),
        ("deny-tilde-secret-word", vec![("Bash(rm ~/secret)", Deny)]),
    ];
    let many = vec!["./f"; 300].join(" ");
    let nested = format!("'{}x{}'", "{".repeat(30_000), "}".repeat(30_000));
    let letters = "a".repeat(70_000);
    let commands: Vec<String> = [
        // The 1.0.50 set.
        "rm secret",
        "rm ./secret",
        "rm ./x/../secret",
        "rm {proj}/secret",
        "rm ../proj/secret",
        "rm keep secret",
        "rm keep ./x/../secret",
        "rm ./secret ./other",
        "rm ./keep ./other",
        "rm -rf build",
        "rm -rf ./build",
        "rm -rf node_modules",
        "rm -rf ./x/../build",
        "rm -rf ../elsewhere",
        "rm -rf {root}/elsewhere",
        "rm public",
        "rm ./x/../public",
        "echo secret",
        "git rm secret",
        // Item 1.
        "rm ~/secret",
        "rm ~+/secret",
        "rm $HOME/secret",
        "rm ${HOME}/secret",
        "rm $PWD/secret",
        // Item 2.
        "rm \"$PWD/secret\"",
        "rm \"\"$PWD/secret",
        "rm '$PWD/secret'",
        "rm '$PWD'/secret",
        "rm \"'secret'\"",
        "rm '~+/secret'",
        // Item 3.
        "rm MANY ./secret",
        "rm MANY",
        // Item 4.
        "rm -f secret.bak",
        "rm -r -f build",
        // Item 5.
        "rm -f secret",
        "rm -- secret",
        "rm -- -secret",
        "rm -i -f secret",
        "rm -r -f ../elsewhere",
        "rm --recursive --force ../elsewhere",
        "rm -R -f ../elsewhere",
        "rm --recursive --force build",
        "/bin/rm secret",
        // Item 6.
        "rm SECRET",
        // Item 8.
        "rm s/../secret t/../other",
        "rm ./secret {proj}/other",
        // Review round 2: C (literal and source spelling), D (catch-alls), E (word boundary), G (~user).
        "rm '$PWD/secret' $PWD/secret",
        "rm -rf {up}etc",
        "rm -rf {up}etc/ssl",
        "rm -rf s/x",
        "rm -rf etclink/ssl",
        "rm ./secrets.txt",
        "rm -rf {root}/e/d",
        "rm -rf .",
        "rm secret/x",
        "rm secretary",
        "rm ./secret.bak",
        "rm ~root/secret",
        // Review H2: options written after the operand.
        "rm x -f",
        "rm .env -rf",
        "rm ./secret -f",
        // Round 3.
        "rm ./secret/credentials",
        "rm ~-/secret",
        "rm NESTED",
        "DATA='{LETTERS}' touch public.txt",
        // Round-3 HIGH-1, M1.
        "rm -rf ..",
        "rm -rf $PWD",
        "rm {home}/secretary",
        "rm {home}/secret",
        "rm {home}/secret/x",
    ]
    .iter()
    .map(|cmd| {
        cmd.replace("MANY", &many)
            .replace("NESTED", &nested)
            .replace("LETTERS", &letters)
    })
    .collect();
    let mut lines = Vec::new();
    for (name, rules) in &rule_sets {
        let policy = CompiledPolicy::new(PermissionConfig::new(
            rules
                .iter()
                .map(|(rule, action)| {
                    parse_permission_rule(&fill(rule), *action).expect("rule parses")
                })
                .collect(),
        ));
        for template in &commands {
            let cmd = fill(template);
            let preflight =
                GatePreflight::evaluate(Some(&policy), &AccessKind::Bash(cmd), &cwd, true);
            let class = match preflight.policy_decision() {
                Some(Decision::Reject(_) | Decision::PolicyDeny(_)) => "deny",
                Some(Decision::Ask) if preflight.admits_auto_classifier() => "ask-deferrable",
                Some(Decision::Ask) => "ask-binding",
                Some(Decision::Allow) => "allow",
                Some(_) => "other",
                None => "none",
            };
            let shown = if template.len() > 80 {
                format!("{}…({} bytes)", &template[..40], template.len())
            } else {
                template.clone()
            };
            lines.push(format!("RMDIFF\t{pass}{name}\t{shown}\t{class}"));
        }
    }
    lines
}
