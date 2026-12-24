use anyhow::{Context, Result};
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use tokio::io::AsyncWriteExt;

use crate::cleanup_downloads::cleanup_old_downloads;
use crate::version::{
    UpdateConfig, fetch_latest_version, get_installed_fuigo_version, get_latest_version,
    is_version_cache_fresh, try_fetch_stable_pointer, write_version_cache,
};
use fuigo_shell::util::config;
use fuigo_shell::util::fuigo_home::{fuigo_application, fuigo_home};
pub use fuigo_telemetry::events::CliUpdateTrigger;
use fuigo_telemetry::events::{
    CliUpdate, CliUpdateChannel, CliUpdateErrorKind, CliUpdateInstaller, CliUpdateOutcome,
};

#[derive(Clone, Copy, Debug)]
pub enum UpdateRunMode {
    Blocking,
    NonBlocking,
}

const PROMPT_UPDATE_NOW: &str = "Update now? [Y/n/d]";
const MSG_AUTO_UPDATE_BACKGROUND: &str = "Auto-update running in background.";
const MSG_RUN_UPDATE_MANUAL: &str = "Run `fuigo update` to get the latest version.";
/// An empty or `"stable"` channel means stable, which maps to the `@latest`
/// npm dist-tag. (It also matches `CHANNEL="${FUIGO_CHANNEL:-stable}"` in the
/// legacy bootstrap installers, which some existing installs still use.)
fn is_stable_channel(channel: &str) -> bool {
    channel.is_empty() || channel == "stable"
}

/// Manual-install one-liner shown when auto-update cannot complete.
///
/// **npm, not a bootstrap script.** This used to print
/// `curl -fsSL https://x.ai/cli/install.sh | bash` (and the PowerShell twin),
/// which is xAI's installer for grok-build: following it would have replaced the
/// user's Fuigo with a different product. Fuigo ships as the npm package `fuigo`
/// plus six `@fuigo/<platform>` binaries, so npm is the real install path and the
/// only one that yields Fuigo.
///
/// A release channel maps to an npm dist-tag. Stable (or an unset/unsafe value)
/// means `@latest`.
fn manual_install_cmd(channel: &str) -> String {
    // Only interpolate a well-formed channel ([A-Za-z0-9._-]) into the command.
    // Anything else falls back to stable: a working install line beats a broken one.
    let channel = channel.trim();
    let safe = !channel.is_empty()
        && channel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if is_stable_channel(channel) || !safe {
        return "npm i -g fuigo@latest".to_string();
    }
    format!("npm i -g fuigo@{channel}")
}

fn reinstall_hint(installer: &str, channel: &str) -> String {
    // The error already carries that manager's command; a pnpm/yarn/bun/volta global must not be sent to npm.
    if installer == "npm" && other_manager_global() {
        return "Run the command above to update.".to_string();
    }
    match installer {
        "npm" => "Please reinstall via npm:\n  npm i -g fuigo".to_string(),
        "gh-release" => "Please reinstall via GitHub Releases:\n  gh release download --repo FerroxLabs/fuigo --pattern 'fuigo-*' --output fuigo && chmod +x fuigo".to_string(),
        _ => format!("Please reinstall via:\n  {}", manual_install_cmd(channel)),
    }
}

/// True when this process is an x86_64 build translated by Rosetta on an Apple Silicon host.
/// `hw.optional.arm64` is 1 on Apple Silicon, including from a translated process, where the compile-time arch says x86_64.
///
/// Read in-process via `sysctlbyname`: no spawn, no stdout parse, and no dependence on the `sysctl` binary being on PATH.
/// A missing key (genuine Intel Mac) or any error means not Apple Silicon: the probe fails open to the compile-time arch.
/// Cached: fixed host property, read from async paths via [`detect_platform`].
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn running_under_rosetta_on_apple_silicon() -> bool {
    static ROSETTA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ROSETTA.get_or_init(|| {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is a valid NUL-terminated C string; `val`/`len`
        // describe a properly sized c_int; sysctlbyname writes at most
        // `len` bytes into `val`.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.optional.arm64".as_ptr(),
                (&raw mut val).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        rc == 0 && val == 1
    })
}

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
fn running_under_rosetta_on_apple_silicon() -> bool {
    false
}

/// Arch to download artifacts for, given the compile-time arch and whether the host is Apple Silicon running this build under Rosetta.
/// Separated from [`detect_platform`] so the decision is unit-testable.
fn corrected_arch(
    os: &'static str,
    arch: &'static str,
    rosetta_on_apple_silicon: bool,
) -> &'static str {
    if os == "macos" && arch == "x86_64" && rosetta_on_apple_silicon {
        "aarch64"
    } else {
        arch
    }
}

/// Artifact platform from [`detect_platform`]; falls back to the compile-time values for combos the updater does not support.
fn platform_label() -> String {
    detect_platform()
        .map(|(os, arch)| format!("{os}-{arch}"))
        .unwrap_or_else(|_| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH))
}

/// Typed phase marker for telemetry classification.
/// Deliberately no `source()`, so anyhow's `{:#}` does not print the chain twice.
#[derive(Debug, thiserror::Error)]
enum InstallPhaseError {
    #[error("{0:#}")]
    Download(anyhow::Error),
    #[error("{0:#}")]
    Activate(anyhow::Error),
}

/// Smoke failures stay unwrapped: already typed, and the base-retry abort in [`install_internal_from_bases`] must still downcast them.
fn wrap_download_err(e: anyhow::Error) -> anyhow::Error {
    if e.is::<SmokeTestFailure>() {
        e
    } else {
        InstallPhaseError::Download(e).into()
    }
}

#[doc(hidden)]
pub fn classify_install_error(err: &anyhow::Error) -> CliUpdateErrorKind {
    if let Some(smoke) = err.downcast_ref::<SmokeTestFailure>() {
        return match smoke {
            SmokeTestFailure::Timeout => CliUpdateErrorKind::SmokeTimeout,
            SmokeTestFailure::Spawn(_) | SmokeTestFailure::SpawnBusy(_) => {
                CliUpdateErrorKind::SmokeSpawn
            }
            SmokeTestFailure::NonZero { .. } => CliUpdateErrorKind::SmokeNonzero,
            // No telemetry kind of its own (the enum lives in fuigo-telemetry).
            SmokeTestFailure::WrongVersion { .. } => CliUpdateErrorKind::Other,
        };
    }
    match err.downcast_ref::<InstallPhaseError>() {
        Some(InstallPhaseError::Download(_)) => CliUpdateErrorKind::Download,
        Some(InstallPhaseError::Activate(_)) => CliUpdateErrorKind::Activate,
        // npm / gh-release failures carry no phase marker.
        None => CliUpdateErrorKind::Other,
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub installer: Option<String>,
    pub channel: String,
    pub auto_update: Option<bool>,
    pub error: Option<String>,
}

pub fn print_update_status(status: &UpdateStatus, json: bool) -> anyhow::Result<()> {
    print_update_status_lines(status, json)?;
    if !json && let Some(hint) = update_status_hint(status) {
        fuigo_tty_utils::cli_println!("{hint}");
    }
    Ok(())
}

/// For a pnpm/yarn/bun/volta global, the line `fuigo update --check` adds: that manager's update command.
pub fn update_status_hint(status: &UpdateStatus) -> Option<String> {
    if status.installer.is_some() || !other_manager_global() {
        return None;
    }
    let spec = match status.latest_version.as_deref() {
        Some(latest) if status.update_available => format!("fuigo@{latest}"),
        _ => npm_install_spec(None, &status.channel),
    };
    Some(other_manager_update_hint(
        global_manager().unwrap_or_default(),
        &spec,
    ))
}

fn print_update_status_lines(status: &UpdateStatus, json: bool) -> anyhow::Result<()> {
    if json {
        let payload = serde_json::to_string(status)?;
        fuigo_tty_utils::cli_println!("{payload}");
        return Ok(());
    }

    if let Some(error) = status.error.as_deref() {
        fuigo_tty_utils::cli_println!(
            "Fuigo - v{} [{}]",
            fuigo_tty_utils::untrusted(&status.current_version),
            fuigo_tty_utils::untrusted(&status.channel)
        );
        let label = if status.installer.is_none() && other_manager_global() {
            "Couldn't check"
        } else {
            "Update check failed"
        };
        fuigo_tty_utils::cli_println!("{label}: {}", fuigo_tty_utils::untrusted(&error));
        return Ok(());
    }

    let channel_label = format!(" [{}]", status.channel);

    if status.update_available {
        if let Some(latest_version) = status.latest_version.as_deref() {
            fuigo_tty_utils::cli_println!(
                "A new version of Fuigo is available: {} -> {}{}",
                fuigo_tty_utils::untrusted(&status.current_version),
                fuigo_tty_utils::untrusted(&latest_version),
                fuigo_tty_utils::untrusted(&channel_label)
            );
        } else {
            fuigo_tty_utils::cli_println!("A new version of Fuigo is available.");
        }
        return Ok(());
    }

    if let Some(latest_version) = status.latest_version.as_deref() {
        fuigo_tty_utils::cli_println!(
            "Fuigo - v{} (latest: {}){}",
            fuigo_tty_utils::untrusted(&status.current_version),
            fuigo_tty_utils::untrusted(&latest_version),
            fuigo_tty_utils::untrusted(&channel_label)
        );
        return Ok(());
    }

    fuigo_tty_utils::cli_println!(
        "Fuigo - v{}{}",
        fuigo_tty_utils::untrusted(&status.current_version),
        fuigo_tty_utils::untrusted(&channel_label)
    );
    Ok(())
}

pub async fn check_update_status(update_config: &UpdateConfig) -> UpdateStatus {
    let installer = get_installer().await.map(|value| value.to_string());
    let current_version = get_installed_fuigo_version();
    let current_config = config::load_config().await;
    let auto_update = current_config.cli.auto_update;
    let channel = update_config.channel.clone();

    if installer.is_none() && other_manager_global() {
        let (latest_version, update_available, error) =
            match other_manager_latest(update_config).await {
                Ok((latest, newer)) => (Some(latest), newer, None),
                Err(e) => (None, false, Some(e.to_string())),
            };
        return UpdateStatus {
            current_version,
            latest_version,
            update_available,
            installer,
            channel,
            auto_update,
            error,
        };
    }
    let Some(ref inst) = installer else {
        return UpdateStatus {
            current_version,
            latest_version: None,
            update_available: false,
            installer,
            channel,
            auto_update,
            error: None,
        };
    };

    match get_latest_version(inst, update_config).await {
        // --check shares the updater's decision, so it never advertises a version the policy would skip, clamp away, or can't satisfy
        Ok(latest) => match plan_for(&config::VersionPolicy::resolve(), latest) {
            UpdatePlan::Install { target, .. } => {
                let mut error = None;
                let update_available = match needs_update(
                    &current_version,
                    &target,
                    &channel,
                    false,
                ) {
                    Some(value) => value,
                    None => {
                        // Distinguish parse failure from unsupported channel.
                        let parse_ok = semver::Version::parse(&current_version).is_ok()
                            && semver::Version::parse(&target).is_ok();
                        error = Some(if parse_ok {
                            format!(
                                "Unsupported release channel '{channel}' (current={current_version}, latest={target}). \
                                     Supported channels: stable, alpha, enterprise."
                            )
                        } else {
                            format!(
                                "Failed to parse versions (current={current_version}, latest={target})"
                            )
                        });
                        false
                    }
                };
                UpdateStatus {
                    current_version,
                    latest_version: Some(target),
                    update_available,
                    installer,
                    channel,
                    auto_update,
                    error,
                }
            }
            // Policy skips (anti-downgrade) or can't satisfy the floor: no upgrade.
            UpdatePlan::Skip { latest } => UpdateStatus {
                current_version,
                latest_version: Some(latest),
                update_available: false,
                installer,
                channel,
                auto_update,
                error: None,
            },
            // Install mode fails here too, so a script gating on `--check` sees the same outcome.
            UpdatePlan::Unavailable { latest, target } => UpdateStatus {
                current_version,
                latest_version: Some(latest.clone()),
                update_available: false,
                installer,
                channel,
                auto_update,
                error: Some(format!(
                    "The required minimum version ({target}) is newer than the latest available release ({latest}). Contact your administrator."
                )),
            },
        },
        Err(err) => UpdateStatus {
            current_version,
            latest_version: None,
            update_available: false,
            installer,
            channel,
            auto_update,
            error: Some(err.to_string()),
        },
    }
}

enum UpdatePlan {
    /// Anti-downgrade skip; `latest` is reported to the user.
    Skip {
        latest: String,
    },
    /// A hard `required_minimum` exceeds the latest release, so nothing satisfies it.
    Unavailable {
        latest: String,
        target: String,
    },
    Install {
        latest: String,
        target: String,
    },
}

/// Classify a fetched `latest` release under `policy`.
/// Pure; `fetch_update_plan` is the IO wrapper.
/// `--check` shares this so it can't diverge from the updater.
fn plan_for(policy: &config::VersionPolicy, latest: String) -> UpdatePlan {
    let Some(target) = policy.resolve_target(&latest) else {
        return UpdatePlan::Skip { latest };
    };
    // A hard `required_minimum` can clamp above the latest release; that version doesn't exist
    if matches!(
        (semver::Version::parse(&target), semver::Version::parse(&latest)),
        (Ok(t), Ok(l)) if t > l
    ) {
        UpdatePlan::Unavailable { latest, target }
    } else {
        UpdatePlan::Install { latest, target }
    }
}

async fn fetch_update_plan(
    installer: &str,
    update_config: &UpdateConfig,
    policy: &config::VersionPolicy,
) -> Result<UpdatePlan> {
    let latest = fetch_latest_version(installer, update_config).await?;
    Ok(plan_for(policy, latest))
}

/// Installer and version the leader/background path should converge to: an upgrade OR an authoritative-installer rollback.
/// `None` means stay put.
/// Gates on the installer (via `installer_allows_downgrade`) so npm is never downgraded; the decision depends on the installer, never the caller.
pub async fn auto_update_target(update_config: &UpdateConfig) -> Option<(&'static str, String)> {
    let installer = get_installer().await?;
    let current = get_installed_fuigo_version();
    let policy = config::VersionPolicy::resolve();
    let UpdatePlan::Install { target, .. } = fetch_update_plan(installer, update_config, &policy)
        .await
        .ok()?
    else {
        return None;
    };
    needs_update(
        &current,
        &target,
        &update_config.channel,
        installer_allows_downgrade(installer),
    )
    .unwrap_or(false)
    .then_some((installer, target))
    .filter(|(_, target)| auto_update_block(target).is_none())
}

/// Outcome of [`ensure_latest_on_disk`].
#[derive(Debug)]
pub struct EnsureLatestOutcome {
    /// Version this call downloaded and installed; `None` when the disk was already current (or there was no installer).
    pub installed: Option<String>,
    /// The running process differs from what is now on disk in the channel's update direction.
    /// The caller should relaunch onto the on-disk binary.
    pub relaunch_needed: bool,
}

/// The version this process last installed for an installer with no disk probe (npm); see [`ensure_latest_on_disk`].
static CONVERGED_TARGET: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// One leader auto-update pass: converge the on-disk install to the channel pointer, downloading **only** when the disk is actually behind it.
/// Then report whether the running process should relaunch onto the on-disk binary.
///
/// Unlike [`run_update`] this never uses the compiled-in version for the download decision.
/// A binary already installed by another process (TUI background download, explicit `fuigo update`) is reused as-is.
/// Reusing it stops the hourly re-download while a busy leader keeps deferring its relaunch.
///
/// [`disk_version_for_installer`] has no answer for npm-managed installs, Windows copy-based installs, and dev builds.
/// There the running process's version decides the download, and relaunch happens only after this pass installed something.
/// On Windows a busy leader therefore still re-downloads hourly; only the symlink layout can prove the disk is current without exec'ing the binary.
pub async fn ensure_latest_on_disk(update_config: &UpdateConfig) -> Result<EnsureLatestOutcome> {
    let mut outcome = EnsureLatestOutcome {
        installed: None,
        relaunch_needed: false,
    };
    let Some(installer) = get_installer().await else {
        return Ok(outcome);
    };
    heal_managed_install(installer).await;
    let allow_downgrade = installer_allows_downgrade(installer);
    let policy = config::VersionPolicy::resolve();
    let UpdatePlan::Install { target, .. } =
        fetch_update_plan(installer, update_config, &policy).await?
    else {
        return Ok(outcome);
    };

    let probe = disk_version_for_installer(installer);
    // Without a disk probe (npm), a busy leader that defers its relaunch would see its own old version on every pass and
    // reinstall the same target each cache TTL; remember what this process already installed.
    let no_probe = !installer_manages_bin_entrypoints(installer);
    let converged_here = no_probe
        .then(|| {
            CONVERGED_TARGET
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .filter(|v| *v == target)
        })
        .flatten();
    let effective_current = probe.clone().unwrap_or_else(get_installed_fuigo_version);
    if converged_here.is_none()
        && needs_update(
            &effective_current,
            &target,
            &update_config.channel,
            allow_downgrade,
        )
        .unwrap_or(false)
        && match auto_update_block(&target) {
            Some(block) => {
                tracing::warn!("{}", auto_update_block_notice(block, &target));
                false
            }
            None => true,
        }
    {
        run_install_script(
            installer,
            Some(&target),
            update_config,
            CliUpdateTrigger::LeaderConverge,
        )
        .await?;
        // The leader relaunches right after a successful converge and would die with the event still in flight
        // Failures keep it alive, so successes would under-report. The install is already done.
        fuigo_telemetry::session_ctx::drain_pending(fuigo_telemetry::session_ctx::CLI_DRAIN).await;
        outcome.installed = Some(target.clone());
        if no_probe && let Ok(mut converged) = CONVERGED_TARGET.lock() {
            *converged = Some(target.clone());
        }
    }

    // Relaunch when the running binary differs from what's on disk in the channel's update direction
    // This covers binaries installed by other processes, not just the install above
    // gh-release never relaunches DOWN (R110 U2): clients still running the newer version reject a lower leader and
    // would keep evicting it (Astra P110 r2 #1), so a leader keeps its version after an explicit `--force` downgrade
    let running = get_installed_fuigo_version();
    if let Some(disk_now) = probe
        .or_else(|| outcome.installed.clone())
        .or(converged_here)
    {
        outcome.relaunch_needed =
            needs_update(&running, &disk_now, &update_config.channel, allow_downgrade)
                .unwrap_or(false);
    }
    Ok(outcome)
}

/// Disk-version probe gated on the installer actually maintaining the
/// managed `~/.fuigo/bin/fuigo` symlink.
///
/// Only the internal (install.sh / CDN) and gh-release installers write that
/// symlink. npm manages its own global install, so a symlink left over from a previous internal install would LIE about the npm install's version.
/// A leftover symlink "newer" than the npm registry would make every updater report "already up to date" and silently suppress npm updates forever.
/// Unknown installers are treated like npm (no trustworthy disk version).
fn disk_version_for_installer(installer: &str) -> Option<String> {
    match installer {
        "internal" | "gh-release" => crate::version::installed_on_disk_version(),
        _ => None,
    }
}

fn env_installer() -> Option<&'static str> {
    if let Ok(v) = std::env::var("FUIGO_INSTALLER") {
        return match v.to_ascii_lowercase().as_str() {
            "npm" => Some("npm"),
            "internal" => Some("internal"),
            "gh-release" | "gh" => Some("gh-release"),
            _ => None,
        };
    }
    if std::env::var_os("FUIGO_MANAGED_BY_NPM").is_some() {
        return Some("npm");
    }
    if std::env::var_os("FUIGO_MANAGED_BY_INTERNAL").is_some() {
        return Some("internal");
    }
    if std::env::var_os("npm_config_user_agent").is_some() {
        return Some("npm");
    }
    None
}

