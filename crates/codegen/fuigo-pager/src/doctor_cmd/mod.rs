use std::io::{IsTerminal as _, Write};
use std::path::Path;

use anyhow::Result;

use crate::diagnostics::{DiagnosticReport, FixActivation, FixPlan, ShellKind};

mod human;
mod json;
mod report;

pub(crate) use report::{SystemFacts, system_facts};

pub const SCHEMA_VERSION: &str = "1";

#[derive(Clone, Debug, Default, Eq, PartialEq, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct DoctorArgs {
    /// Print the diagnostic report as JSON.
    #[arg(long)]
    pub json: bool,
    /// Print a Markdown summary of this machine to paste into a bug report. Nothing is sent anywhere; secrets, URLs,
    /// headers and environment values are left out.
    #[arg(long, conflicts_with = "json")]
    pub report: bool,
    /// With `--report`: also save the report and a redacted trace of this folder's latest session as a ZIP under
    /// ~/.fuigo/diagnostics/ (readable only by you). Nothing is uploaded.
    #[arg(long, requires = "report")]
    pub zip: bool,
    #[command(subcommand)]
    pub command: Option<DoctorCommand>,
}

#[derive(Clone, Debug, Eq, PartialEq, clap::Subcommand)]
pub enum DoctorCommand {
    /// Apply an automatic fix.
    Fix(FixArgs),
}

#[derive(Clone, Debug, Eq, PartialEq, clap::Args)]
pub struct FixArgs {
    /// Named fix to apply. Omit it to list available automatic fixes.
    pub id: Option<String>,
    /// Apply the displayed changes without confirmation.
    #[arg(long, requires = "id")]
    pub yes: bool,
}

pub fn run(args: DoctorArgs) -> Result<()> {
    match args.command {
        None if args.report => run_markdown_report(
            args.zip,
            &mut fuigo_tty_utils::best_effort_stdout::display_stdout(),
        ),
        None => run_report(
            args.json,
            &mut fuigo_tty_utils::best_effort_stdout::display_stdout(),
        ),
        Some(DoctorCommand::Fix(fix)) => run_fix(
            fix,
            std::io::stdin().is_terminal(),
            &mut std::io::stdin().lock(),
            &mut fuigo_tty_utils::best_effort_stdout::display_stdout(),
        ),
    }
}

pub fn run_with_writer(args: DoctorArgs, writer: &mut impl Write) -> Result<()> {
    match args.command {
        None if args.report => run_markdown_report(args.zip, writer),
        None => run_report(args.json, writer),
        Some(_) => anyhow::bail!("Doctor fixes require interactive input and output."),
    }
}

/// `fuigo doctor --report`: the Markdown summary, printed; with `--zip` also saved locally with a redacted trace.
fn run_markdown_report(zip: bool, writer: &mut impl Write) -> Result<()> {
    let san = report::Sanitizer::from_env();
    let text = report::render(&report::collect(), &san);
    write!(writer, "{text}")?;
    if zip {
        let dir = fuigo_dirs::fuigo_home().join("diagnostics");
        let trace = latest_session_trace();
        if let Err(why) = &trace {
            fuigo_tty_utils::cli_eprintln!("No session trace in the ZIP ({why}); report only");
        }
        let (id, bytes) = match trace {
            Ok((id, bytes)) => (Some(id), Some(bytes)),
            Err(_) => (None, None),
        };
        let path = write_diagnostic_zip(&dir, &text, bytes.as_deref())?;
        let with = id.map_or(String::new(), |id| {
            format!(" with the trace of session {id}")
        });
        fuigo_tty_utils::cli_eprintln!(
            "Saved {}{with} (local only; nothing was uploaded)",
            fuigo_tty_utils::untrusted(path.display())
        );
    }
    Ok(())
}

/// The session `--zip` packs: any kind (headless runs count), never an unused husk, ordered like
/// `most_recent_local_summary_for_cwd_in_view` (`last_active_at` else `updated_at`, then the smaller id).
fn pick_zip_session(
    summaries: Vec<fuigo_shell::session::persistence::Summary>,
) -> Option<fuigo_shell::session::persistence::Summary> {
    let key =
        |s: &fuigo_shell::session::persistence::Summary| s.last_active_at.unwrap_or(s.updated_at);
    summaries
        .into_iter()
        .filter(|s| !s.is_unused_optimistic_husk())
        .min_by(|a, b| {
            key(b)
                .cmp(&key(a))
                .then_with(|| a.info.id.0.as_ref().cmp(b.info.id.0.as_ref()))
        })
}

