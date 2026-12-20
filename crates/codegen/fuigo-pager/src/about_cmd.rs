//! `fuigo about`: version, account and system details, as text or JSON (W-CLI-22).
//!
//! It composes what already exists: the version and channel `fuigo version` prints, the connections
//! `fuigo login --status` lists, and the machine facts `fuigo doctor --report` prints. It reads local state only:
//! no network, no sign-in.

use std::io::Write;

use anyhow::Result;
use serde_json::{Value, json};

/// Print the about details to stdout; `json` selects the machine-readable form.
pub fn run(json: bool) -> Result<()> {
    let text = render(&collect(), json);
    write!(
        fuigo_tty_utils::best_effort_stdout::display_stdout(),
        "{text}"
    )?;
    Ok(())
}

/// One connection, as `fuigo login --status` describes it.
struct Account {
    name: String,
    state: String,
    ready: bool,
}

struct About {
    version: String,
    channel: String,
    accounts: Vec<Account>,
    system: crate::doctor_cmd::SystemFacts,
}

fn collect() -> About {
    let status = fuigo_shell::auth::provider_status::ProviderStatus::current(
        crate::login_cmd::sso_configured(),
    );
    About {
        version: fuigo_version::full_version().to_owned(),
        channel: fuigo_update::channel_name().unwrap_or("unknown").to_owned(),
        accounts: status
            .connections()
            .into_iter()
            .map(|c| Account {
                name: c.name,
                state: c.state,
                ready: c.ready,
            })
            .collect(),
        system: crate::doctor_cmd::system_facts(),
    }
}

fn render(about: &About, json: bool) -> String {
    let s = &about.system;
    if json {
        let value: Value = json!({
            "version": about.version,
            "channel": about.channel,
            "account": about.accounts.iter().map(|a| json!({
                "name": a.name,
                "state": a.state,
                "ready": a.ready,
            })).collect::<Vec<_>>(),
            "system": {
                "os": s.os,
                "kernel": s.kernel,
                "shell": s.shell,
                "terminal": s.terminal,
                "installMethod": s.install_method,
            },
        });
        return format!("{value}\n");
    }
    let u = fuigo_tty_utils::untrusted;
    let mut out = format!(
        "Fuigo {} ({})\n\nAccount\n",
        u(&about.version),
        u(&about.channel)
    );
    if about.accounts.is_empty() {
        out.push_str("  not signed in (run `fuigo login`)\n");
    }
    for a in &about.accounts {
        out.push_str(&format!("  {}  {}\n", u(&a.name), u(&a.state)));
    }
    out.push_str("\nSystem\n");
    let unknown = "unknown".to_owned();
    for (label, value) in [
        ("OS", &s.os),
        ("Kernel", s.kernel.as_ref().unwrap_or(&unknown)),
        ("Shell", s.shell.as_ref().unwrap_or(&unknown)),
        ("Terminal", &s.terminal),
        ("Install", &s.install_method),
    ] {
        out.push_str(&format!("  {label:<9} {}\n", u(value)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_json_has_version_account_system() {
        let value: Value =
            serde_json::from_str(&render(&collect(), true)).expect("one JSON object");
        assert_eq!(value["version"], fuigo_version::full_version());
        assert!(value["channel"].is_string(), "{value}");
        assert!(value["account"].is_array(), "{value}");
        for key in ["os", "terminal", "installMethod"] {
            assert!(value["system"][key].is_string(), "{key}: {value}");
        }
        let text = render(&collect(), false);
        assert!(
            text.starts_with("Fuigo ")
                && text.contains("\nAccount\n")
                && text.contains("\nSystem\n"),
            "{text}"
        );
    }
}