/// The package manager behind a global install that is not npm's own: `FUIGO_GLOBAL_MANAGER` from the launcher
/// (`pnpm`, `yarn`, `bun` or `volta`; any other non-empty value but `npm` is `"other"`), else the manager's global
/// directory in this binary's path or, for the launcher's `~/.fuigo/bin/fuigo-<ver>`, in the package path its stamp records.
/// shortcut: path matching is by directory name only; the launcher's variable is the reliable source.
fn global_manager() -> Option<&'static str> {
    global_manager_from(
        std::env::var("FUIGO_GLOBAL_MANAGER").ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
    )
}

/// A global install another package manager owns; an explicit `FUIGO_INSTALLER` still wins (the operator said what this is).
pub fn other_manager_global() -> bool {
    std::env::var_os("FUIGO_INSTALLER").is_none() && global_manager().is_some()
}

/// `fuigo update --check` exits 1 for a failed check, except a manager-owned install: it has no registry of its own to
/// blame (a private or plain-http registry cannot be read), so it prints the reason and exits 0.
pub fn update_check_failed_fatally(status: &UpdateStatus) -> bool {
    status.error.is_some() && !(status.installer.is_none() && other_manager_global())
}

const CHECK_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn check_backoff_marker() -> std::path::PathBuf {
    fuigo_home().join("update-check-failed")
}

/// A failed registry check for a manager-owned install saves no version cache, so remember the failure for an hour.
fn check_backed_off() -> bool {
    std::fs::metadata(check_backoff_marker())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < CHECK_BACKOFF)
}

fn note_check_failed() {
    let marker = check_backoff_marker();
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(marker, b"");
}

/// Only the launcher's `FUIGO_GLOBAL_MANAGER`.
fn env_global_manager() -> Option<&'static str> {
    global_manager_from(std::env::var("FUIGO_GLOBAL_MANAGER").ok().as_deref(), None)
}

/// Record what the launcher says about this install in `config.toml` (under the config lock, only when it differs):
/// `installer = "npm"` for a global npm install, and the registry from `FUIGO_NPM_REGISTRY` when the launcher gives one.
/// A pnpm/yarn/bun/volta global, and a local or npx copy, write nothing.
pub async fn persist_env_installer() {
    if is_npm_local_copy()
        || global_manager().is_some()
        || std::env::var_os("FUIGO_INSTALLER").is_some()
        || std::env::var_os("FUIGO_MANAGED_BY_NPM").is_none()
    {
        return;
    }
    // A registry URL with credentials in it is never written to config.toml.
    let registry = std::env::var("FUIGO_NPM_REGISTRY")
        .ok()
        .map(|r| r.trim().to_string())
        .filter(|r| registry_safe_to_record(r));
    let cfg = config::load_config().await;
    let installer_differs = cfg.cli.installer.as_deref() != Some("npm");
    let registry_differs = registry
        .as_deref()
        .is_some_and(|r| cfg.cli.npm_registry.as_deref() != Some(r));
    if !installer_differs && !registry_differs {
        return;
    }
    let _ = config::update_config(|st| {
        st.cli.installer = Some("npm".to_string());
        if let Some(r) = &registry {
            st.cli.npm_registry = Some(r.clone());
        }
    })
    .await;
}

fn global_manager_from(env: Option<&str>, exe: Option<&std::path::Path>) -> Option<&'static str> {
    const MANAGERS: [&str; 4] = ["pnpm", "yarn", "bun", "volta"];
    if let Some(v) = env.map(str::trim).filter(|v| !v.is_empty()) {
        let v = v.to_ascii_lowercase();
        if v == "npm" {
            return None;
        }
        // An unknown manager is still not npm: never fall through to `npm i -g`.
        return Some(MANAGERS.into_iter().find(|m| *m == v).unwrap_or("other"));
    }
    let exe = exe?;
    manager_in_path(&exe.to_string_lossy()).or_else(|| {
        launcher_stamp_package_dir(
            exe,
            &fuigo_home().join("bin"),
            &get_installed_fuigo_version(),
        )
        .and_then(|dir| manager_in_path(&dir))
    })
}

fn manager_in_path(path: &str) -> Option<&'static str> {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    if path.contains("/pnpm/global/") || path.contains("/.pnpm/") {
        Some("pnpm")
    } else if path.contains("/.bun/install/global/") {
        Some("bun")
    } else if path.contains("/yarn/global/")
        || path.contains("/.yarn/global/")
        || path.contains("/yarn/data/global/")
    {
        Some("yarn")
    } else if path.contains("/.volta/tools/image/packages/") {
        Some("volta")
    } else {
        None
    }
}

/// The package bin dir the npm launcher recorded in `<home_bin>/.fuigo-npm-stamp` (`[version, dir, payload]`), when
/// this process runs from `home_bin` (the launcher's `fuigo-<ver>`, or the `fuigo.exe` copy on Windows) at that version.
fn launcher_stamp_package_dir(
    exe: &std::path::Path,
    home_bin: &std::path::Path,
    running_version: &str,
) -> Option<String> {
    if dunce::canonicalize(exe).ok()?.parent()? != dunce::canonicalize(home_bin).ok()? {
        return None;
    }
    let stamp = std::fs::read_to_string(home_bin.join(".fuigo-npm-stamp")).ok()?;
    let fields: Vec<serde_json::Value> = serde_json::from_str(&stamp).ok()?;
    // A stamp from another version's install says nothing about this binary.
    if fields.first()?.as_str()? != running_version {
        return None;
    }
    fields.get(1)?.as_str().map(str::to_string)
}

/// The install command of a pnpm/yarn/bun/volta global's manager; `None` for a manager we do not know.
fn other_manager_command(manager: &str, spec: &str) -> Option<String> {
    Some(match manager {
        "pnpm" => format!("pnpm add -g {spec}"),
        "yarn" => format!("yarn global add {spec}"),
        "bun" => format!("bun add -g {spec}"),
        "volta" => format!("volta install {spec}"),
        _ => return None,
    })
}

/// What `fuigo update` says for a pnpm/yarn/bun/volta global: that manager's own command, not `npm i -g`.
fn other_manager_update_hint(manager: &str, spec: &str) -> String {
    let Some(command) = other_manager_command(manager, spec) else {
        return format!(
            "Fuigo was installed with a package manager other than npm, so it does not update itself. \
             Update it with the package manager you installed it with ({spec})."
        );
    };
    format!(
        "Fuigo was installed with {manager}, so it is updated with {manager}, not npm. Run:\n  {command}"
    )
}

/// For a pnpm/yarn/bun/volta global: the release the update policy allows, read from the registry over HTTPS (never
/// npm), and whether it is newer than this process.
async fn other_manager_latest(update_config: &UpdateConfig) -> Result<(String, bool)> {
    let latest = crate::version::fetch_registry_version(
        &update_config.channel,
        update_config.npm_registry.as_deref(),
    )
    .await?;
    Ok(match plan_for(&config::VersionPolicy::resolve(), latest) {
        UpdatePlan::Install { target, .. } => {
            let newer = needs_update(
                &get_installed_fuigo_version(),
                &target,
                &update_config.channel,
                false,
            )
            .unwrap_or(false);
            (target, newer)
        }
        UpdatePlan::Skip { latest } | UpdatePlan::Unavailable { latest, .. } => (latest, false),
    })
}

fn other_manager_notice(manager: &str, current: &str, latest: &str) -> String {
    format!(
        "A new version of Fuigo is available: {current} -> {latest}\n{}",
        other_manager_update_hint(manager, &format!("fuigo@{latest}"))
    )
}

/// What `fuigo update` prints for a pnpm/yarn/bun/volta global (`None` for any other install): the update notice with
/// that manager's command, found without npm. Nothing is installed.
pub async fn other_manager_update_message(
    pinned_version: Option<&str>,
    update_config: &UpdateConfig,
) -> Option<String> {
    if !other_manager_global() {
        return None;
    }
    let manager = global_manager().unwrap_or_default();
    if pinned_version.is_some() {
        return Some(other_manager_update_hint(
            manager,
            &npm_install_spec(pinned_version, &update_config.channel),
        ));
    }
    let current = get_installed_fuigo_version();
    Some(match other_manager_latest(update_config).await {
        Ok((latest, true)) => other_manager_notice(manager, &current, &latest),
        Ok((_, false)) => format!("Already up to date ({current})."),
        Err(_) => {
            other_manager_update_hint(manager, &npm_install_spec(None, &update_config.channel))
        }
    })
}

/// Whether this process runs from a project-local or `npx` copy of the npm package.
///
/// The npm launcher marks only a GLOBAL install `FUIGO_MANAGED_BY_NPM` (see `fuigo-bootstrap.js`); any other copy gets
/// `FUIGO_NPM_LOCAL=1`. Such a copy has no business running `npm i -g`, repointing `~/.fuigo/bin/fuigo` or recording an
/// installer in `config.toml`, which belong to the user's global install, so it has no installer at all: automatic
/// updates are off and `fuigo update` explains how to update the local copy. An explicit `FUIGO_INSTALLER` still wins
/// (the operator said what this is).
pub fn is_npm_local_copy() -> bool {
    std::env::var_os("FUIGO_INSTALLER").is_none()
        && env_global_manager().is_none()
        && std::env::var_os("FUIGO_NPM_LOCAL").is_some_and(|v| !v.is_empty() && v != "0")
}

/// What `fuigo update` says in a local/npx copy.
const NPM_LOCAL_UPDATE_HINT: &str = "This copy of Fuigo was installed locally (in a project or via npx), so it does \
not update itself and leaves your global install alone. To update it, run `npm i fuigo@latest` in the project, or use \
`npx fuigo@latest`.";

pub async fn get_installer() -> Option<&'static str> {
    // A local copy, or a pnpm/yarn/bun/volta global (whatever config.toml says, a stale "npm" included), has no installer:
    // automatic updates never start npm, and `fuigo update` names that manager's command.
    if is_npm_local_copy() || other_manager_global() {
        return None;
    }
    if let Some(i) = env_installer() {
        return Some(i);
    }
    let cfg = config::load_config().await;
    match cfg.cli.installer.as_deref() {
        Some("npm") => Some("npm"),
        Some("gh-release") => Some("gh-release"),
        Some(_) => Some("internal"),
        // A wiped config must not reclassify an npm install as internal:
        // that re-enables downgrades and updates npm never sees.
        None if path_resolves_to_npm_entry() => Some("npm"),
        None => Some("internal"),
    }
}

/// The npm entry links to a binary inside the package, so the running
/// executable's real path names the installer.
fn path_resolves_to_npm_entry() -> bool {
    std::env::current_exe()
        .and_then(|exe| dunce::canonicalize(&exe))
        .is_ok_and(|exe| is_under_node_modules(&exe))
}

fn is_under_node_modules(exe: &std::path::Path) -> bool {
    exe.components().any(|c| c.as_os_str() == "node_modules")
}

fn needs_update(current: &str, target: &str, channel: &str, allow_downgrade: bool) -> Option<bool> {
    let current = semver::Version::parse(current).ok()?;
    let target = semver::Version::parse(target).ok()?;
    match channel {
        // NOTE: With the 0.2.X versioning scheme, all versions are plain semver (no pre-release suffix)
        // The pre-release checks in this match are dead code but kept as a safety net
        "stable" | "enterprise" => {
            if !target.pre.is_empty() {
                tracing::warn!(
                    %current, %target,
                    channel = %channel,
                    "stable/enterprise channel received pre-release candidate, rejecting"
                );
                return Some(false);
            }
            if !current.pre.is_empty() {
                return Some(true);
            }
        }
        "alpha" => {}
        _ => return None,
    }
    Some(if allow_downgrade {
        target != current
    } else {
        target > current
    })
}

/// Returns `true` for installer backends whose version source is an authoritative channel pointer (managed by Ferrox Labs directly).
/// For those a pointer rollback is intentional and should trigger a client downgrade.
/// Returns `false` for backends like npm where stale corporate registries/proxies can return arbitrarily old versions.
/// Returns `false` for gh-release (R110 U2): its "latest" is derived from the release list, not set as a pointer, so a
/// release that disappears or an older line released later must never move an automatic update down.
/// An explicit `fuigo update --force` still can (see [`installer_allows_forced_downgrade`]).
///
/// Users who installed via `install.sh` are classified as `"internal"` by `get_installer()`, so they also get rollback support.
fn installer_allows_downgrade(installer: &str) -> bool {
    match installer {
        "internal" => true,
        "gh-release" | "npm" => false,
        _ => false,
    }
}

/// Whether an explicit `fuigo update --force` may install a latest release that is LOWER than what is on disk.
/// npm never (stale registries); the internal pointer and gh-release yes, because the user asked for it.
fn installer_allows_forced_downgrade(installer: &str) -> bool {
    matches!(installer, "internal" | "gh-release")
}

#[derive(Debug, Clone)]
pub struct UpdateAvailable {
    /// The latest version string (e.g. "0.1.200").
    pub latest_version: String,
    /// `Some` for a pnpm/yarn/bun/volta global: that manager's command. Nothing is installed; the TUI shows the command.
    pub manual_command: Option<String>,
}

/// Outcome of [`check_update_background`].
pub struct BackgroundUpdateCheck {
    /// `Some` when the *running* binary is older than the channel pointer; drives the in-TUI restart hint regardless of who downloads the binary.
    pub update: Option<UpdateAvailable>,
    /// Handle to the background `fuigo update` child, `Some` only when a download was actually started (the on-disk install was behind the pointer).
    /// The TUI parks this and `wait()`s on it at quit-for-update time instead of spawning a second downloader.
    pub download: Option<tokio::process::Child>,
}

impl BackgroundUpdateCheck {
    fn none() -> Self {
        Self {
            update: None,
            download: None,
        }
    }
}

/// Check for available updates without blocking the TUI startup.
///
/// Sets [`BackgroundUpdateCheck::update`] when the running binary is older than the channel pointer.
/// If `auto_update` is enabled **and the on-disk install is also behind the pointer**, kicks off a download (a detached `fuigo update` child).
/// The new binary is then ready when the user quits and relaunches.
/// When another process (an earlier TUI, the leader's hourly checker) already put the target version on disk, no download is started.
/// Only the restart hint is shown.
pub async fn check_update_background(update_config: &UpdateConfig) -> BackgroundUpdateCheck {
    let Some(installer) = get_installer().await else {
        return other_manager_background_update(update_config).await;
    };

    heal_managed_install(installer).await;

    if is_version_cache_fresh().await {
        return BackgroundUpdateCheck::none();
    }

    let current_config = config::load_config().await;
    if current_config.cli.auto_update == Some(false) {
        return BackgroundUpdateCheck::none();
    }

    let current_version = get_installed_fuigo_version();
    let policy = config::VersionPolicy::resolve();
    let target_version = match fetch_update_plan(installer, update_config, &policy).await {
        Ok(UpdatePlan::Install { target, .. }) => target,
        Ok(UpdatePlan::Skip { .. } | UpdatePlan::Unavailable { .. }) | Err(_) => {
            return BackgroundUpdateCheck::none();
        }
    };

    let allow_downgrade = installer_allows_downgrade(installer);
    if !needs_update(
        &current_version,
        &target_version,
        &update_config.channel,
        allow_downgrade,
    )
    .unwrap_or(false)
    {
        let stable_ptr = try_fetch_stable_pointer().await;
        write_version_cache(&target_version, stable_ptr.as_deref()).await;
        return BackgroundUpdateCheck::none();
    }

    // Only download when the on-disk install is behind the pointer
    // The running process being stale (checked above) just means "show the restart hint"
    // The quit-for-update path's `fuigo update` child resolves to "Already up to date" against the same disk state
    // Gated on the installer maintaining the managed symlink
    // For npm a leftover symlink would wrongly suppress the download (see `disk_version_for_installer`)
    let disk_needs_download = match disk_version_for_installer(installer) {
        Some(disk) => needs_update(
            &disk,
            &target_version,
            &update_config.channel,
            allow_downgrade,
        )
        .unwrap_or(true),
        None => true,
    };

    // Kick off a non-blocking download so the binary is ready when the user restarts (or accepts the in-TUI restart prompt)
    let blocked = if disk_needs_download {
        auto_update_block(&target_version)
    } else {
        None
    };
    if let Some(block) = blocked {
        tracing::warn!("{}", auto_update_block_notice(block, &target_version));
        if block == AutoUpdateBlock::FailedToStart {
            return BackgroundUpdateCheck::none();
        }
    }
    let download = if disk_needs_download && blocked.is_none() {
        match run_update_subcommand(UpdateRunMode::NonBlocking, CliUpdateTrigger::AutoBackground)
            .await
        {
            Ok(child) => child,
            Err(e) => {
                tracing::warn!("Background update download failed to start: {e}");
                None
            }
        }
    } else {
        tracing::info!(
            target_version = %target_version,
            "Background update: target already on disk, skipping download"
        );
        None
    };

    BackgroundUpdateCheck {
        update: Some(UpdateAvailable {
            latest_version: target_version,
            manual_command: None,
        }),
        download,
    }
}