/// The id and redacted trace archive (`fuigo trace --local`'s) of the session [`pick_zip_session`] picks in this folder.
fn latest_session_trace() -> Result<(String, Vec<u8>), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = fuigo_paths::path_key(&cwd);
    let summaries = fuigo_shell::session::persistence::local_summaries_for_cwd_sync(
        &cwd,
        fuigo_shell::session::persistence::RecentSessionSelection::Any,
    )
    .map_err(|e| e.to_string())?;
    let latest = pick_zip_session(summaries).ok_or("no session in this folder")?;
    let id = latest.info.id.to_string();
    let dir = crate::trace_cmd::find_session_dir(&id).map_err(|e| e.to_string())?;
    let config = fuigo_shell::config::load_agent_config_disk_only().map_err(|e| e.to_string())?;
    fuigo_shell::upload::install_upload_scrub();
    let tar = crate::trace_cmd::build_session_tar(&dir, &id, &config).map_err(|e| e.to_string())?;
    Ok((id, tar))
}

/// Write `report.md` and, when given, `trace.tar.gz` (already redacted) into a new owner-only ZIP under `dir`.
fn write_diagnostic_zip(
    dir: &Path,
    report_md: &str,
    trace: Option<&[u8]>,
) -> Result<std::path::PathBuf> {
    use anyhow::Context as _;
    std::fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // at-rest: outside-roots the ZIP lives in ~/.fuigo/diagnostics, not under sessions/ or logs/
    let (path, file) = (0..100)
        .find_map(|n| {
            let name = if n == 0 {
                format!("fuigo-diagnostics-{stamp}.zip")
            } else {
                format!("fuigo-diagnostics-{stamp}-{n}.zip")
            };
            let path = dir.join(name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                other => Some(other.map(|f| (path.clone(), f)).map_err(|e| (path, e))),
            }
        })
        .context("Failed to pick a free diagnostics file name")?
        .map_err(|(path, e)| anyhow::anyhow!("Failed to create {}: {e}", path.display()))?;
    let mut zip = zip::ZipWriter::new(file);
    let stored = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o600);
    zip.start_file("report.md", stored)?;
    zip.write_all(report_md.as_bytes())?;
    if let Some(trace) = trace {
        zip.start_file("trace.tar.gz", stored)?;
        zip.write_all(trace)?;
    }
    zip.finish()?;
    Ok(path)
}

fn run_report(json_output: bool, writer: &mut impl Write) -> Result<()> {
    let report = collect_report();
    write_report_with(
        &report,
        json_output,
        &report::sandbox_config_warnings(),
        writer,
    )?;
    // The JSON report is a pinned contract; the hooks listing is for people, so it follows the human report only.
    if !json_output {
        write!(writer, "{}", human::format_hooks_section(&collect_hooks()))?;
    }
    Ok(())
}

/// Every hook visible from the current directory, with its source, state, reason and fix hint.
fn collect_hooks() -> Vec<fuigo_hooks_plugins_types::HookInfo> {
    match std::env::current_dir() {
        Ok(cwd) => fuigo_shell::extensions::hooks::standalone_hook_infos(&cwd),
        Err(_) => Vec::new(),
    }
}

pub fn collect_report() -> DiagnosticReport {
    // Standalone path: pager startup never ran, so seed the terminal-theme rollout gate from the local tiers before the theme listing.
    crate::theme::cache::set_terminal_theme_enabled(crate::app::resolve_terminal_theme_enabled());
    let terminal = crate::terminal::standalone_terminal_context();
    let report = collect_report_with(crate::diagnostics::probes::collect_standalone(&terminal));
    configured_report_for_terminal(report, &terminal)
}

fn configured_report_for_terminal(
    report: DiagnosticReport,
    terminal: &crate::terminal::TerminalContext,
) -> DiagnosticReport {
    if terminal.is_ssh || terminal.is_official_vscode_remote {
        return report;
    }
    let configured = shell_home_and_kind().is_some_and(|(home, shell)| {
        crate::diagnostics::managed_alias_configured(&shell.config_path(&home), shell)
    });
    crate::diagnostics::configured_report(report, configured)
}

fn collect_report_with(
    snapshot: crate::diagnostics::probes::StandaloneDiagnosticSnapshot<'_>,
) -> DiagnosticReport {
    let mut report = compose_report(snapshot);
    crate::diagnostics::apply_voice_probe(&mut report, true);
    crate::diagnostics::apply_config_probe(&mut report);
    report
}

/// The snapshot composed through the shared view, with no host probe of its
/// own. [`collect_report_with`] adds the voice probe on top, and that probe
/// reads the machine's real audio devices: on a host with no input device it
/// appends an issue finding, which is a fact about the host rather than about
/// the composition. Tests that count findings drive this half.
fn compose_report(
    snapshot: crate::diagnostics::probes::StandaloneDiagnosticSnapshot<'_>,
) -> DiagnosticReport {
    crate::diagnostics::view(snapshot.into())
}

