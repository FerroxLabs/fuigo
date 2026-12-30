use std::path::PathBuf;

use anyhow::{Context, Result, bail};

/// Resolve the pager binary path.
///
/// Resolution order:
/// 1. `PAGER_BINARY` env var (for CI / explicit override)
/// 2. `CARGO_BIN_EXE_fuigo-pager` when explicitly exported at runtime
/// 3. Ask Cargo for the same workspace test binary as the ACP harness.
pub fn pager_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("PAGER_BINARY") {
        let p = PathBuf::from(path);
        if !p.exists() {
            bail!("PAGER_BINARY does not exist: {}", p.display());
        }
        // Bazel sets PAGER_BINARY to a runfiles-relative path; portable_pty resolves non-absolute paths via PATH lookup instead of the cwd
        return std::path::absolute(&p)
            .with_context(|| format!("failed to absolutize PAGER_BINARY: {}", p.display()));
    }

    if let Ok(path) = std::env::var("CARGO_BIN_EXE_fuigo-pager") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Ok(p);
        }
    }

    fuigo_test_support::env::local_fuigo_binary().map_err(anyhow::Error::msg)
}

#[cfg(all(test, unix))]
mod local_binary_tests {
    use super::*;
    use fuigo_test_support::env::rebuild_local_fuigo_binary as build_local_pager_binary;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    /// The JSON line cargo prints for the built `fuigo-pager`.
    fn artifact_line(executable: &Path) -> String {
        serde_json::json!({
            "reason": "compiler-artifact",
            "target": {"name": "fuigo-pager", "kind": ["bin"]},
            "executable": executable,
            "fresh": false,
        })
        .to_string()
    }

    /// A stand-in for cargo: records its arguments, writes "fresh" to `writes` (if any), prints
    /// `stdout` and exits with `exit`. Run as `/bin/sh <script>` (not exec'd), so a sibling test
    /// thread forking while the script is written cannot cause ETXTBSY.
    fn fake_cargo(
        dir: &Path,
        writes: Option<&Path>,
        stdout: &str,
        exit: i32,
    ) -> (Command, PathBuf) {
        let args = dir.join("args.txt");
        let messages = dir.join("messages.jsonl");
        std::fs::write(&messages, stdout).unwrap();
        let write = writes
            .map(|binary| {
                format!(
                    "mkdir -p '{0}' && printf fresh > '{1}'\n",
                    binary.parent().unwrap().display(),
                    binary.display()
                )
            })
            .unwrap_or_default();
        let script = dir.join("fake-cargo.sh");
        std::fs::write(
            &script,
            format!(
                "printf '%s ' \"$@\" > '{}'\n{write}cat '{}'\nexit {exit}\n",
                args.display(),
                messages.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut launcher = Command::new("/bin/sh");
        launcher.arg(&script);
        (launcher, args)
    }

    /// The pre-P74 resolver returned `<CARGO_TARGET_DIR>/debug/fuigo-pager` after building, so a
    /// build that wrote elsewhere (`CARGO_BUILD_TARGET`, `build.target-dir`) left a stale file there
    /// to be spawned.
    #[test]
    fn the_executable_cargo_reports_wins_over_a_stale_file_at_the_default_path() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("debug/fuigo-pager");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "stale").unwrap();
        let built_at = dir
            .path()
            .join("x86_64-unknown-linux-gnu/debug/fuigo-pager");
        let messages = format!(
            "{{\"reason\":\"build-script-executed\"}}\nnot json\n{}\n{{\"reason\":\"build-finished\",\"success\":true}}\n",
            artifact_line(&built_at)
        );
        let (launcher, args) = fake_cargo(dir.path(), Some(&built_at), &messages, 0);

        let built = build_local_pager_binary(launcher, dir.path()).expect("build succeeds");

        assert_eq!(built, built_at);
        assert_eq!(std::fs::read_to_string(&built).unwrap(), "fresh");
        assert_eq!(std::fs::read_to_string(&stale).unwrap(), "stale");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            "test --locked --message-format=json-render-diagnostics --workspace --no-run --test help_creates_no_home "
        );
    }

    #[test]
    fn a_failed_build_is_an_error_even_with_a_stale_binary_present() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("debug/fuigo-pager");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "stale").unwrap();
        let (launcher, _) = fake_cargo(dir.path(), None, &artifact_line(&binary), 3);

        let error = build_local_pager_binary(launcher, dir.path())
            .expect_err("a failed build must not fall back to the stale binary");
        assert!(format!("{error:#}").contains("exit Some(3)"), "{error:#}");
    }

    #[test]
    fn a_build_that_reports_no_executable_is_an_error_even_with_a_stale_binary_present() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("debug/fuigo-pager");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "stale").unwrap();
        let (launcher, _) = fake_cargo(dir.path(), None, "{\"reason\":\"build-finished\"}\n", 0);

        let error = build_local_pager_binary(launcher, dir.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("no `fuigo-pager` executable"),
            "{error:#}"
        );
    }

    #[test]
    fn several_reported_executables_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a/fuigo-pager");
        let b = dir.path().join("b/fuigo-pager");
        let messages = format!("{}\n{}\n", artifact_line(&a), artifact_line(&b));
        let (launcher, _) = fake_cargo(dir.path(), Some(&a), &messages, 0);

        let error = build_local_pager_binary(launcher, dir.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("refusing to guess"),
            "{error:#}"
        );
    }

    #[test]
    fn a_reported_executable_that_does_not_exist_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("debug/fuigo-pager");
        let (launcher, _) = fake_cargo(dir.path(), None, &artifact_line(&binary), 0);

        let error = build_local_pager_binary(launcher, dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("binary missing"), "{error:#}");
    }
}