/// The startup check for a pnpm/yarn/bun/volta global: once per cache window, tell the TUI the manager's command.
async fn other_manager_background_update(update_config: &UpdateConfig) -> BackgroundUpdateCheck {
    if !other_manager_global() || is_version_cache_fresh().await || check_backed_off() {
        return BackgroundUpdateCheck::none();
    }
    let cli = config::load_config().await.cli;
    if cli.auto_update == Some(false) {
        return BackgroundUpdateCheck::none();
    }
    let Ok((latest, newer)) = other_manager_latest(update_config).await else {
        note_check_failed();
        return BackgroundUpdateCheck::none();
    };
    let stable_ptr = try_fetch_stable_pointer().await;
    write_version_cache(&latest, stable_ptr.as_deref()).await;
    let manual_command = other_manager_command(
        global_manager().unwrap_or_default(),
        &format!("fuigo@{latest}"),
    );
    if !newer
        || manual_command.is_none()
        || cli.dismissed_version.as_deref() == Some(latest.as_str())
    {
        return BackgroundUpdateCheck::none();
    }
    BackgroundUpdateCheck {
        update: Some(UpdateAvailable {
            latest_version: latest,
            manual_command,
        }),
        download: None,
    }
}

/// Returns Ok(true) if a blocking update ran; otherwise Ok(false).
pub async fn run_update_if_available(
    run_mode: UpdateRunMode,
    interactive: bool,
    trigger: CliUpdateTrigger,
    update_config: &UpdateConfig,
) -> Result<bool> {
    let Some(inst) = get_installer().await else {
        // A pnpm/yarn/bun/volta global is only told, once per cache window; its own manager installs.
        if other_manager_global() && !is_version_cache_fresh().await && !check_backed_off() {
            let cli = config::load_config().await.cli;
            if cli.auto_update == Some(false) {
                return Ok(false);
            }
            match other_manager_latest(update_config).await {
                Err(_) => note_check_failed(),
                Ok((latest, newer)) => {
                    let stable_ptr = try_fetch_stable_pointer().await;
                    write_version_cache(&latest, stable_ptr.as_deref()).await;
                    if newer && cli.dismissed_version.as_deref() != Some(latest.as_str()) {
                        fuigo_tty_utils::cli_eprintln!(
                            "{}",
                            other_manager_notice(
                                global_manager().unwrap_or_default(),
                                &get_installed_fuigo_version(),
                                &latest
                            )
                        );
                    }
                }
            }
        }
        return Ok(false);
    };

    heal_managed_install(inst).await;

    if is_version_cache_fresh().await {
        return Ok(false);
    }

    let current_config = config::load_config().await;

    if current_config.cli.auto_update == Some(false) {
        return Ok(false);
    }

    // Resolve effective auto_update: None defaults to true (first-run).
    let auto_update = current_config.cli.auto_update.unwrap_or(true);

    if current_config.cli.auto_update.is_none()
        && let Err(e) = config::update_config(|st| {
            if st.cli.auto_update.is_none() {
                st.cli.auto_update = Some(true);
            }
        })
        .await
    {
        tracing::warn!("Failed to save auto-update setting: {}", e);
    }

    let current_version = get_installed_fuigo_version();
    let policy = config::VersionPolicy::resolve();
    // Don't write version.json here
    // Only cache after confirming no update is needed or after a successful install
    // Otherwise a failed background download would suppress retries for the TTL window
    let latest_version = match fetch_update_plan(inst, update_config, &policy).await {
        Ok(UpdatePlan::Install { target, .. }) => target,
        Ok(UpdatePlan::Skip { .. } | UpdatePlan::Unavailable { .. }) | Err(_) => return Ok(false),
    };
    if !needs_update(
        &current_version,
        &latest_version,
        &update_config.channel,
        installer_allows_downgrade(inst),
    )
    .unwrap_or(false)
    {
        let stable_ptr = try_fetch_stable_pointer().await;
        write_version_cache(&latest_version, stable_ptr.as_deref()).await;
        return Ok(false);
    }

    let channel_label = format!(" [{}]", update_config.channel);
    if auto_update && let Some(block) = auto_update_block(&latest_version) {
        fuigo_tty_utils::cli_eprintln!("{}", auto_update_block_notice(block, &latest_version));
        return Ok(false);
    }
    if auto_update {
        fuigo_tty_utils::cli_eprintln!(
            "A new version of Fuigo is available: {} -> {}{}",
            fuigo_tty_utils::untrusted(&current_version),
            fuigo_tty_utils::untrusted(&latest_version),
            fuigo_tty_utils::untrusted(&channel_label)
        );
        if interactive {
            if let Err(e) = run_update_subcommand(run_mode, trigger).await {
                fuigo_tty_utils::cli_eprintln!("Update failed: {}", fuigo_tty_utils::untrusted(&e));
            } else if matches!(run_mode, UpdateRunMode::Blocking) {
                return Ok(true);
            } else {
                fuigo_tty_utils::cli_eprintln!("{}", MSG_AUTO_UPDATE_BACKGROUND);
                return Ok(false);
            }
        } else if let Err(e) = run_update_subcommand(run_mode, trigger).await {
            fuigo_tty_utils::cli_eprintln!("Update failed: {}", fuigo_tty_utils::untrusted(&e));
        } else if matches!(run_mode, UpdateRunMode::Blocking) {
            return Ok(true);
        }
        return Ok(false);
    } else {
        if current_config
            .cli
            .dismissed_version
            .as_deref()
            .is_some_and(|v| v == latest_version)
        {
            return Ok(false);
        }
        fuigo_tty_utils::cli_eprintln!(
            "A new version of Fuigo is available: {} -> {}{}",
            fuigo_tty_utils::untrusted(&current_version),
            fuigo_tty_utils::untrusted(&latest_version),
            fuigo_tty_utils::untrusted(&channel_label)
        );
        if interactive {
            fuigo_tty_utils::cli_eprintln!("{}", PROMPT_UPDATE_NOW);
            let mut line = String::new();
            if io::stdin().read_line(&mut line).is_ok() {
                let ans = line.trim().to_ascii_lowercase();
                if ans.is_empty() || ans == "y" || ans == "yes" {
                    // Accepting the prompt is consent, whatever the caller was
                    if let Err(e) =
                        run_update_subcommand(run_mode, CliUpdateTrigger::UserCommand).await
                    {
                        fuigo_tty_utils::cli_eprintln!(
                            "Update failed: {}",
                            fuigo_tty_utils::untrusted(&e)
                        );
                    } else if matches!(run_mode, UpdateRunMode::Blocking) {
                        return Ok(true);
                    } else {
                        fuigo_tty_utils::cli_eprintln!("{}", MSG_AUTO_UPDATE_BACKGROUND);
                        return Ok(false);
                    }
                } else if ans == "d" || ans == "dismiss" {
                    let dismissed = latest_version.clone();
                    if let Err(e) = config::update_config(|st| {
                        st.cli.dismissed_version = Some(dismissed.clone());
                    })
                    .await
                    {
                        tracing::warn!("Failed to save dismissed version: {}", e);
                    }
                }
            }
        } else {
            fuigo_tty_utils::cli_eprintln!("{}", MSG_RUN_UPDATE_MANUAL);
        }
    }
    Ok(false)
}

/// Launch "fuigo update" in blocking or non-blocking mode.
///
/// `NonBlocking` mode returns the spawned child's handle.
/// The TUI's quit-for-update path `wait()`s on that in-flight download instead of spawning a second downloader.
/// Dropping the handle does not kill the child (`kill_on_drop` is off), so callers that don't care can ignore it.
/// `Blocking` mode returns `None`.
async fn run_update_subcommand(
    run_mode: UpdateRunMode,
    trigger: CliUpdateTrigger,
) -> Result<Option<tokio::process::Child>> {
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(exe);
    // One trigger representation end to end: the enum crosses the process boundary as --trigger=<value> (FromStr on the other side)
    cmd.arg("update");
    cmd.arg(format!("--trigger={}", trigger.as_str()));
    // Hand the resolved telemetry mode to the child, which cannot see the remote-settings layer (requirement pins still beat env)
    // None at the startup spawns: they run before the settings prefetch, when this process knows no more than the child
    // Waiting would let telemetry delay an update
    if let Some(mode) = fuigo_telemetry::client::current_mode() {
        cmd.env("FUIGO_TELEMETRY_ENABLED", mode.to_string());
    }
    match run_mode {
        UpdateRunMode::Blocking => {
            // stderr must be null, not piped: `.status()` does not drain
            // pipes, so if the child writes more than the OS pipe buffer
            // (~16 KB macOS / ~64 KB Linux) to stderr (e.g. download
            // progress bars), the child blocks on the write while the
            // parent blocks on waitpid — deadlocking both processes.
            // With `panic = "abort"`, the blocked child eventually
            // receives SIGABRT.
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                // inherit, not piped: the TUI is already restored so the parent's stderr fd is a normal terminal
                // inherit lets the child's diagnostic output reach the user
                // With piped stderr, `status()` would immediately close the read end
                // The child then hits EPIPE and panics, which is SIGABRT (signal 6) under panic=abort
                .stderr(Stdio::inherit());
            // No detach: the child must stay in the foreground process group so Ctrl+C cancels it with the parent
            // The atomic install protocol makes mid-download kills safe
            let status = cmd.status().await?;
            if !status.success() {
                anyhow::bail!("fuigo update failed with {}", status);
            }
            Ok(None)
        }
        UpdateRunMode::NonBlocking => {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // Detach means a new session (Ctrl+C isolation), not handle abandonment: the child is still ours to wait() on
            fuigo_tools::util::detach_command(&mut cmd);
            #[allow(clippy::disallowed_methods)] // the caller owns the returned handle
            let child = cmd.spawn()?;
            Ok(Some(child))
        }
    }
}

/// Resolve the fuigo binary path for re-execution after an update.
///
/// `current_exe()` resolves symlinks via `/proc/self/exe` (see proc(5)), so it returns the old versioned target after a symlink swap.
/// Prefer `~/.fuigo/bin/fuigo` which always points to the latest version.
fn resolve_restart_exe() -> Result<std::path::PathBuf> {
    let canonical = fuigo_application();
    if canonical.exists() {
        return Ok(canonical);
    }
    Ok(std::env::current_exe()?)
}

/// Restart fuigo with the original command-line arguments to pick up the update.
pub fn restart_fuigo() -> Result<()> {
    let exe = resolve_restart_exe()?;
    let mut cmd = Command::new(exe);
    for arg in std::env::args_os().skip(1) {
        cmd.arg(arg);
    }
    cmd.env_clear();
    cmd.envs(std::env::vars_os().filter(|(k, _)| k != "FUIGO_AUTO_UPDATE"));
    fuigo_tty_utils::cli_eprintln!("Restarting Fuigo...");

    // Use exec on Unix to replace the current process, avoiding stdio issues when the parent exits
    // On Windows, fall back to spawn and exit
    #[cfg(unix)]
    {
        // Flush output before exec to ensure messages are visible
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        let err = cmd.exec();
        // exec only returns if there was an error
        anyhow::bail!("Failed to exec: {}", err);
    }

    #[cfg(not(unix))]
    {
        // Flush output before exit to ensure messages are visible
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        #[allow(clippy::disallowed_methods)] // the relaunched CLI replaces this process
        let _ = cmd.spawn()?;
        std::process::exit(0);
    }
}

pub async fn run_install_script(
    installer: &str,
    target: Option<&str>,
    update_config: &UpdateConfig,
    trigger: CliUpdateTrigger,
) -> Result<()> {
    // An automatic check must not retry a version that just failed to start on this machine.
    if !matches!(trigger, CliUpdateTrigger::UserCommand)
        && let Some(version) = target
        && auto_update_block_for(false, latched_start_failure().as_deref(), version).is_some()
    {
        anyhow::bail!(auto_update_block_notice(
            AutoUpdateBlock::FailedToStart,
            version
        ));
    }
    // What's on disk is being replaced, not this (possibly stale) process's version; npm has no trustworthy disk version, so it falls back
    let from_version =
        disk_version_for_installer(installer).unwrap_or_else(get_installed_fuigo_version);
    let started = Instant::now();
    // Internal reports the version it actually activated; npm/gh-release resolve their own artifact, so the requested target stands in
    let result: Result<Option<String>> = match installer {
        "npm" if other_manager_global() => Err(anyhow::anyhow!(
            "{}",
            other_manager_update_hint(
                global_manager().unwrap_or_default(),
                &npm_install_spec(target, &update_config.channel)
            )
        )),
        "npm" => {
            // An automatic check must not re-run a ~150 MB npm install for a version whose setup step just failed.
            if !matches!(trigger, CliUpdateTrigger::UserCommand)
                && let Some(version) = target
                && setup_failed_recently(version)
            {
                tracing::warn!(
                    version,
                    "skipping npm update: the setup step of this version failed recently"
                );
                Err(anyhow::anyhow!(
                    "not reinstalling fuigo@{version}: its setup step failed recently (run `fuigo update` to retry)"
                ))
            } else {
                install_npm_checked(
                    target,
                    &update_config.channel,
                    update_config.npm_registry.as_deref(),
                    crate::version::NPM_VIEW_TIMEOUT,
                    NPM_INSTALL_TIMEOUT,
                )
                .await
                .map(|()| None)
            }
        }
        "gh-release" => install_gh_release(target).await.map(|()| None),
        _ => install_internal(target, update_config).await.map(Some),
    };
    // Measured before the success-only cache sweep, so the sweep cannot inflate success durations
    let duration_ms = started.elapsed().as_millis() as u64;
    if result.is_ok() {
        remove_stale_models_cache().await;
    }
    let (outcome, error_kind) = match &result {
        Ok(_) => (CliUpdateOutcome::Success, None),
        Err(e) => (CliUpdateOutcome::Failed, Some(classify_install_error(e))),
    };
    let to_version = match &result {
        Ok(Some(installed)) => Some(installed.clone()),
        _ => target.map(str::to_string),
    };
    fuigo_telemetry::session_ctx::log_event(CliUpdate {
        outcome,
        trigger,
        from_version,
        to_version,
        channel: CliUpdateChannel::from_channel_str(&update_config.channel),
        installer: CliUpdateInstaller::from_installer_str(installer),
        platform: platform_label(),
        rosetta: running_under_rosetta_on_apple_silicon(),
        duration_ms,
        error_kind,
    });
    result.map(|_| ()).map_err(|e| {
        anyhow::anyhow!(
            "Auto-update failed: {:#}\n\n{}",
            e,
            reinstall_hint(installer, &update_config.channel)
        )
    })
}

/// Detect the platform (os, arch) to download binaries for.
///
/// Arch is the compile-time arch with one correction: an x86_64 build on an Apple Silicon host (Rosetta) selects `aarch64`.
/// Every update path converges to the native build instead of perpetuating the translated one.
/// That covers interactive `fuigo update`, background `--auto` children, the leader's hourly converge, and forced minimum-version installs.
/// This mirrors install.sh's `hw.optional.arm64` probe.
/// Without it, a lingering x86_64 process would reinstall x86_64 right over a fresh native install.
pub(crate) fn detect_platform() -> Result<(&'static str, &'static str)> {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        anyhow::bail!("Unsupported OS");
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        anyhow::bail!("Unsupported architecture");
    };
    Ok((
        os,
        corrected_arch(os, arch, running_under_rosetta_on_apple_silicon()),
    ))
}

/// Age past which a leftover `.tmp` download file or freshly-renamed versioned binary counts as abandoned (crashed or killed updater).
/// `cleanup_old_downloads` sweeps files older than this.
/// An hour is generous compared to the longest plausible download.
/// The per-request budget is [`DOWNLOAD_REQUEST_TIMEOUT`] and the leader's check-and-download pass matches it.
/// So a concurrent updater's in-flight or just-landed file is never deleted out from under it.
pub(crate) const STALE_TMP_AGE: Duration = Duration::from_secs(60 * 60);

/// Total timeout for a CLI artifact download request (including body).
/// Tighter budgets abort slow-link transfers mid-body and restart them from zero.
const DOWNLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);

fn download_client() -> reqwest::Result<fuigo_extra_ca::public_download::PublicDownloadClient> {
    fuigo_extra_ca::public_download::PublicDownloadClient::new(DOWNLOAD_REQUEST_TIMEOUT)
}

/// Unique temp path for an in-flight download of `dest`.
///
/// Two updaters may race in the same instant; that residual race is accepted instead of taking a lock.
/// The unique name means neither racer can rename the other's half-written temp file into place.
/// Leftovers older than [`STALE_TMP_AGE`] are swept by `cleanup_old_downloads`.
fn tmp_download_path(dest: &std::path::Path) -> std::path::PathBuf {
    unique_temp_sibling(dest, "tmp")
}

/// Unique temp path `<base>.{pid}-{seq}.{ext}`, appended to the full name.
/// A versioned base like `fuigo-0.1.181` would collide via `with_extension`, which treats everything after the last dot as the extension.
/// The PID and a per-process counter keep racing updaters from clobbering each other.
pub(crate) fn unique_temp_sibling(base: &std::path::Path, ext: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = base
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(
        ".{}-{}.{ext}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    base.with_file_name(name)
}

/// Set `+x` on the temp file before renaming onto `dest`, so a concurrent same-version installer never execs `dest` while it is still 0644.
async fn publish_downloaded_artifact(tmp: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755)).await?;
    }
    tokio::fs::rename(tmp, dest).await?;
    Ok(())
}

/// Files smaller than this are not worth fragmenting across parallel chunks.
const PARALLEL_DOWNLOAD_MIN_BYTES: u64 = 16 * 1024 * 1024;

/// Pick chunk count from file size: 1 chunk per 16 MiB, capped at 8.
fn parallel_chunk_count(size: u64) -> u64 {
    let size_mb = size / (1024 * 1024);
    (size_mb / 16).clamp(1, 8)
}