fn write_report(
    report: &DiagnosticReport,
    json_output: bool,
    writer: &mut impl Write,
) -> Result<()> {
    write_report_with(report, json_output, &[], writer)
}

fn write_report_with(
    report: &DiagnosticReport,
    json_output: bool,
    sandbox_warnings: &[String],
    writer: &mut impl Write,
) -> Result<()> {
    if json_output {
        json::write(report, sandbox_warnings, writer)
    } else {
        write!(writer, "{}", human::format(report))?;
        write!(
            writer,
            "{}",
            install_section(&crate::install_check::other_installs_on_path())
        )?;
        Ok(())
    }
}

/// The human report's note about another `fuigo` on PATH; empty when there is none.
fn install_section(others: &[crate::install_check::OtherInstall]) -> String {
    if others.is_empty() {
        return String::new();
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let mut out = String::from("\nInstalls\n");
    for other in others {
        out.push_str(&format!(
            "  warning  {}\n",
            fuigo_tty_utils::untrusted(crate::install_check::warning_text(
                &exe,
                fuigo_version::VERSION,
                other
            ))
        ));
    }
    out
}

fn run_fix(
    args: FixArgs,
    stdin_is_terminal: bool,
    input: &mut impl std::io::BufRead,
    writer: &mut impl Write,
) -> Result<()> {
    let terminal = crate::terminal::standalone_terminal_context();
    let Some(value) = args.id.as_deref() else {
        let report = configured_report_for_terminal(
            collect_report_with(crate::diagnostics::probes::collect_standalone_fix(
                &terminal, None,
            )),
            &terminal,
        );
        write!(
            writer,
            "{}",
            crate::diagnostics::format_applicable_automatic_fixes(&report, &terminal)
        )?;
        return Ok(());
    };
    let id = crate::diagnostics::resolve_fix_id(value)?;
    let report = configured_report_for_terminal(
        collect_report_with(crate::diagnostics::probes::collect_standalone_fix(
            &terminal,
            Some(id),
        )),
        &terminal,
    );
    let request = crate::diagnostics::FixRequest::from_environment(id)?;
    let plan = crate::diagnostics::plan_fix(request, &report, &terminal)?;
    apply_fix_plan(args, stdin_is_terminal, input, writer, &terminal, plan)
}

fn apply_fix_plan(
    args: FixArgs,
    stdin_is_terminal: bool,
    input: &mut impl std::io::BufRead,
    writer: &mut impl Write,
    terminal: &crate::terminal::TerminalContext,
    plan: FixPlan,
) -> Result<()> {
    write_fix_preview(&plan, writer)?;

    if !args.yes {
        if !stdin_is_terminal {
            anyhow::bail!(
                "Cannot apply this fix without confirmation. Run it in an interactive terminal or add `--yes`."
            );
        }
        write!(writer, "\nApply this fix? [y/N] ")?;
        writer.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(writer, "Fix cancelled.")?;
            return Ok(());
        }
    }

    let outcome = crate::diagnostics::apply_fix(plan)?;
    if outcome.activation() == FixActivation::SatisfiedNow {
        // Use the shell stored on the outcome (from planning), not `$SHELL`.
        // `$SHELL` may be missing or no longer match the shell the plan targeted.
        let post_report = crate::diagnostics::configured_report(
            collect_report_with(crate::diagnostics::probes::collect_standalone(terminal)),
            outcome.managed_alias_is_configured(),
        );
        if post_report
            .findings
            .iter()
            .any(|finding| finding.id == outcome.id())
        {
            anyhow::bail!(
                "The change was applied, but Doctor still reports `{}`.",
                outcome.id()
            );
        }
    } else if !crate::diagnostics::verify_persistent_fix(&outcome) {
        anyhow::bail!(
            "The change was applied, but Doctor could not verify `{}` in persistent configuration.",
            outcome.id()
        );
    }

    writeln!(
        writer,
        "\n{}",
        crate::diagnostics::format_fix_success(&outcome)
    )?;
    Ok(())
}

fn write_fix_preview(plan: &FixPlan, writer: &mut impl Write) -> std::io::Result<()> {
    write!(writer, "{}", crate::diagnostics::format_fix_preview(plan))
}

fn shell_home_and_kind() -> Option<(std::path::PathBuf, ShellKind)> {
    let home = fuigo_dirs::home_dir()?;
    let shell = std::env::var_os("SHELL")?;
    let kind = ShellKind::from_shell_path(Path::new(&shell))?;
    Some((home, kind))
}

#[cfg(test)]
mod tests;