/// Try a parallel byte-range download to `dest`.
/// Returns Err when the server doesn't advertise a Content-Length, the file is too small to split, the range request is rejected, or a chunk fails.
/// The caller is expected to fall back to a single-connection download on Err.
async fn try_parallel_download(
    url: &str,
    dest: &std::path::Path,
    with_progress: bool,
) -> Result<()> {
    let client = download_client()?;

    let head = client.head(url).await?;
    if !head.status().is_success() {
        anyhow::bail!("HEAD failed: HTTP {}", head.status());
    }
    let size = head
        .content_length()
        .ok_or_else(|| anyhow::anyhow!("response missing Content-Length"))?;
    if size < PARALLEL_DOWNLOAD_MIN_BYTES {
        anyhow::bail!("file too small for parallel download ({} bytes)", size);
    }

    let n_chunks = parallel_chunk_count(size);
    if n_chunks < 2 {
        anyhow::bail!(
            "file size yields {} chunk(s); not worth parallelizing",
            n_chunks
        );
    }
    let chunk_size = size.div_ceil(n_chunks);

    let pb = if with_progress {
        let pb = ProgressBar::new(size);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("  {bar:30.cyan/dim} {bytes}/{total_bytes} ({eta})")
                .unwrap()
                .progress_chars("━╸─"),
        );
        Some(pb)
    } else {
        None
    };

    let tmp = tmp_download_path(dest);
    // Pre-allocate so each task can seek and write to its own range concurrently
    // One spawn_blocking call costs one blocking-pool hop; separate tokio::fs calls would each cost their own
    let tmp_for_alloc = tmp.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let f = std::fs::File::create(&tmp_for_alloc)?;
        f.set_len(size)?;
        Ok(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("blocking pre-allocate task panicked: {e}"))??;

    let tasks = (0..n_chunks).map(|i| {
        let start = i * chunk_size;
        let end = std::cmp::min(start + chunk_size, size) - 1;
        let url = url.to_string();
        let tmp = tmp.clone();
        let client = client.clone();
        let pb = pb.clone();
        async move { download_range(&client, &url, &tmp, start, end, pb.as_ref()).await }
    });
    let result = futures::future::try_join_all(tasks).await;

    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    match result {
        Ok(_) => {
            publish_downloaded_artifact(&tmp, dest).await?;
            Ok(())
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}

/// Fetch bytes `[start, end]` (inclusive) of `url` and write them at `start` in `dest`.
/// Errors if the server doesn't return `206 Partial Content`.
///
/// Streams from the network into a `Vec<u8>` so progress ticks smoothly as bytes arrive.
/// A single `spawn_blocking` per chunk then does the open, seek, and write_all in `std::fs`.
/// This avoids the per-write hop into tokio's blocking pool that `tokio::fs::File::write_all` performs on every ~8 KiB Bytes item.
async fn download_range(
    client: &fuigo_extra_ca::public_download::PublicDownloadClient,
    url: &str,
    dest: &std::path::Path,
    start: u64,
    end: u64,
    progress: Option<&ProgressBar>,
) -> Result<()> {
    let resp = client.get_range(url, start, end).await?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        anyhow::bail!("range request rejected: HTTP {}", resp.status());
    }
    let mut buf = Vec::with_capacity((end - start + 1) as usize);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if let Some(pb) = progress {
            pb.inc(chunk.len() as u64);
        }
        buf.extend_from_slice(&chunk);
    }
    let dest = dest.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&dest)?;
        f.seek(SeekFrom::Start(start))?;
        f.write_all(&buf)?;
        Ok(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("blocking write task panicked: {e}"))??;
    Ok(())
}

/// Download a file from `url` to `dest` with a terminal progress bar.
///
/// If the server provides a `Content-Length` header, a determinate bar is shown with bytes downloaded, total size, and ETA.
/// Otherwise a spinner with a byte counter is used as a fallback.
#[doc(hidden)]
pub async fn download_with_progress(url: &str, dest: &std::path::Path) -> Result<()> {
    // Try parallel byte-range first
    // Falls through to single-connection on any failure (HEAD missing Content-Length, ranges rejected, partial-fetch error)
    match try_parallel_download(url, dest, true).await {
        Ok(()) => return Ok(()),
        Err(e) => {
            tracing::debug!("parallel download failed, falling back to single connection: {e}")
        }
    }

    let client = download_client()?;
    let resp = client.get(url).await?;

    if !resp.status().is_success() {
        anyhow::bail!("Download failed: HTTP {}", resp.status());
    }

    let total_size = resp.content_length();

    let pb = if let Some(size) = total_size {
        let pb = ProgressBar::new(size);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("  {bar:30.cyan/dim} {bytes}/{total_bytes} ({eta})")
                .unwrap()
                .progress_chars("━╸─"),
        );
        pb
    } else {
        let pb = ProgressBar::new_spinner();
        pb.set_style(
            ProgressStyle::default_spinner()
                .template("  {spinner:.cyan} {bytes} downloaded")
                .unwrap(),
        );
        pb.enable_steady_tick(Duration::from_millis(100));
        pb
    };

    // Stream to a temp file, then rename atomically
    let tmp = tmp_download_path(dest);
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        pb.inc(chunk.len() as u64);
    }
    file.flush().await?;
    drop(file);

    pb.finish_and_clear();

    publish_downloaded_artifact(&tmp, dest).await?;
    Ok(())
}

/// Download a file silently (no progress bar).
#[doc(hidden)]
pub async fn download_silent(url: &str, dest: &std::path::Path) -> Result<()> {
    match try_parallel_download(url, dest, false).await {
        Ok(()) => return Ok(()),
        Err(e) => {
            tracing::debug!("parallel download failed, falling back to single connection: {e}")
        }
    }

    let client = download_client()?;
    let resp = client.get(url).await?;

    if !resp.status().is_success() {
        anyhow::bail!("Download failed: HTTP {}", resp.status());
    }

    let tmp = tmp_download_path(dest);
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);

    publish_downloaded_artifact(&tmp, dest).await?;
    Ok(())
}

/// Delete `~/.fuigo/models_cache.json` after a successful update.
///
/// The cache embeds the binary version, so the new binary would treat it as a miss anyway.
/// Removing it eagerly avoids a wasted disk read and deserialize on first launch.
async fn remove_stale_models_cache() {
    let cache = fuigo_home().join("models_cache.json");
    match tokio::fs::remove_file(&cache).await {
        Ok(()) => tracing::debug!("removed stale models_cache.json after update"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::debug!("failed to remove stale models cache: {e}"),
    }
}

/// Remove the stale `fuigo-pager` symlink/binary from `~/.fuigo/bin/` left by
/// older installations that shipped a separate pager binary.
async fn remove_stale_pager(bin_dir: &std::path::Path) {
    let name = if cfg!(windows) {
        "fuigo-pager.exe"
    } else {
        "fuigo-pager"
    };
    let link = bin_dir.join(name);
    if link.exists() || link.is_symlink() {
        let _ = tokio::fs::remove_file(&link).await;
    }
}

async fn download_plain(url: &str, dest: &std::path::Path, with_progress: bool) -> Result<()> {
    if with_progress {
        download_with_progress(url, dest).await
    } else {
        download_silent(url, dest).await
    }
}

#[derive(Clone, Copy)]
enum Codec {
    Zstd,
    Gzip,
}

// Cap decode output so a crafted or corrupt archive cannot expand unbounded and fill the disk
// A real CLI binary is ~170 MiB; 512 MiB leaves 3x headroom
const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;

async fn download_and_decode(
    url: &str,
    dest: &std::path::Path,
    codec: Codec,
    with_progress: bool,
) -> Result<()> {
    let comp_tmp = tmp_download_path(dest);
    if let Err(e) = download_plain(url, &comp_tmp, with_progress).await {
        let _ = tokio::fs::remove_file(&comp_tmp).await;
        return Err(e);
    }

    let bin_tmp = tmp_download_path(dest);
    let (comp_in, bin_out) = (comp_tmp.clone(), bin_tmp.clone());
    let decoded = tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Read as _;
        let src = std::fs::File::open(&comp_in)
            .with_context(|| format!("open compressed download {}", comp_in.display()))?;
        let decoder: Box<dyn std::io::Read> = match codec {
            Codec::Zstd => {
                Box::new(zstd::stream::read::Decoder::new(src).context("init zstd decoder")?)
            }
            Codec::Gzip => Box::new(flate2::read::GzDecoder::new(src)),
        };
        let mut out = std::fs::File::create(&bin_out)
            .with_context(|| format!("create decoded binary {}", bin_out.display()))?;
        let mut capped = decoder.take(MAX_DECODED_BYTES + 1);
        let written = std::io::copy(&mut capped, &mut out).context("decode")?;
        if written > MAX_DECODED_BYTES {
            anyhow::bail!("decoded artifact exceeds the {MAX_DECODED_BYTES}-byte cap");
        }
        Ok(())
    })
    .await;
    let _ = tokio::fs::remove_file(&comp_tmp).await;

    match decoded {
        Ok(Ok(())) => publish_downloaded_artifact(&bin_tmp, dest).await,
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_file(&bin_tmp).await;
            Err(e)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&bin_tmp).await;
            Err(anyhow::anyhow!("decode task panicked: {e}"))
        }
    }
}

/// Object-name candidates in fetch order; on Windows the `.exe` name comes first.
fn cli_object_candidates(object_name: &str, windows: bool) -> Vec<String> {
    if windows {
        vec![format!("{object_name}.exe"), object_name.to_string()]
    } else {
        vec![object_name.to_string()]
    }
}

/// Download a CLI object from GCS, preferring a `.zst`/`.gz` sidecar over the plain object.
async fn download_cli_artifact_from_gcs(
    gcs_base_url: &str,
    object_name: &str,
    dest: &std::path::Path,
    with_progress: bool,
) -> Result<()> {
    let base = gcs_base_url.trim_end_matches('/');
    let names = cli_object_candidates(object_name, cfg!(windows));

    let mut last_err = None;
    for name in &names {
        for (suffix, codec) in [("zst", Codec::Zstd), ("gz", Codec::Gzip)] {
            let url = format!("{base}/{name}.{suffix}");
            match download_and_decode(&url, dest, codec, with_progress).await {
                Ok(()) => return Ok(()),
                Err(e) => tracing::debug!("compressed {name}.{suffix} unusable, trying next: {e}"),
            }
        }
        match download_plain(&format!("{base}/{name}"), dest, with_progress).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no artifact at {base}/{object_name}")))
}

/// Returns the version that was actually activated.
async fn install_internal(target: Option<&str>, update_config: &UpdateConfig) -> Result<String> {
    let bases = crate::version::cli_base_urls();
    let base_refs: Vec<&str> = bases.iter().map(String::as_str).collect();
    install_internal_from_bases(target, update_config, &base_refs).await
}

/// Try the base-dependent install phase ([`download_verified_from_base`]:
/// version resolution, download, smoke test) against each base URL in turn,
/// falling through to the next on any failure. Used to keep installs working
/// when the primary CDN endpoint (Cloudflare) is unreachable but the fallback
/// (direct GCS) still resolves.
///
/// Download-phase side effects (download dir creation, binary fetch) are
/// idempotent, so retrying with a different base after a partial failure is
/// safe. Smoke-test failures ([`SmokeTestFailure`]) are a property of the
/// published artifact, not the CDN — retrying another base will not help.
/// Local activation ([`activate_verified_download`]: link swap, cleanup, config persist) runs once after the first successful download.
/// Its failures are not base-dependent, so they abort the install instead of triggering a pointless re-download from the next base.
#[doc(hidden)]
pub async fn install_internal_from_bases(
    target: Option<&str>,
    update_config: &UpdateConfig,
    bases: &[&str],
) -> Result<String> {
    let mut last_err: Option<anyhow::Error> = None;
    for (i, base) in bases.iter().enumerate() {
        match download_verified_from_base(target, update_config, base).await {
            Ok(download) => {
                return activate_verified_download(&download)
                    .await
                    .map(|()| download.version)
                    .map_err(|e| InstallPhaseError::Activate(e).into());
            }
            Err(e) if e.is::<SmokeTestFailure>() => {
                // Same published artifact on every base; retrying will not change a --version timeout or crash
                // Left unwrapped so telemetry classification sees the typed failure
                return Err(e);
            }
            Err(e) => {
                let e = wrap_download_err(e);
                if i + 1 < bases.len() {
                    tracing::warn!(
                        "install via {} failed ({:#}); trying next base URL",
                        base,
                        e
                    );
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!(crate::version::NO_UPDATE_SOURCE_GUIDANCE)))
}

/// First-launch of a freshly downloaded macOS binary can exceed 10s (Rosetta AOT and Gatekeeper on ~140MB).
/// A short cap would fail a good artifact.
const SMOKE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Retry budget for exec attempts refused with ETXTBSY.
/// The failure window is normally the microseconds another spawn in this process sits between fork and exec (see [`smoke_test_binary`]).
/// On a heavily loaded machine that window can stretch, so the budget errs generous.
/// A false "failed to run" both aborts this install and deletes the binary.
const SMOKE_TEST_ETXTBSY_ATTEMPTS: u32 = 8;
const SMOKE_TEST_ETXTBSY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(25);

fn truncate_err(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[derive(Debug, thiserror::Error)]
enum SmokeTestFailure {
    #[error(
        "downloaded binary failed to run (--version timed out after {}s).\n\
         Your current version is unchanged.",
        SMOKE_TEST_TIMEOUT.as_secs()
    )]
    Timeout,
    #[error(
        "downloaded binary failed to run (could not start: {0}).\n\
         Your current version is unchanged."
    )]
    Spawn(String),
    /// Every attempt hit ETXTBSY (a racing writer still held the file); transient, so it never latches.
    #[error(
        "downloaded binary failed to run (could not start: {0}).\n\
         Your current version is unchanged."
    )]
    SpawnBusy(String),
    #[error("{}", nonzero_message(status, stderr))]
    NonZero { status: String, stderr: String },
    /// `--version` ran but did not print the requested version; an integrity guard, so it never latches.
    #[error(
        "downloaded binary is not the requested version (it reports: {found}).\n\
         Your current version is unchanged."
    )]
    WrongVersion { found: String },
}

impl SmokeTestFailure {
    /// Only a binary that ran and exited nonzero, or one that cannot be spawned for a lasting reason, is evidence the version will not start here.
    /// A timeout (slow disk, antivirus) and ETXTBSY exhaustion are transient and must not block automatic updates to this version.
    fn latches_start_failure(&self) -> bool {
        matches!(self, Self::NonZero { .. } | Self::Spawn(_))
    }
}

/// `--version` exited nonzero; include stderr only when there is any.
fn nonzero_message(status: &str, stderr: &str) -> String {
    let stderr_line = if stderr.is_empty() {
        String::new()
    } else {
        format!("stderr: {stderr}\n")
    };
    format!(
        "downloaded binary failed to run (--version exited {status}).\n\
         {stderr_line}Your current version is unchanged."
    )
}

/// Fresh names tried when a staging name is taken (a leftover of a killed run with a reused pid, or a planted entry).
const STAGING_NAME_ATTEMPTS: usize = 32;

/// A fresh private directory next to `dest`, and the path inside it with `dest`'s file name.
/// A download is checked and run there before it is renamed onto `dest`, which may be the file `bin/fuigo` runs
/// (a `--force` reinstall of the running version): a failed check then never touches the running install.
/// The directory is created `0700` in one step. A taken name (directory, file or symlink) is never reused or removed:
/// the next name is tried. The parent must be ours, without group or world write (see [`secure_staging_parent`]).
async fn staging_path(dest: &std::path::Path) -> Result<std::path::PathBuf> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    secure_staging_parent(parent)?;
    for _ in 0..STAGING_NAME_ATTEMPTS {
        let dir = unique_temp_sibling(dest, "tmp");
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir.join(dest.file_name().unwrap_or_default())),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!(
        "could not create a private staging directory in {}: {STAGING_NAME_ATTEMPTS} names were taken",
        parent.display()
    )
}

/// Refuse a staging parent another user owns. One of ours that group or world can write (a `002` umask) loses those
/// write bits instead, so another account can never swap the checked binary before it is renamed into place.
#[cfg(unix)]
fn secure_staging_parent(parent: &std::path::Path) -> Result<()> {
    secure_staging_parent_as(parent, current_uid())
}

/// [`secure_staging_parent`] for a given effective uid.
#[cfg(unix)]
fn secure_staging_parent_as(parent: &std::path::Path, euid: Option<u32>) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(parent)?;
    // Root (`sudo fuigo update` over a user's HOME, root in a container) may stage anywhere, as in 1.0.50.
    if let Some(uid) = euid
        && uid != 0
        && meta.uid() != uid
    {
        anyhow::bail!(
            "{} is not owned by you; refusing to stage an update there.\nYour current version is unchanged.",
            parent.display()
        );
    }
    let mode = meta.permissions().mode();
    if mode & 0o022 != 0 {
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode & !0o022)).with_context(|| {
            format!(
                "{} is writable by other users and could not be made private.\nYour current version is unchanged.",
                parent.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn secure_staging_parent(_parent: &std::path::Path) -> Result<()> {
    Ok(())
}

/// This process's effective uid.
#[cfg(target_os = "macos")]
fn current_uid() -> Option<u32> {
    // SAFETY: geteuid has no preconditions.
    Some(unsafe { libc::geteuid() })
}

/// This process's effective uid: `/proc/self` is owned by it. `None` (owner check skipped, logged) without procfs.
#[cfg(all(unix, not(target_os = "macos")))]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata("/proc/self") {
        Ok(meta) => Some(meta.uid()),
        Err(e) => {
            tracing::warn!(error = %e, "update: cannot read /proc/self; staging-dir owner check skipped");
            None
        }
    }
}

/// Rename a checked `staged` download onto `dest`, then remove its staging directory (also on failure).
async fn promote_staged(staged: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    let renamed = tokio::fs::rename(staged, dest).await;
    discard_staging(staged).await;
    Ok(renamed?)
}

/// Remove the staging directory [`staging_path`] made for `staged`, with anything left in it.
async fn discard_staging(staged: &std::path::Path) {
    if let Some(dir) = staged.parent() {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

/// Smoke-test a downloaded binary; on failure delete it, latch a lasting failure, and return the typed error.
async fn smoke_test_or_discard(binary_path: &std::path::Path, version: &str) -> Result<()> {
    if let Err(fail) = smoke_test_binary(binary_path, version).await {
        let _ = tokio::fs::remove_file(binary_path).await;
        if fail.latches_start_failure() {
            record_start_failure(version);
        }
        // No prefix: run_install_script's wrap adds "Auto-update failed:".
        return Err(fail.into());
    }
    Ok(())
}

/// Runs `binary_path --version`: it must exit 0 and print `expected_version` (a leading `v` stripped) as a whitespace token.
async fn smoke_test_binary(
    binary_path: &std::path::Path,
    expected_version: &str,
) -> Result<(), SmokeTestFailure> {
    let expected = expected_version
        .strip_prefix('v')
        .unwrap_or(expected_version);
    // ETXTBSY race: a concurrent updater's child in this process briefly holds every open fd between fork and exec
    // pre_exec in detach_command forces the fork/exec path
    // The held fds include the write side of a download just renamed onto `binary_path`
    // Exec'ing a binary whose inode is still open for write fails with ETXTBSY even though the file is complete and healthy
    // So retry instead of failing the install (and deleting a racer's freshly installed binary)
    let mut last_spawn = String::new();
    for attempt in 1..=SMOKE_TEST_ETXTBSY_ATTEMPTS {
        let mut cmd = tokio::process::Command::new(binary_path);
        cmd.arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        fuigo_tools::util::detach_command(&mut cmd);
        match tokio::time::timeout(SMOKE_TEST_TIMEOUT, cmd.output()).await {
            Err(_) => return Err(SmokeTestFailure::Timeout),
            Ok(Ok(output)) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if stdout.split_whitespace().any(|token| token == expected) {
                    return Ok(());
                }
                // Untrusted output: drop control characters before it reaches a terminal.
                let found: String = stdout.chars().filter(|c| !c.is_control()).collect();
                return Err(SmokeTestFailure::WrongVersion {
                    found: truncate_err(&found, 200),
                });
            }
            Ok(Ok(output)) => {
                let status = output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| output.status.to_string());
                let stderr = truncate_err(&String::from_utf8_lossy(&output.stderr), 400);
                return Err(SmokeTestFailure::NonZero { status, stderr });
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                last_spawn = e.to_string();
                if attempt < SMOKE_TEST_ETXTBSY_ATTEMPTS {
                    tokio::time::sleep(SMOKE_TEST_ETXTBSY_BACKOFF * attempt).await;
                }
            }
            Ok(Err(e)) => return Err(SmokeTestFailure::Spawn(e.to_string())),
        }
    }
    // Reached only when every attempt hit ETXTBSY; `last_spawn` holds the final spawn error
    Err(SmokeTestFailure::SpawnBusy(last_spawn))
}

/// Test-only entry point: same as [`install_internal`] but reads from
/// `gcs_base_url` instead of the hardcoded GCS bucket. Persists installer
/// config and writes to `~/.fuigo/bin/`, so callers must isolate
/// `FUIGO_HOME`.
#[doc(hidden)]
pub async fn install_internal_from_base(
    target: Option<&str>,
    update_config: &UpdateConfig,
    gcs_base_url: &str,
) -> Result<String> {
    let download = download_verified_from_base(target, update_config, gcs_base_url)
        .await
        .map_err(wrap_download_err)?;
    activate_verified_download(&download)
        .await
        .map(|()| download.version)
        .map_err(|e| InstallPhaseError::Activate(e).into())
}

/// A downloaded and smoke-tested binary in `~/.fuigo/downloads/`, not yet
/// activated as the managed `fuigo`/`agent`.
struct VerifiedDownload {
    version: String,
    binary_path: std::path::PathBuf,
}

/// Base-dependent install phase: resolve the version (per base when no target is pinned), download the binary, and smoke-test it.
/// Network / fetch failures here are worth retrying against another base URL.
/// [`SmokeTestFailure`] is not; see [`install_internal_from_bases`].
async fn download_verified_from_base(
    target: Option<&str>,
    update_config: &UpdateConfig,
    gcs_base_url: &str,
) -> Result<VerifiedDownload> {
    let (os, arch) = detect_platform()?;
    let platform = format!("{}-{}", os, arch);

    let version = match target {
        Some(v) => {
            semver::Version::parse(v)
                .map_err(|_| anyhow::anyhow!("invalid version format: '{}'", v))?;
            v.to_string()
        }
        None => {
            crate::version::fetch_gcs_version_from_base(&update_config.channel, gcs_base_url)
                .await?
        }
    };

    let fuigo_home = fuigo_home();
    let download_dir = fuigo_home.join("downloads");
    tokio::fs::create_dir_all(&download_dir).await?;

    let binary_name = format!("fuigo-{}-{}", version, platform);
    let binary_path = download_dir.join(&binary_name);

    fuigo_tty_utils::cli_eprintln!(
        "  Downloading fuigo v{} ({})...",
        fuigo_tty_utils::untrusted(&version),
        fuigo_tty_utils::untrusted(&platform)
    );

    // Everything below runs on a staged copy: `binary_path` may be the running install (a `--force` reinstall).
    let staged = staging_path(&binary_path).await?;
    let checked = async {
        // The downloaded binary is already +x (see `publish_downloaded_artifact`)
        download_cli_artifact_from_gcs(gcs_base_url, &binary_name, &staged, true).await?;
        // Digest check BEFORE anything runs the file (audit S8-F9): the smoke test below executes it.
        verify_internal_download(gcs_base_url, &binary_name, &staged).await?;
        // Smoke-test: run the binary before activating it
        // A truncated, corrupt or wrong-version download is caught here and never becomes the active fuigo
        smoke_test_or_discard(&staged, &version).await
    }
    .await;
    if let Err(e) = checked {
        discard_staging(&staged).await;
        return Err(e);
    }
    promote_staged(&staged, &binary_path).await?;

    Ok(VerifiedDownload {
        version,
        binary_path,
    })
}

/// Check a downloaded internal-installer binary against the sha256 the base publishes at
/// `{base}/{binary_name}.sha256` (a bare digest, or `<digest>  <name>`), before it is ever executed.
/// A real base must publish one per binary (`{binary_name}.sha256`, in the same step as the binary): a missing or
/// malformed digest refuses the download, and the error names the file. The digest comes from the same base as the
/// binary, so it catches corruption and a half-published release, not a compromised base. Only a loopback
/// base (the test override, see [`crate::version::cli_base_urls`]) may go without or answer with a
/// non-digest; a well-formed digest it does publish is still enforced.
async fn verify_internal_download(
    base: &str,
    binary_name: &str,
    binary_path: &std::path::Path,
) -> Result<()> {
    let required = !crate::version::is_loopback_base(base);
    let url = format!("{}/{binary_name}.sha256", base.trim_end_matches('/'));
    let sums_tmp = unique_temp_sibling(binary_path, "sha256.tmp");
    let text = match download_plain(&url, &sums_tmp, false).await {
        Ok(()) => tokio::fs::read_to_string(&sums_tmp).await.ok(),
        Err(_) => None,
    };
    let _ = tokio::fs::remove_file(&sums_tmp).await;
    let Some(text) = text else {
        if required {
            anyhow::bail!(
                "this download base must publish `{binary_name}.sha256` next to the binary, in the same step that publishes the binary \
                 (see RELEASE.md, \"Internal installer base\"); none was found at {url}, so the download was refused before it ran"
            );
        }
        tracing::debug!("no checksum at {url}; loopback base, continuing");
        return Ok(());
    };
    let digest = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        if required {
            anyhow::bail!(
                "`{binary_name}.sha256` at {url} is not a sha256 digest; the base must publish a bare 64-digit hex digest \
                 (or `<digest>  {binary_name}`) for each binary (see RELEASE.md, \"Internal installer base\")"
            );
        }
        // A loopback test server may answer every path with the artifact itself.
        tracing::debug!("{url} is not a sha256 digest; loopback base, continuing");
        return Ok(());
    }
    verify_gh_asset(
        binary_path,
        binary_name,
        &format!("{digest}  {binary_name}"),
    )
    .await
}

/// Local activation phase: swap the managed bin links to the downloaded binary and finish bookkeeping.
/// Nothing here depends on which base URL served the download, so callers must not retry another base on failure.
async fn activate_verified_download(download: &VerifiedDownload) -> Result<()> {
    let fuigo_home = fuigo_home();
    let download_dir = fuigo_home.join("downloads");
    let bin_dir = fuigo_home.join("bin");
    tokio::fs::create_dir_all(&bin_dir).await?;

    // Atomic swap of ~/.fuigo/bin/{fuigo,agent} -> downloaded binary.
    let link_path = swap_managed_bin_links(&download.binary_path, &bin_dir).await?;

    remove_stale_pager(&bin_dir).await;

    fuigo_tty_utils::cli_eprintln!();

    // Clean up old versioned binaries (keeps the current and one previous)
    cleanup_old_downloads(&download_dir, "fuigo", &download.version).await;
    cleanup_old_downloads(&download_dir, "fuigo-pager", &download.version).await;

    clear_start_failure_for(&download.version);

    // Persist installer to config.toml so future runs auto-detect internal.
    let _ = config::update_config(|st| {
        st.cli.installer = Some("internal".to_string());
    })
    .await;

    regenerate_completions(&link_path, &fuigo_home).await;

    Ok(())
}

/// Regenerate shell completions after a binary update (best-effort).
///
/// Spawns the newly-installed binary with `completions <shell>` for each supported shell and writes the output to the standard completion paths.
/// Failures are silently ignored: completions are a nice-to-have, not a requirement for a successful update.
async fn regenerate_completions(binary: &std::path::Path, fuigo_home: &std::path::Path) {
    // Derive $HOME independently: fuigo_home may be overridden via FUIGO_HOME env var, so fuigo_home.parent() isn't necessarily the user's home dir
    let user_home = fuigo_dirs::home_dir().unwrap_or_default();

    let completions: &[(&str, std::path::PathBuf)] = &[
        ("bash", fuigo_home.join("completions/bash/fuigo.bash")),
        ("zsh", fuigo_home.join("completions/zsh/_fuigo")),
        (
            "fish",
            user_home.join(".config/fish/completions/fuigo.fish"),
        ),
    ];

    for (shell, dest) in completions {
        if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(["completions", shell])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        fuigo_tools::util::detach_command(&mut cmd);
        let Ok(output) = cmd.output().await else {
            continue;
        };
        if output.status.success() && !output.stdout.is_empty() {
            write_completion_file(dest, &output.stdout).await;
        }
    }
}

/// Write a completions file through a unique temp file and a rename. A destination that is a symlink (dotfile
/// managers make them) is written through when what it points at is a file inside the user's home, so the target is
/// refreshed and the link stays; anywhere else it is left alone (audit S8-F12: the old direct write followed a link to
/// wherever it pointed) with a warning, printed once per file rather than on every update (review L26).
async fn write_completion_file(dest: &std::path::Path, contents: &[u8]) {
    let user_home = fuigo_dirs::home_dir().unwrap_or_default();
    let marker = fuigo_home().join("completions-symlink-warned");
    write_completion_file_in(dest, contents, &user_home, &marker).await;
}

async fn write_completion_file_in(
    dest: &std::path::Path,
    contents: &[u8],
    user_home: &std::path::Path,
    warned_marker: &std::path::Path,
) {
    let mut target = dest.to_path_buf();
    if tokio::fs::symlink_metadata(dest)
        .await
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        match link_target_inside_home(dest, user_home).await {
            Some(real) => target = real,
            None => {
                warn_completion_symlink_once(dest, warned_marker).await;
                return;
            }
        }
    }
    let tmp = unique_temp_sibling(&target, "tmp");
    if tokio::fs::write(&tmp, contents).await.is_err()
        || tokio::fs::rename(&tmp, &target).await.is_err()
    {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}

/// Where the symlink `link` points, when that is an existing regular file inside `user_home`.
async fn link_target_inside_home(
    link: &std::path::Path,
    user_home: &std::path::Path,
) -> Option<std::path::PathBuf> {
    if user_home.as_os_str().is_empty() {
        return None;
    }
    let (link, user_home) = (link.to_path_buf(), user_home.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let real = dunce::canonicalize(&link).ok()?;
        let home = dunce::canonicalize(&user_home).ok()?;
        (real.is_file() && real.starts_with(&home)).then_some(real)
    })
    .await
    .ok()
    .flatten()
}

/// Tell the user once per completions file that a symlinked one is not refreshed. The paths already told about are kept
/// one per line in `warned_marker` (in `~/.fuigo`), which outlives the update process; with no such directory the
/// warning is simply repeated.
async fn warn_completion_symlink_once(dest: &std::path::Path, warned_marker: &std::path::Path) {
    let line = dest.display().to_string();
    let known = tokio::fs::read_to_string(warned_marker)
        .await
        .unwrap_or_default();
    if known.lines().any(|l| l == line) {
        return;
    }
    fuigo_tty_utils::cli_eprintln!(
        "Not refreshing the shell completions at {line}: it is a symlink to somewhere outside your home folder. \
         Remove the link to let Fuigo manage this file (this notice is shown once)."
    );
    tracing::warn!("not regenerating {line}: it is a symlink pointing outside the home folder");
    if warned_marker.parent().is_some_and(std::path::Path::is_dir) {
        let _ = tokio::fs::write(warned_marker, format!("{known}{line}\n")).await;
    }
}

/// Compute a relative symlink target from `link` to `target`.
///
/// When both paths share a grandparent (e.g. `~/.fuigo/bin/fuigo` and
/// `~/.fuigo/downloads/fuigo-0.1.203-linux-x86_64`), returns a relative path
/// like `../downloads/fuigo-0.1.203-linux-x86_64`. When they share the same parent directory, returns just the filename.
/// Falls back to the absolute `target` path for any other layout.
///
/// Relative symlinks survive Docker bind-mounts where `~/.fuigo/` is mapped
/// into a container with a different `$HOME` (and thus a different absolute
/// prefix).
#[cfg(unix)]
fn relative_symlink_target(target: &std::path::Path, link: &std::path::Path) -> std::path::PathBuf {
    let (Some(target_parent), Some(link_parent)) = (target.parent(), link.parent()) else {
        return target.to_path_buf();
    };
    // Same directory: just the filename (e.g. fuigo-latest -> fuigo-0.1.203-…)
    if target_parent == link_parent
        && let Some(name) = target.file_name()
    {
        return std::path::PathBuf::from(name);
    }
    // Sibling directories: ../target_dir/filename (e.g. bin/fuigo -> ../downloads/fuigo-…)
    if let (Some(tp), Some(lp)) = (target_parent.parent(), link_parent.parent())
        && tp == lp
        && let (Some(dir_name), Some(file_name)) = (target_parent.file_name(), target.file_name())
    {
        return std::path::Path::new("..").join(dir_name).join(file_name);
    }
    target.to_path_buf()
}

/// Swap `~/.fuigo/bin/{fuigo,agent}` to point at `binary_path`. Returns the
/// `fuigo` link path (for [`regenerate_completions`]).
///
/// The bootstrap installers (`install.sh`, `install.ps1`, `install-enterprise.sh`) maintain `fuigo` and `agent` in lockstep, and so must the updater.
/// Otherwise `fuigo update` leaves `agent` pinned at the previous version.
///
/// Unix: atomic symlink swap with relative target (survives Docker
/// bind-mounts of `~/.fuigo/`). Windows: [`windows_replace_exe`].
///
/// **All-or-nothing.** Each link's prior state is captured before the swap.
/// The capture is the prior symlink target on Unix, a `.rollback.bak` on Windows, or an `Absent` marker via `symlink_metadata`.
/// Any earlier successful swaps are rolled back if a later one fails, including *removing* a link that didn't exist before.
/// Restore failures go to `tracing::warn!`.
/// The swap error itself propagates unwrapped so the caller's `reinstall_hint` wrap stays the user-visible message.
async fn swap_managed_bin_links(
    binary_path: &std::path::Path,
    bin_dir: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let fuigo_name = if cfg!(windows) { "fuigo.exe" } else { "fuigo" };
    let agent_name = if cfg!(windows) { "agent.exe" } else { "agent" };
    let fuigo_link = bin_dir.join(fuigo_name);
    let agent_link = bin_dir.join(agent_name);
    let link_paths: [std::path::PathBuf; 2] = [fuigo_link.clone(), agent_link];

    // Capture every link up-front so a second-link capture failure can't strand the first mid-swap
    let mut captured: Vec<LinkRollback> = Vec::with_capacity(link_paths.len());
    for path in &link_paths {
        match LinkRollback::capture(path).await {
            Ok(rb) => captured.push(rb),
            Err(e) => {
                // Nothing swapped yet; drop any Windows .rollback.bak files.
                for prior in &captured {
                    prior.cleanup().await;
                }
                return Err(e)
                    .with_context(|| format!("capturing rollback state for {}", path.display()));
            }
        }
    }

    let mut completed: Vec<&LinkRollback> = Vec::with_capacity(captured.len());
    for (i, (link_path, rollback)) in link_paths.iter().zip(captured.iter()).enumerate() {
        #[cfg(unix)]
        let swap_result = {
            let rel_target = relative_symlink_target(binary_path, link_path);
            atomic_symlink_swap(&rel_target, link_path).await
        };
        #[cfg(windows)]
        let swap_result = windows_replace_exe(binary_path, link_path).await;
        #[cfg(not(any(unix, windows)))]
        let swap_result: Result<()> = {
            // No managed bin layout on this target; no-op.
            let _ = (binary_path, link_path);
            Ok(())
        };

        match swap_result {
            Ok(()) => completed.push(rollback),
            Err(e) => {
                // Restore each successful swap in reverse
                // A failed restore keeps its .rollback.bak as a recovery artifact (Windows only)
                for prior in completed.iter().rev() {
                    if let Err(restore_err) = prior.restore().await {
                        let backup_note = prior.backup_path().map_or(String::new(), |p| {
                            format!(" (prior binary preserved at {})", p.display())
                        });
                        tracing::warn!(
                            "failed to roll back managed bin link {}: {restore_err:#}{backup_note}",
                            prior.link_path().display(),
                        );
                        continue;
                    }
                    prior.cleanup().await;
                }
                // Failed swap had no active state to restore; drop its backup.
                rollback.cleanup().await;
                // Drop backups for never-attempted later captures (Windows orphans).
                for later in &captured[i + 1..] {
                    later.cleanup().await;
                }
                return Err(e);
            }
        }
    }

    for cap in &captured {
        cap.cleanup().await;
    }
    Ok(fuigo_link)
}

/// Snapshot of a managed-bin link's prior state for rollback in [`swap_managed_bin_links`].
/// `Absent` vs `Present` is discriminated up front via `symlink_metadata` so capture errors never get misread as "link was absent".
enum LinkRollback {
    /// Link was absent before the swap; rollback removes the one we created.
    Absent { link_path: std::path::PathBuf },
    /// Link existed before the swap; rollback restores its prior contents.
    Present {
        link_path: std::path::PathBuf,
        /// Unix: prior symlink target (relative or absolute).
        #[cfg(unix)]
        prior_target: std::path::PathBuf,
        /// Windows: `.rollback.bak` copy of the previous binary.
        #[cfg(windows)]
        backup_path: std::path::PathBuf,
    },
}

impl LinkRollback {
    async fn capture(link_path: &std::path::Path) -> Result<Self> {
        let lp = link_path.to_path_buf();

        // `symlink_metadata` (lstat) handles valid symlinks, broken symlinks, and regular files alike
        // Any IO error other than NotFound aborts the swap before mutation
        match tokio::fs::symlink_metadata(&lp).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LinkRollback::Absent { link_path: lp });
            }
            Err(e) => {
                return Err(e).with_context(|| format!("stat {} before swap", lp.display()));
            }
        }

        #[cfg(unix)]
        {
            let prior_target = tokio::fs::read_link(&lp)
                .await
                .with_context(|| format!("reading prior symlink target {}", lp.display()))?;
            Ok(LinkRollback::Present {
                link_path: lp,
                prior_target,
            })
        }
        #[cfg(windows)]
        {
            // The backup name comes from `unique_temp_sibling` (PID and sequence), so concurrent updaters can't clobber each other's backups
            let backup_path = unique_temp_sibling(&lp, "rollback.bak");
            tokio::fs::copy(&lp, &backup_path).await.with_context(|| {
                format!(
                    "backing up {} to {} before swap",
                    lp.display(),
                    backup_path.display(),
                )
            })?;
            Ok(LinkRollback::Present {
                link_path: lp,
                backup_path,
            })
        }
    }

    fn link_path(&self) -> &std::path::Path {
        match self {
            LinkRollback::Absent { link_path } => link_path,
            LinkRollback::Present { link_path, .. } => link_path,
        }
    }

    /// Path to the on-disk backup (Windows only; Unix is in-memory).
    #[cfg(windows)]
    fn backup_path(&self) -> Option<&std::path::Path> {
        match self {
            LinkRollback::Present { backup_path, .. } => Some(backup_path),
            LinkRollback::Absent { .. } => None,
        }
    }
    #[cfg(unix)]
    fn backup_path(&self) -> Option<&std::path::Path> {
        None
    }

    async fn restore(&self) -> Result<()> {
        match self {
            LinkRollback::Absent { link_path } => {
                // Remove the link we created
                // NotFound (someone else cleaned up) is fine; anything else is a real failure
                match tokio::fs::remove_file(link_path).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e).with_context(|| {
                        format!("removing rolled-back link {}", link_path.display())
                    }),
                }
            }
            #[cfg(unix)]
            LinkRollback::Present {
                link_path,
                prior_target,
            } => atomic_symlink_swap(prior_target, link_path)
                .await
                .with_context(|| {
                    format!("restoring prior symlink target for {}", link_path.display())
                }),
            #[cfg(windows)]
            LinkRollback::Present {
                link_path,
                backup_path,
            } => {
                // Route through `windows_replace_exe`
                // Rollback then inherits the same ERROR_SHARING_VIOLATION rename-aside fallback as the forward path
                windows_replace_exe(backup_path, link_path)
                    .await
                    .with_context(|| {
                        format!(
                            "restoring {} from {}",
                            link_path.display(),
                            backup_path.display()
                        )
                    })
            }
        }
    }

    async fn cleanup(&self) {
        #[cfg(windows)]
        if let LinkRollback::Present { backup_path, .. } = self {
            let _ = tokio::fs::remove_file(backup_path).await;
        }
        #[cfg(unix)]
        let _ = self; // no on-disk backup on Unix
    }
}

/// Atomically swap a symlink to point to a new target.
///
/// Creates a temporary symlink next to `link_path`, then renames it over the old symlink.
/// This avoids the remove-then-create race where the path briefly doesn't exist, and never deletes the old target file.
/// On macOS (especially Apple Silicon), deleting a binary that a running process has mmap'd causes SIGKILL.
/// The kernel can no longer verify the code signature of the executable pages.
#[cfg(unix)]
async fn atomic_symlink_swap(target: &std::path::Path, link_path: &std::path::Path) -> Result<()> {
    // Per-racer temp name: a shared one makes remove_file then symlink racy (EEXIST, or ENOENT when another racer renames the link away)
    sweep_stale_tmp_links(link_path, STALE_TMP_AGE).await;
    let tmp_link = unique_temp_sibling(link_path, "tmp-link");
    let _ = tokio::fs::remove_file(&tmp_link).await;
    tokio::fs::symlink(target, &tmp_link).await?;
    tokio::fs::rename(&tmp_link, link_path).await?;
    Ok(())
}

/// Remove `<link>.*.tmp-link` siblings left by a swap that crashed between symlink and rename.
/// Only those older than `max_age` are removed, so a concurrent racer's in-flight link is never deleted out from under it.
#[cfg(unix)]
async fn sweep_stale_tmp_links(link_path: &std::path::Path, max_age: Duration) {
    let (Some(dir), Some(name)) = (
        link_path.parent(),
        link_path.file_name().and_then(|n| n.to_str()),
    ) else {
        return;
    };
    let prefix = format!("{name}.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let fname = entry.file_name();
        let Some(fname) = fname.to_str() else {
            continue;
        };
        if !fname.starts_with(&prefix) || !fname.ends_with(".tmp-link") {
            continue;
        }
        let stale = tokio::fs::symlink_metadata(entry.path())
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if stale {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Replace an executable that may be locked by a running process (Windows).
///
/// On Windows the kernel prevents writes to a running executable but allows renames.
/// If a direct copy fails with a sharing violation, this renames `dest` aside and copies `src` into the freed path.
/// If the copy then fails, the rename is rolled back to avoid a broken install.
///
/// The aside target is normally `<dest>.old`, but a leftover `.old` can itself still be a running image.
/// The session that was live during the previous update keeps executing the renamed-aside file.
/// A running image can neither be deleted nor rename-replaced.
/// In that case `dest` is renamed to a unique `<dest>.old.{pid}-{seq}.old` sibling instead, so a locked leftover can never block the update.
/// All `.old` leftovers are swept best-effort at the start of each cycle.
/// Still-locked ones survive until a later update runs after those processes exit.
#[cfg(windows)]
async fn windows_replace_exe(src: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    let file_name = dest
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("destination has no filename: {}", dest.display()))?
        .to_string_lossy();
    let old = dest.with_file_name(format!("{file_name}.old"));

    sweep_old_exe_backups(&old).await;
    sweep_stale_exe_temps(dest).await;

    // Copy to a sibling first: a kill or a full disk mid-copy then leaves a stray temp file, never a short `dest`.
    let tmp = unique_temp_sibling(dest, "tmp");
    if let Err(e) = tokio::fs::copy(src, &tmp).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    // `rename` replaces an existing file (MoveFileExW with MOVEFILE_REPLACE_EXISTING).
    match tokio::fs::rename(&tmp, dest).await {
        Ok(()) => return Ok(()),
        // ERROR_SHARING_VIOLATION (32) / ERROR_ACCESS_DENIED (5): exe is locked by a running process
        // Fall through to rename-and-replace
        Err(e) if matches!(e.raw_os_error(), Some(32) | Some(5)) => {
            tracing::debug!("exe locked, falling back to rename: {e}");
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
    }

    // A .old that survived the sweep is locked; renaming onto it would need to delete-replace it and fail, so divert to a guaranteed-free name
    let old_is_free = matches!(
        tokio::fs::symlink_metadata(&old).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    let mut aside = if old_is_free {
        old.clone()
    } else {
        let diverted = unique_temp_sibling(&old, "old");
        tracing::debug!(
            "stale {} is locked; diverting aside to {}",
            old.display(),
            diverted.display()
        );
        diverted
    };

    // Move the locked file aside, then copy the new binary into place.
    let mut rename_result = tokio::fs::rename(dest, &aside).await;
    // Pid reuse can collide a diverted name with a dead updater's still-locked leftover, and a racer can occupy a just-checked-free .old
    // A fresh unique sibling handles both (3 attempts total)
    for _ in 0..2 {
        match &rename_result {
            Err(e) if matches!(e.raw_os_error(), Some(32) | Some(5)) => {
                tracing::debug!(
                    "rename aside to {} failed; retrying with a fresh name: {e}",
                    aside.display()
                );
                aside = unique_temp_sibling(&old, "old");
                rename_result = tokio::fs::rename(dest, &aside).await;
            }
            _ => break,
        }
    }
    if let Err(e) = rename_result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(anyhow::anyhow!(
            "cannot rename locked executable {}: {e}\n\
             Close all running fuigo sessions and retry.",
            dest.display(),
        ));
    }
    match tokio::fs::rename(&tmp, dest).await {
        Ok(()) => Ok(()),
        Err(e) => {
            // Rollback: restore the old binary so the install isn't broken.
            let _ = tokio::fs::rename(&aside, dest).await;
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e.into())
        }
    }
}

/// Best-effort removal of `<exe>.old` plus the unique `<exe>.old.{pid}-{seq}.old` asides accumulated by prior update cycles.
/// Locked ones (still-running images) survive and are collected by a later update once those processes exit.
/// The `<exe>.old` prefix keeps the sweep away from `<exe>` itself, other executables' leftovers, and the `.rollback.bak` / `.tmp` sibling shapes.
///
/// Unlike `sweep_stale_tmp_links` there is deliberately no `max_age` gate.
/// Rename preserves mtime, so a racer's seconds-old aside already looks days old and age cannot distinguish it.
/// In-use asides survive deletion by being locked.
/// Deleting a racer's fresh unlocked aside is the same accepted race as in `tmp_download_path`.
/// That aside is the racer's rollback source while both racers converge on the same dest.
#[cfg(windows)]
async fn sweep_old_exe_backups(old: &std::path::Path) {
    let _ = tokio::fs::remove_file(old).await;
    let (Some(dir), Some(old_name)) = (old.parent(), old.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{old_name}.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".old") {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Remove `<exe>.<pid>-<seq>.tmp` copies a killed updater left beside `dest` (named like the downloads sweep's temps):
/// only when the process in the name is gone, so a running updater's copy stays.
#[cfg_attr(not(windows), allow(dead_code))]
async fn sweep_stale_exe_temps(dest: &std::path::Path) {
    let (Some(dir), Some(exe_name)) = (dest.parent(), dest.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{exe_name}.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let pid = rest
            .strip_suffix(".tmp")
            .and_then(|id| id.split_once('-'))
            .filter(|_| crate::cleanup_downloads::is_updater_temp_name(rest))
            .and_then(|(pid, _)| pid.parse::<u32>().ok());
        if let Some(pid) = pid
            && !fuigo_shell::util::is_process_alive(pid)
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

fn installer_manages_bin_entrypoints(installer: &str) -> bool {
    matches!(installer, "internal" | "gh-release")
}

#[cfg_attr(not(any(unix, windows)), allow(clippy::unused_async))]
async fn heal_managed_install(installer: &str) {
    persist_env_installer().await;
    if !installer_manages_bin_entrypoints(installer) {
        return;
    }

    #[cfg(any(unix, windows))]
    {
        let bin_dir = fuigo_home().join("bin");

        #[cfg(unix)]
        reconcile_agent_to_fuigo(&bin_dir).await;

        #[cfg(windows)]
        reconcile_agent_exe_to_fuigo(&bin_dir).await;
    }
}

#[cfg(unix)]
async fn reconcile_agent_to_fuigo(bin_dir: &std::path::Path) {
    let fuigo_link = bin_dir.join("fuigo");
    let agent_link = bin_dir.join("agent");

    let Ok(fuigo_target) = tokio::fs::read_link(&fuigo_link).await else {
        return;
    };
    if tokio::fs::metadata(&fuigo_link).await.is_err() {
        return;
    }
    match tokio::fs::read_link(&agent_link).await {
        Ok(agent_target) if agent_target == fuigo_target => return,
        Ok(_) => {}
        // A regular file the user put there is not ours to replace; only a missing entry is healed.
        Err(_) if tokio::fs::symlink_metadata(&agent_link).await.is_ok() => return,
        Err(_) => {}
    }
    match atomic_symlink_swap(&fuigo_target, &agent_link).await {
        Ok(()) => tracing::info!(
            fuigo_target = %fuigo_target.display(),
            "reconciled agent bin symlink to fuigo target"
        ),
        Err(e) => tracing::warn!("failed to reconcile agent bin symlink: {e:#}"),
    }
}

#[cfg(windows)]
async fn reconcile_agent_exe_to_fuigo(bin_dir: &std::path::Path) {
    let fuigo_exe = bin_dir.join("fuigo.exe");
    let agent_exe = bin_dir.join("agent.exe");

    if tokio::fs::metadata(&fuigo_exe).await.is_err() {
        return;
    }
    match agent_exe_differs(&fuigo_exe, &agent_exe).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            tracing::debug!("agent.exe reconcile: compare failed: {e:#}");
            return;
        }
    }
    match windows_replace_exe(&fuigo_exe, &agent_exe).await {
        Ok(()) => tracing::info!("reconciled agent.exe to fuigo.exe"),
        Err(e) => tracing::warn!("failed to reconcile agent.exe to fuigo.exe: {e:#}"),
    }
}

#[cfg(windows)]
async fn agent_exe_differs(
    fuigo: &std::path::Path,
    agent: &std::path::Path,
) -> std::io::Result<bool> {
    use tokio::io::{AsyncReadExt, BufReader};
    let fuigo_len = tokio::fs::metadata(fuigo).await?.len();
    match tokio::fs::metadata(agent).await {
        Ok(m) if m.len() != fuigo_len => return Ok(true),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    }
    let mut rg = BufReader::new(tokio::fs::File::open(fuigo).await?);
    let mut ra = BufReader::new(tokio::fs::File::open(agent).await?);
    let mut bg = [0u8; 64 * 1024];
    let mut ba = [0u8; 64 * 1024];
    loop {
        let n = rg.read(&mut bg).await?;
        if n == 0 {
            return Ok(false);
        }
        ra.read_exact(&mut ba[..n]).await?;
        if bg[..n] != ba[..n] {
            return Ok(true);
        }
    }
}

/// Deadline for one `gh release download`.
const GH_RELEASE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Download a single asset from a GitHub release via `gh release download` to `dest`.
/// Callers pass a fresh temp path: `dest` must never be a file anything runs (R110 U1).
async fn gh_release_download(tag: &str, pattern: &str, dest: &std::path::Path) -> Result<()> {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} Downloading from GitHub Releases...")
            .unwrap(),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let mut cmd = tokio::process::Command::new(crate::npm_command::trusted_program("gh")?);
    cmd.args([
        "release",
        "download",
        tag,
        "--repo",
        crate::version::GH_RELEASE_REPO,
        "--pattern",
        pattern,
        "--output",
        &dest.to_string_lossy(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    fuigo_tools::util::detach_command(&mut cmd);
    cmd.envs(fuigo_tools::util::pager_env());
    let ran = crate::npm_command::run_tree_bounded(&mut cmd, GH_RELEASE_DOWNLOAD_TIMEOUT).await;

    pb.finish_and_clear();
    let output = match ran? {
        crate::npm_command::Bounded::Done(output) => output,
        crate::npm_command::Bounded::TimedOut => anyhow::bail!(
            "gh release download of {pattern} timed out after {} min",
            GH_RELEASE_DOWNLOAD_TIMEOUT.as_secs() / 60
        ),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "gh release download failed for {} tag {} from {}: {}",
            pattern,
            tag,
            crate::version::GH_RELEASE_REPO,
            stderr.trim()
        );
    }
    Ok(())
}

/// The checksum file every release that carries the raw binaries publishes (`scripts/release/github-release-assets.sh`):
/// one `<sha256>  <asset>` line per asset.
const GH_RELEASE_SUMS_ASSET: &str = "SHA256SUMS";

/// R110 (U1): fetch `asset` of release `tag` into a unique temp file next to `dest`, check it (not empty, listed in
/// the same release's `SHA256SUMS` with a matching sha256, executable), and only then rename it onto `dest`.
///
/// `dest` can be the very file the live `bin/fuigo` resolves to (a `--force` reinstall of the running version). It is
/// never written in place: a download that fails or is killed part way leaves it untouched, and a process already
/// running it keeps its inode. Temp files are removed on failure; one left by a killed updater ends in `.tmp` and is
/// swept by `cleanup_old_downloads` once stale.
async fn download_verified_gh_asset(tag: &str, asset: &str, dest: &std::path::Path) -> Result<()> {
    let tmp = tmp_download_path(dest);
    let sums = unique_temp_sibling(dest, "sha256sums.tmp");
    let result = async {
        gh_release_download(tag, asset, &tmp).await?;
        gh_release_download(tag, GH_RELEASE_SUMS_ASSET, &sums)
            .await
            .with_context(|| {
                format!("could not fetch {GH_RELEASE_SUMS_ASSET} of {tag} to verify {asset}")
            })?;
        let listed = tokio::fs::read_to_string(&sums).await?;
        verify_gh_asset(&tmp, asset, &listed).await?;
        publish_downloaded_artifact(&tmp, dest).await
    }
    .await;
    let _ = tokio::fs::remove_file(&sums).await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// The sha256 that a `SHA256SUMS` text lists for `asset` (`<hash>  <name>`, or `<hash> *<name>` in binary mode).
fn gh_sums_entry(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start();
        (name.strip_prefix('*').unwrap_or(name) == asset).then(|| hash.to_ascii_lowercase())
    })
}

/// Check a downloaded gh-release asset before it is renamed into place: not empty, and its sha256 equals the
/// release's `SHA256SUMS` entry. The bytes are flushed to disk first, so the rename never publishes a file whose
/// contents are still only in the page cache. Then it is made executable and the mode is checked.
async fn verify_gh_asset(path: &std::path::Path, asset: &str, sums: &str) -> Result<()> {
    let expected = gh_sums_entry(sums, asset).ok_or_else(|| {
        anyhow::anyhow!("{GH_RELEASE_SUMS_ASSET} of this release does not list {asset}")
    })?;
    let file = path.to_path_buf();
    let (len, actual) = tokio::task::spawn_blocking(move || -> std::io::Result<(u64, String)> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut handle = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)?;
        handle.sync_all()?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut len = 0u64;
        loop {
            let n = handle.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            len += n as u64;
            hasher.update(&buffer[..n]);
        }
        Ok((len, format!("{:x}", hasher.finalize())))
    })
    .await??;
    if len == 0 {
        anyhow::bail!("downloaded {asset} is empty");
    }
    if actual != expected {
        anyhow::bail!(
            "downloaded {asset} does not match {GH_RELEASE_SUMS_ASSET} (expected sha256 {expected}, got {actual})"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).await?;
        let mode = tokio::fs::metadata(path).await?.permissions().mode();
        if mode & 0o111 == 0 {
            anyhow::bail!("downloaded {asset} could not be made executable (mode {mode:o})");
        }
    }
    Ok(())
}

/// Name of the raw binary asset the gh-release installer downloads from release `v<version>`.
///
/// `os`/`arch` are [`detect_platform`]'s values. The release workflow lays these assets out with
/// `scripts/release/github-release-assets.sh`; every client since at least 1.0.11 asks for this
/// exact name, so changing it strands the installed base.
pub(crate) fn gh_release_asset_name(version: &str, os: &str, arch: &str) -> String {
    format!("fuigo-{version}-{os}-{arch}")
}

/// Download and install fuigo from GitHub Releases ([`crate::version::GH_RELEASE_REPO`]).
///
/// Uses `gh release download` to fetch the binary matching the current platform.
/// This works anywhere the `gh` CLI is authenticated, without needing npm or internal network access.
async fn install_gh_release(target: Option<&str>) -> Result<()> {
    let (os, arch) = detect_platform()?;
    let platform = format!("{}-{}", os, arch);

    let version = match target {
        Some(v) => v.to_string(),
        None => crate::version::fetch_gh_release_version("stable").await?,
    };

    let fuigo_home = fuigo_home();
    let download_dir = fuigo_home.join("downloads");
    let bin_dir = fuigo_home.join("bin");
    tokio::fs::create_dir_all(&download_dir).await?;
    tokio::fs::create_dir_all(&bin_dir).await?;

    let binary_name = gh_release_asset_name(&version, os, arch);
    let binary_path = download_dir.join(&binary_name);
    let tag = format!("v{}", version);

    fuigo_tty_utils::cli_eprintln!(
        "  Downloading fuigo v{} ({}) from GitHub Releases...",
        fuigo_tty_utils::untrusted(&version),
        fuigo_tty_utils::untrusted(&platform)
    );

    // Check and run a staged copy first: `binary_path` may be the running install (a `--force` reinstall).
    let staged = staging_path(&binary_path).await?;
    let checked = async {
        download_verified_gh_asset(&tag, &binary_name, &staged).await?;
        smoke_test_or_discard(&staged, &version).await
    }
    .await;
    if let Err(e) = checked {
        discard_staging(&staged).await;
        return Err(e);
    }
    promote_staged(&staged, &binary_path).await?;

    // Atomic swap of ~/.fuigo/bin/{fuigo,agent} -> downloaded binary.
    swap_managed_bin_links(&binary_path, &bin_dir).await?;
    clear_start_failure_for(&version);

    // Update fuigo-latest -> versioned binary so any existing symlinks that route
    // through it (e.g. /usr/local/bin/fuigo -> ~/.fuigo/downloads/fuigo-latest)
    // resolve to the newly installed version.
    #[cfg(unix)]
    {
        let latest_path = download_dir.join("fuigo-latest");
        let rel_target = relative_symlink_target(&binary_path, &latest_path);
        if let Err(e) = atomic_symlink_swap(&rel_target, &latest_path).await {
            tracing::warn!("Failed to update fuigo-latest symlink: {e}");
        }
    }

    // Also update /usr/local/bin/{fuigo,agent} if either points directly into
    // ~/.fuigo/downloads/ (legacy layout — skips the fuigo-latest indirection).
    // Permission errors are ignored
    #[cfg(unix)]
    for name in ["fuigo", "agent"] {
        let system_link = std::path::PathBuf::from(format!("/usr/local/bin/{name}"));
        if let Ok(existing_target) = tokio::fs::read_link(&system_link).await {
            let target_str = existing_target.to_string_lossy();
            if target_str.contains(".fuigo/downloads/") && !target_str.ends_with("fuigo-latest") {
                let _ = atomic_symlink_swap(&binary_path, &system_link).await;
            }
        }
    }

    remove_stale_pager(&bin_dir).await;

    fuigo_tty_utils::cli_eprintln!();

    // Clean up old versioned binaries (keeps the current and one previous)
    cleanup_old_downloads(&download_dir, "fuigo", &version).await;
    cleanup_old_downloads(&download_dir, "fuigo-pager", &version).await;

    // Persist installer to config.toml so future runs auto-detect gh-release.
    let _ = config::update_config(|st| {
        st.cli.installer = Some("gh-release".to_string());
    })
    .await;

    Ok(())
}

/// The temporary .npmrc holding `NPM_TOKEN`, removed when dropped: the npm calls that use it are awaited and can be
/// cancelled (the leader's own cancellation drops the update future), and a cancelled call must not leave the token on
/// disk (Astra P145 r1 #4).
///
/// The file sits in a fresh owner-only directory (`PrivateNpmCache`, dropped with the guard) and is created with
/// `create_new` and mode 0600 at open, so a planted file or symlink is never followed and the token is never readable
/// by another user (audit S8-F3).
struct TempNpmrc(
    std::path::PathBuf,
    #[allow(dead_code)] crate::version::PrivateNpmCache,
);

impl std::ops::Deref for TempNpmrc {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempNpmrc {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempNpmrc {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Failed to remove temp .npmrc file: {}", e);
        }
    }
}

/// The user's own npm config (`NPM_CONFIG_USERCONFIG`, else `~/.npmrc`); empty when there is none or it cannot be read.
fn existing_user_npmrc() -> String {
    let path = std::env::var_os("NPM_CONFIG_USERCONFIG")
        .or_else(|| std::env::var_os("npm_config_userconfig"))
        .map(std::path::PathBuf::from)
        .or_else(|| fuigo_dirs::home_dir().map(|h| h.join(".npmrc")));
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}

/// Creates a temporary .npmrc file with the NPM token if present.
/// Returns its guard, or None if no token was set.
fn create_temp_npmrc(npm_registry: Option<&str>) -> Result<Option<TempNpmrc>> {
    if let Ok(token) = std::env::var("NPM_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            let dir = crate::version::PrivateNpmCache::create()?;
            let npmrc_path = dir.0.join(format!(".npmrc-{}-install", std::process::id()));
            let registry_host = npm_registry
                .and_then(|r| reqwest::Url::parse(r).ok())
                .map(|u| {
                    let host = u.host_str().unwrap_or("registry.npmjs.org");
                    let port_suffix = u.port().map(|p| format!(":{}", p)).unwrap_or_default();
                    format!("{}{}{}", host, port_suffix, u.path().trim_end_matches('/'))
                })
                .unwrap_or_else(|| "registry.npmjs.org".to_string());
            // npm's `--userconfig` replaces the user's file, so carry its prefix, proxy and CA settings over; the token line
            // comes last so it wins over any older token for the same host.
            let mut npmrc_content = existing_user_npmrc();
            if !npmrc_content.is_empty() && !npmrc_content.ends_with('\n') {
                npmrc_content.push('\n');
            }
            npmrc_content.push_str(&format!("//{}/:_authToken={}\n", registry_host, token));
            // The guard (and so the directory) exists before the token is written, so every failure below still
            // removes both.
            let guard = TempNpmrc(npmrc_path, dir);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            std::io::Write::write_all(&mut options.open(&guard.0)?, npmrc_content.as_bytes())?;
            return Ok(Some(guard));
        }
    }
    Ok(None)
}

/// Check if other fuigo processes are running (macOS only).
///
/// On macOS, `npm i -g` replaces the vendored binary in node_modules in-place.
/// Any fuigo process running from that vendored path will be SIGKILL'd by the kernel.
/// macOS (Apple Silicon in particular) can no longer verify the code signature of the mmap'd executable pages once the backing inode is unlinked.
///
/// While the npm launcher (fuigo-install.js) now uses versioned binaries under ~/.fuigo/bin/
/// (so processes launched from there are safe), older installations or npx
/// invocations may still be running the vendored binary directly.
#[cfg(target_os = "macos")]
fn warn_if_other_fuigo_processes_running() {
    let my_pid = std::process::id().to_string();
    let Ok(pgrep) = crate::npm_command::trusted_program("pgrep") else {
        return;
    };
    let mut cmd = Command::new(pgrep);
    cmd.args(["-f", "fuigo"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    fuigo_tools::util::detach_std_command(&mut cmd);
    if let Ok(output) = cmd.output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let other_pids: Vec<&str> = stdout
            .lines()
            .map(|l| l.trim())
            .filter(|pid| !pid.is_empty() && *pid != my_pid)
            .collect();
        if !other_pids.is_empty() {
            fuigo_tty_utils::cli_eprintln!(
                "  ⚠ Warning: {} other fuigo process(es) detected.",
                other_pids.len()
            );
            fuigo_tty_utils::cli_eprintln!(
                "    Processes running from the npm vendored binary path may be"
            );
            fuigo_tty_utils::cli_eprintln!(
                "    killed by macOS when npm replaces the package files."
            );
            fuigo_tty_utils::cli_eprintln!(
                "    Consider closing other fuigo sessions before updating."
            );
            fuigo_tty_utils::cli_eprintln!();
        }
    }
}

/// Test-only entry point: invokes the private [`install_npm`] for tests that swap in a fake `npm` via PATH.
#[doc(hidden)]
pub async fn install_npm_for_test(
    target: Option<&str>,
    channel: &str,
    npm_registry: Option<&str>,
) -> Result<()> {
    install_npm(target, channel, npm_registry).await
}

/// Test-only entry point: the npm branch of [`run_install_script`] (registry preflight, then the bounded install).
#[doc(hidden)]
pub async fn install_npm_checked_for_test(
    target: Option<&str>,
    channel: &str,
    npm_registry: Option<&str>,
    preflight_timeout: Duration,
    install_timeout: Duration,
) -> Result<()> {
    install_npm_checked(
        target,
        channel,
        npm_registry,
        preflight_timeout,
        install_timeout,
    )
    .await
}

/// Wall-clock bound on `npm i -g` (P145). With the registry down npm retried silently for more than 400 s on Windows;
/// the preflight in [`install_npm_checked`] now catches that case in seconds, and this bound stops an install that
/// still stalls (a registry that answers the preflight and then hangs). Generous: the platform package is ~150 MB.
const NPM_INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The npm install path: confirm the registry answers for the exact package version first (bounded, no stale cache),
/// so an unreachable registry fails fast with nothing touched, then run the bounded `npm i -g` (P145).
async fn install_npm_checked(
    target: Option<&str>,
    channel: &str,
    npm_registry: Option<&str>,
    preflight_timeout: Duration,
    install_timeout: Duration,
) -> Result<()> {
    let spec = npm_install_spec(target, channel);
    // The same credentials the install will use: a private registry answers the preflight only with them.
    let temp_npmrc = create_temp_npmrc(npm_registry)?;
    let preflight = crate::version::npm_view_version(
        &spec,
        npm_registry,
        temp_npmrc.as_ref().map(|t| t.0.as_path()),
        preflight_timeout,
    )
    .await;
    drop(temp_npmrc);
    if let Err(e) = preflight {
        anyhow::bail!(
            "cannot install {spec}: the npm registry{} did not answer ({e:#}). Nothing was changed; the installed Fuigo is \
             untouched. Check your network or registry and run `fuigo update` again.",
            npm_registry
                .map(|r| format!(" {}", fuigo_auth::redact_url(r)))
                .unwrap_or_default()
        );
    }
    install_npm_with_timeout(target, channel, npm_registry, install_timeout).await
}

/// `fuigo@<version>`, or the channel's dist-tag when no version was resolved.
fn npm_install_spec(target: Option<&str>, channel: &str) -> String {
    match target {
        Some(ver) => format!("fuigo@{ver}"),
        None => format!(
            "fuigo@{}",
            if channel == "alpha" {
                "alpha"
            } else {
                "latest"
            }
        ),
    }
}

async fn install_npm(
    target: Option<&str>,
    channel: &str,
    npm_registry: Option<&str>,
) -> Result<()> {
    install_npm_with_timeout(target, channel, npm_registry, NPM_INSTALL_TIMEOUT).await
}

async fn install_npm_with_timeout(
    target: Option<&str>,
    channel: &str,
    npm_registry: Option<&str>,
    timeout: Duration,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    warn_if_other_fuigo_processes_running();

    let version_arg = match target {
        Some(_) => npm_install_spec(target, channel),
        None => {
            // All current callers resolve the version via get_latest_version (max(stable, alpha) for the alpha channel) before reaching here
            // Falling back to a raw dist-tag would bypass that logic, so warn loudly if this path is ever hit
            tracing::warn!(
                channel,
                "install_npm called without a resolved version, falling back to dist-tag"
            );
            format!(
                "fuigo@{}",
                if channel == "alpha" {
                    "alpha"
                } else {
                    "latest"
                }
            )
        }
    };

    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} Installing via npm...")
            .unwrap(),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let mut cmd = crate::npm_command::npm_invocation()?.tokio_command();
    cmd.args(["i", "-g", &version_arg]);
    if let Some(registry) = npm_registry {
        cmd.arg(format!("--registry={}", registry));
    }

    // Use a temporary .npmrc to avoid exposing the token in process lists or shell history.
    let temp_npmrc = create_temp_npmrc(npm_registry)?;
    if let Some(ref npmrc) = temp_npmrc {
        cmd.arg(format!("--userconfig={}", npmrc.0.display()));
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        // inherit, not piped; same rationale as run_update_subcommand
        .stderr(Stdio::inherit());
    fuigo_tools::util::detach_command(&mut cmd);
    let ran = crate::npm_command::run_tree_bounded(&mut cmd, timeout).await;
    drop(temp_npmrc);

    pb.finish_and_clear();

    let status = match ran? {
        crate::npm_command::Bounded::Done(output) => output.status,
        crate::npm_command::Bounded::TimedOut => anyhow::bail!(
            "npm install of {version_arg} did not finish within {} s and was stopped. \
             If `fuigo --version` no longer works, reinstall with: npm i -g fuigo",
            timeout.as_secs()
        ),
    };
    if !status.success() {
        anyhow::bail!("npm install failed. Please try again.");
    }
    // The npm package has no install script (npm 11 warns about every package with one), so nothing has pointed
    // `~/.fuigo/bin/fuigo` at the new version yet. The leader and the post-update restart both exec that path, so a
    // success reported before this step would restart the OLD binary, which would see the newer registry version and
    // reinstall it on every check.
    if let Err(e) = run_npm_setup(target, npm_registry, NPM_SETUP_TIMEOUT).await {
        let version = target.unwrap_or("latest");
        record_setup_failure(version);
        tracing::error!(version, "npm setup step failed: {e:#}");
        anyhow::bail!(
            "npm installed {version_arg} but its setup step failed: {e:#}. ~/.fuigo/bin/fuigo was not moved to the new \
             version. Background updates will not retry this version for {} hours; to finish by hand run `fuigo update` \
             again or `npm i -g {version_arg}`.",
            NPM_SETUP_BACKOFF.as_secs() / 3600
        );
    }
    clear_setup_failure();
    fuigo_tty_utils::cli_eprintln!();
    Ok(())
}

/// Bound on the setup step (decompressing the ~150 MB platform binary and linking it).
const NPM_SETUP_TIMEOUT: Duration = Duration::from_secs(120);
/// After a failed setup step, automatic updates (not an explicit `fuigo update`) leave that version alone this long,
/// so a broken package cannot make every launch and every hourly leader check re-run the large npm install.
const NPM_SETUP_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);

fn setup_failure_marker() -> std::path::PathBuf {
    fuigo_home().join(".npm-setup-failed")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn record_setup_failure(version: &str) {
    let path = setup_failure_marker();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, format!("{version}\n{}\n", unix_now()));
}

fn clear_setup_failure() {
    let _ = std::fs::remove_file(setup_failure_marker());
}

/// Whether a setup step for exactly `version` failed within [`NPM_SETUP_BACKOFF`].
fn setup_failed_recently(version: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(setup_failure_marker()) else {
        return false;
    };
    let mut lines = text.lines();
    let (Some(v), Some(ts)) = (
        lines.next(),
        lines.next().and_then(|t| t.trim().parse::<u64>().ok()),
    ) else {
        return false;
    };
    v == version && unix_now().saturating_sub(ts) < NPM_SETUP_BACKOFF.as_secs()
}

/// Marker holding the one version whose binary downloaded fine but would not start on this machine.
fn start_failure_marker() -> std::path::PathBuf {
    fuigo_home().join(".update-start-failed")
}

/// Latch `version`: automatic updates leave it alone until a newer version is out.
/// An explicit `fuigo update` still tries it (and shows why it fails).
fn record_start_failure(version: &str) {
    let path = start_failure_marker();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, format!("{version}\n"));
}

fn latched_start_failure() -> Option<String> {
    let text = std::fs::read_to_string(start_failure_marker()).ok()?;
    let v = text.lines().next()?.trim();
    (!v.is_empty()).then(|| v.to_owned())
}

/// Drop the latch once `version` (the latched one) has installed and started.
fn clear_start_failure_for(version: &str) {
    if latched_start_failure().as_deref() == Some(version) {
        let _ = std::fs::remove_file(start_failure_marker());
    }
}

/// Why an automatic (unprompted) update must not start for a target version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoUpdateBlock {
    /// A sandbox profile confines this process, and an update started from it would inherit the confinement.
    Confined,
    /// That exact version already failed to start on this machine.
    FailedToStart,
}

fn auto_update_block_for(
    confined: bool,
    latched: Option<&str>,
    target: &str,
) -> Option<AutoUpdateBlock> {
    if confined {
        Some(AutoUpdateBlock::Confined)
    } else if latched == Some(target) {
        Some(AutoUpdateBlock::FailedToStart)
    } else {
        None
    }
}

fn auto_update_block(target: &str) -> Option<AutoUpdateBlock> {
    auto_update_block_for(
        fuigo_sandbox::requested_confinement_profile().is_some() || fuigo_sandbox::is_confined(),
        latched_start_failure().as_deref(),
        target,
    )
}

fn auto_update_block_notice(block: AutoUpdateBlock, target: &str) -> String {
    match block {
        AutoUpdateBlock::Confined => format!(
            "Fuigo is running confined in a sandbox, so it does not update on its own. \
             Run `fuigo update` to install {target}."
        ),
        AutoUpdateBlock::FailedToStart => format!(
            "Fuigo {target} failed to start on this machine, so automatic updates skip it until a newer \
             version is out. Run `fuigo update` to see why."
        ),
    }
}

/// Test hook: the notice an automatic update of `target` would give instead of starting, if any.
#[doc(hidden)]
pub fn auto_update_block_notice_for_test(target: &str) -> Option<String> {
    auto_update_block(target).map(|b| auto_update_block_notice(b, target))
}

/// The registry to record in config.toml by the setup step: only one without embedded credentials.
fn registry_safe_to_record(registry: &str) -> bool {
    url::Url::parse(registry)
        .map(|u| u.username().is_empty() && u.password().is_none())
        .unwrap_or(false)
}

/// After `npm i -g`: run the freshly installed package's own setup step synchronously
/// (`node <global root>/fuigo/bin/fuigo-bootstrap.js` with `FUIGO_INSTALL_ONLY=1`; no exec of the binary), then confirm
/// `~/.fuigo/bin/fuigo` points at the installed version. Works the same for npm 10 and below and npm 11, which differ
/// only in whether npm itself runs install scripts; this package has none on either.
///
/// Finding the package directory. `npm root -g` is tried first, but npm 11 masks any path segment that looks like a
/// UUID as `***` in everything it prints (`npm root -g --json`, `npm prefix -g`, `npm ls -g --parseable` too), so a
/// global prefix such as `/home/u/3f2b9c1e-8d4a-4f6b-9a7c-1e2d3f4a5b6c/g` comes back unusable. Then the setup step
/// is run through `npm explore -g fuigo -- node bin/fuigo-bootstrap.js` instead: npm itself resolves the directory
/// and starts the child there, so no printed path is parsed. The child reports its version through a file named in
/// `FUIGO_INSTALL_REPORT` (its own stdout is not npm output, but a file needs no parsing of a terminal stream).
async fn run_npm_setup(
    target: Option<&str>,
    npm_registry: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    match npm_root_global().await {
        Ok(root) if root_is_usable(&root) => {
            let pkg_dir = std::path::Path::new(&root).join("fuigo");
            if pkg_dir.join("package.json").is_file() {
                return run_npm_setup_at(&pkg_dir, target, npm_registry, timeout).await;
            }
            tracing::warn!(root, "npm root -g has no fuigo package; trying npm explore");
        }
        Ok(root) => tracing::warn!(
            root,
            "npm masked or emptied the global root; trying npm explore"
        ),
        Err(e) => tracing::warn!("npm root -g unusable ({e:#}); trying npm explore"),
    }
    run_npm_setup_via_explore(target, npm_registry, timeout).await
}

/// `npm root -g` stdout, trimmed.
async fn npm_root_global() -> Result<String> {
    let mut root_cmd = crate::npm_command::npm_invocation()?.tokio_command();
    root_cmd.args(["root", "-g"]);
    root_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    fuigo_tools::util::detach_command(&mut root_cmd);
    match crate::npm_command::run_tree_bounded(&mut root_cmd, Duration::from_secs(30)).await? {
        crate::npm_command::Bounded::Done(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        crate::npm_command::Bounded::Done(out) => {
            anyhow::bail!("`npm root -g` failed with {}", out.status)
        }
        crate::npm_command::Bounded::TimedOut => {
            anyhow::bail!("`npm root -g` did not answer in 30 s")
        }
    }
}

/// A printed root is only usable when it is non-empty and npm did not mask part of it (`***`).
fn root_is_usable(root: &str) -> bool {
    !root.is_empty() && !root.contains("***")
}

/// The environment of the setup step, shared by both ways of starting it.
fn apply_setup_env(
    cmd: &mut tokio::process::Command,
    home: &std::path::Path,
    npm_registry: Option<&str>,
) {
    cmd.env("FUIGO_INSTALL_ONLY", "1");
    cmd.env("FUIGO_HOME", home);
    if let Some(registry) = npm_registry
        && registry_safe_to_record(registry)
    {
        cmd.env("FUIGO_NPM_REGISTRY", registry);
    }
}

/// Run the setup step as `node <pkg_dir>/bin/fuigo-bootstrap.js`, for a package directory read from `npm root -g`.
async fn run_npm_setup_at(
    pkg_dir: &std::path::Path,
    target: Option<&str>,
    npm_registry: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    let manifest = std::fs::read_to_string(pkg_dir.join("package.json")).with_context(|| {
        format!(
            "the installed package was not found at {}",
            pkg_dir.display()
        )
    })?;
    let installed: String = serde_json::from_str::<serde_json::Value>(&manifest)?
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .context("the installed package.json has no version")?;
    if let Some(want) = target
        && want != installed
    {
        anyhow::bail!("npm reported success but installed fuigo@{installed}, not fuigo@{want}");
    }

    let script = pkg_dir.join("bin").join("fuigo-bootstrap.js");
    let home = fuigo_home();
    let mut cmd = tokio::process::Command::new(crate::npm_command::trusted_program("node")?);
    cmd.arg(&script)
        // Never the user's project: the node side looks up the npm registry from this directory.
        .current_dir(if home.is_dir() {
            home.clone()
        } else {
            std::env::temp_dir()
        })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    apply_setup_env(&mut cmd, &home, npm_registry);
    fuigo_tools::util::detach_command(&mut cmd);
    match crate::npm_command::run_tree_bounded(&mut cmd, timeout).await? {
        crate::npm_command::Bounded::Done(out) if out.status.success() => {}
        crate::npm_command::Bounded::Done(out) => {
            anyhow::bail!("`node {}` exited with {}", script.display(), out.status)
        }
        crate::npm_command::Bounded::TimedOut => {
            anyhow::bail!(
                "`node {}` did not finish within {} s",
                script.display(),
                timeout.as_secs()
            )
        }
    }
    if !canonical_points_at(&installed) {
        anyhow::bail!(
            "{} does not point at fuigo-{installed} after the setup step",
            fuigo_application().display()
        );
    }
    Ok(installed)
}

/// Run the setup step through `npm explore -g fuigo -- node bin/fuigo-bootstrap.js` (see [`run_npm_setup`]).
async fn run_npm_setup_via_explore(
    target: Option<&str>,
    npm_registry: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    let home = fuigo_home();
    let _ = std::fs::create_dir_all(&home);
    let report = home.join(format!(".npm-setup-report.{}", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let mut cmd = crate::npm_command::npm_invocation()?.tokio_command();
    cmd.args([
        "explore",
        "-g",
        "fuigo",
        "--",
        "node",
        "bin/fuigo-bootstrap.js",
    ])
    .current_dir(if home.is_dir() {
        home.clone()
    } else {
        std::env::temp_dir()
    })
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::inherit())
    .env("FUIGO_INSTALL_REPORT", &report);
    if let Some(want) = target {
        // Refuse before touching ~/.fuigo/bin when npm installed some other version.
        cmd.env("FUIGO_INSTALL_EXPECT_VERSION", want);
    }
    apply_setup_env(&mut cmd, &home, npm_registry);
    fuigo_tools::util::detach_command(&mut cmd);
    let ran = crate::npm_command::run_tree_bounded(&mut cmd, timeout).await;
    let reported = std::fs::read_to_string(&report);
    let _ = std::fs::remove_file(&report);
    match ran? {
        crate::npm_command::Bounded::Done(out) if out.status.success() => {}
        crate::npm_command::Bounded::Done(out) => {
            anyhow::bail!(
                "`npm explore -g fuigo` (setup step) exited with {}",
                out.status
            )
        }
        crate::npm_command::Bounded::TimedOut => {
            anyhow::bail!(
                "`npm explore -g fuigo` (setup step) did not finish within {} s",
                timeout.as_secs()
            )
        }
    }
    let installed: String = serde_json::from_str::<serde_json::Value>(
        &reported.context("the setup step wrote no report")?,
    )?
    .get("version")
    .and_then(|v| v.as_str())
    .map(str::to_string)
    .context("the setup report has no version")?;
    if let Some(want) = target
        && want != installed
    {
        anyhow::bail!("npm reported success but installed fuigo@{installed}, not fuigo@{want}");
    }
    if !canonical_points_at(&installed) {
        anyhow::bail!(
            "{} does not point at fuigo-{installed} after the setup step",
            fuigo_application().display()
        );
    }
    Ok(installed)
}

/// Whether `~/.fuigo/bin/fuigo` now runs the versioned binary `fuigo-<version>` next to it.
fn canonical_points_at(version: &str) -> bool {
    let app = fuigo_application();
    let Some(dir) = app.parent() else {
        return false;
    };
    let name = format!("fuigo-{version}{}", if cfg!(windows) { ".exe" } else { "" });
    if !dir.join(&name).is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        std::fs::read_link(&app).ok().as_deref() == Some(std::path::Path::new(&name))
    }
    #[cfg(not(unix))]
    {
        // Windows copies the versioned binary over fuigo.exe (symlinks need elevation).
        same_file_content(&app, &dir.join(&name))
    }
}

/// Whether two files hold the same bytes: lengths first, then a streaming comparison. A length-only test
/// treats two builds of equal size as the same binary (audit S8-F12).
#[cfg_attr(unix, allow(dead_code))]
fn same_file_content(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::io::Read;
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let Ok(n) = fa.read(&mut ba) else {
            return false;
        };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

/// Test-only: the back-off check, so tests can assert on it without a network round trip.
#[doc(hidden)]
pub fn npm_setup_failed_recently_for_test(version: &str) -> bool {
    setup_failed_recently(version)
}

pub async fn apply_channel_switch(channel_switch: Option<&str>, update_config: &mut UpdateConfig) {
    // A local or npx copy never updates, so it must not rewrite the shared channel either.
    if is_npm_local_copy() {
        return;
    }
    if let Some(ch) = channel_switch
        && update_config.channel != ch
    {
        let _ = config::update_config(|st| {
            st.cli.channel = Some(ch.to_string());
        })
        .await;
        update_config.channel = ch.to_string();
        fuigo_tty_utils::cli_eprintln!("Switched to {} channel.", fuigo_tty_utils::untrusted(&ch));
    }
}

/// Run the `fuigo update` command.
/// Returns `Ok(Some(version))` when the target version is present on disk afterwards.
/// That covers both a version installed by this call and one found already installed (e.g. by a concurrent background download).
/// Returns `Ok(None)` when there is no installer or no applicable target.
/// Callers use the returned version to signal a running leader to relaunch onto the new binary (see the pager's post-update leader relaunch).
/// That signal must fire even when the download itself was skipped, so a stale leader still picks up a binary someone else installed.
pub async fn run_update(
    force: bool,
    pinned_version: Option<&str>,
    channel_switch: Option<&str>,
    update_config: &mut UpdateConfig,
    trigger: CliUpdateTrigger,
) -> Result<Option<String>> {
    apply_channel_switch(channel_switch, update_config).await;
    let installer = match get_installer().await {
        Some(i) => i,
        None if is_npm_local_copy() => {
            fuigo_tty_utils::cli_eprintln!("{}", NPM_LOCAL_UPDATE_HINT);
            return Ok(None);
        }
        None => {
            if let Some(message) = other_manager_update_message(pinned_version, update_config).await
            {
                fuigo_tty_utils::cli_eprintln!("{message}");
                return Ok(None);
            }
            fuigo_tty_utils::cli_eprintln!(
                "Auto-update is not available for manual installations."
            );
            return Ok(None);
        }
    };
    // Persist installer if not already saved
    let cfg = config::load_config().await;
    if cfg.cli.installer.is_none() {
        let _ = config::update_config(|st| {
            st.cli.installer = Some(installer.to_string());
        })
        .await;
    }

    heal_managed_install(installer).await;

    let current_version = get_installed_fuigo_version();
    let policy = config::VersionPolicy::resolve();

    // When --version is given, skip the latest-version check and install directly
    if let Some(version) = pinned_version {
        if let Err(e) = crate::version_policy::check_install_target(&policy, version) {
            anyhow::bail!("{e}");
        }
        fuigo_tty_utils::cli_eprintln!(
            "Installing Fuigo {} (current: {})...",
            fuigo_tty_utils::untrusted(&version),
            fuigo_tty_utils::untrusted(&current_version)
        );
        fuigo_tty_utils::cli_eprintln!();
        run_install_script(installer, Some(version), update_config, trigger).await?;
        refresh_deployment_config().await;
        if let Err(e) = config::update_config(|st| {
            st.cli.auto_update = Some(false);
        })
        .await
        {
            tracing::warn!("Failed to persist auto_update=false for pinned install: {e}");
        }
        fuigo_tty_utils::cli_eprintln!(
            "  ✓ fuigo v{} installed successfully!",
            fuigo_tty_utils::untrusted(&version)
        );
        fuigo_tty_utils::cli_eprintln!("  Please restart Fuigo.");
        return Ok(Some(version.to_string()));
    }

    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("  {spinner:.cyan} Checking for updates...")
            .unwrap(),
    );
    pb.enable_steady_tick(Duration::from_millis(100));
    let plan = fetch_update_plan(installer, update_config, &policy).await?;
    pb.finish_and_clear();

    let (latest_version, install_target) = match plan {
        UpdatePlan::Skip { latest } => {
            // Cache so an explicit `fuigo update` doesn't re-prompt every run.
            let stable_ptr = try_fetch_stable_pointer().await;
            write_version_cache(&latest, stable_ptr.as_deref()).await;
            fuigo_tty_utils::cli_eprintln!(
                "The latest release ({}) is not an allowed update; \
                 keeping the current version ({}).",
                fuigo_tty_utils::untrusted(&latest),
                fuigo_tty_utils::untrusted(&current_version)
            );
            refresh_deployment_config().await;
            return Ok(None);
        }
        UpdatePlan::Unavailable { latest, target } => {
            anyhow::bail!(
                "The required minimum version ({target}) is newer than the latest \
                 available release ({latest}). Contact your administrator."
            );
        }
        UpdatePlan::Install { latest, target } => (latest, target),
    };
    if install_target != latest_version {
        fuigo_tty_utils::cli_eprintln!(
            "Latest available is {}, but your configured version range \
             allows {}; installing that instead.",
            fuigo_tty_utils::untrusted(&latest_version),
            fuigo_tty_utils::untrusted(&install_target)
        );
    }

    // What's on disk wins over this process's compiled-in version
    // A concurrent or earlier updater (TUI background download, leader hourly checker) may already have installed the target
    // In that case there is nothing to download
    // Gated on the installer maintaining the managed symlink
    // For npm a leftover symlink would lie (see `disk_version_for_installer`)
    let effective_current =
        disk_version_for_installer(installer).unwrap_or_else(|| current_version.clone());

    if !force {
        match needs_update(
            &effective_current,
            &install_target,
            &update_config.channel,
            installer_allows_downgrade(installer),
        ) {
            Some(true) => {}
            Some(false) => {
                // An explicit channel switch (--stable / --alpha) can target a different version
                // Install it even though the current version is "newer" by semver
                // This handles switching from alpha 0.2.X back to stable 0.1.220 where 0.2.X > 0.1.220
                if channel_switch.is_some() && effective_current != install_target {
                    // Fall through to install
                } else {
                    let stable_ptr = try_fetch_stable_pointer().await;
                    write_version_cache(&install_target, stable_ptr.as_deref()).await;
                    fuigo_tty_utils::cli_eprintln!(
                        "Already up to date ({}).",
                        fuigo_tty_utils::untrusted(&effective_current)
                    );
                    // Retry if a prior sync failed.
                    refresh_deployment_config().await;
                    // The target is on disk even though this call installed nothing
                    // Report it so the caller still signals stale leaders to relaunch onto it
                    // Signalling is directional and skips leaders already at/after this version
                    // When the target is LOWER (a no-downgrade installer kept what it has), report what is kept instead,
                    // so leaders older than it are still signalled (Astra P110 r3 #2)
                    let kept_higher = matches!(
                        (semver::Version::parse(&effective_current), semver::Version::parse(&install_target)),
                        (Ok(kept), Ok(target)) if target < kept
                    );
                    return Ok(Some(if kept_higher {
                        effective_current
                    } else {
                        install_target
                    }));
                }
            }
            None => {
                // Distinguish parse failure from unsupported channel.
                let parse_ok = semver::Version::parse(&effective_current).is_ok()
                    && semver::Version::parse(&install_target).is_ok();
                if parse_ok {
                    anyhow::bail!(
                        "Unsupported release channel '{}' (current={}, target={}). \
                         Supported channels: stable, alpha, enterprise. \
                         Use --stable or --alpha to override, or set [cli] channel in config.toml.",
                        update_config.channel,
                        effective_current,
                        install_target
                    );
                } else {
                    anyhow::bail!(
                        "Failed to parse versions (current={}, target={})",
                        effective_current,
                        install_target
                    );
                }
            }
        }
    }

    let target_version = if force
        && !needs_update(
            &effective_current,
            &install_target,
            &update_config.channel,
            installer_allows_forced_downgrade(installer),
        )
        .unwrap_or(true)
    {
        fuigo_tty_utils::cli_eprintln!(
            "Forcing reinstall of Fuigo {} (already up to date)",
            fuigo_tty_utils::untrusted(&effective_current)
        );
        &effective_current
    } else {
        fuigo_tty_utils::cli_eprintln!(
            "Updating Fuigo {} → {}",
            fuigo_tty_utils::untrusted(&effective_current),
            fuigo_tty_utils::untrusted(&install_target)
        );
        &install_target
    };

    fuigo_tty_utils::cli_eprintln!();
    run_install_script(installer, Some(target_version), update_config, trigger).await?;
    // Fetch the stable pointer now so the new binary has it immediately for channel_label() display
    // Otherwise it would wait for the next TTL-gated update check (~30 min)
    let stable_ptr = try_fetch_stable_pointer().await;
    write_version_cache(target_version, stable_ptr.as_deref()).await;
    refresh_deployment_config().await;
    fuigo_tty_utils::cli_eprintln!(
        "  ✓ fuigo v{} installed successfully!",
        fuigo_tty_utils::untrusted(&target_version)
    );

    if !force && std::env::var_os("FUIGO_AUTO_UPDATE").is_none() {
        fuigo_tty_utils::cli_eprintln!("  Please restart Fuigo.");
    }
    Ok(Some(target_version.to_string()))
}

/// Refresh managed config post-update (best-effort, staleness-gated), for deployment-key and team principals alike.
async fn refresh_deployment_config() {
    if !fuigo_shell::managed_config::has_principal() {
        return;
    }
    if !fuigo_shell::managed_config::is_fetch_enabled() {
        return;
    }
    // Clear a logged-out team's files before deciding to fetch (mirrors the loop).
    fuigo_shell::managed_config::clear_orphan();
    if !fuigo_shell::config::is_managed_config_stale_for(
        &fuigo_shell::managed_config::current_serving_identity(),
    ) {
        return;
    }
    match fuigo_shell::managed_config::sync().await {
        Ok(true) => fuigo_tty_utils::cli_eprintln!("  Applied managed configuration."),
        Ok(false) => tracing::debug!("no managed configuration to apply"),
        // Auth issues aren't actionable mid-update: quiet here, loud on `fuigo setup`.
        Err(e) if e.is_auth_rejection() => tracing::debug!("managed config not applied: {e}"),
        Err(e) if e.is_retryable() => {
            tracing::debug!("managed config refresh failed: {e}");
            fuigo_tty_utils::cli_eprintln!(
                "  Couldn't apply managed configuration. Run `fuigo setup` to retry."
            );
        }
        Err(e) => fuigo_tty_utils::cli_eprintln!(
            "  Couldn't apply managed configuration. {}",
            fuigo_tty_utils::untrusted(&e)
        ),
    }
}

#[cfg(test)]
#[path = "auto_update_tests.rs"]
mod tests;
