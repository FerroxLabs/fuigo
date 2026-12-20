use super::auth::{AuthError, Logout, Sessions};
use super::devices::{Device, DeviceStore};
use super::keys::StaticKey;
use fuigo_tty_utils::{cli_eprintln, cli_println, untrusted};

pub fn status(home: &std::path::Path) {
    cli_println!(
        "Remote control: {}",
        if super::enabled() {
            "enabled"
        } else {
            "disabled"
        }
    );
    cli_println!("Relay: {}", super::RELAY_URL.unwrap_or("unavailable"));
    let sessions = Sessions::new(home);
    cli_println!(
        "Murage: {}",
        if sessions.state().is_some() {
            "signed in"
        } else {
            "signed out"
        }
    );
    cli_println!(
        "Paired devices: {}",
        confirmed_devices(home, |list| list.len())
    );
}

pub fn devices(home: &std::path::Path) {
    confirmed_devices(home, |list| {
        if list.is_empty() {
            cli_println!("No paired devices.");
        }
        for device in list {
            cli_println!(
                "{}\t{}\tpaired {}\tlast seen {}",
                untrusted(&device.device_id),
                untrusted(&device.name),
                date(device.paired_unix),
                date(device.last_seen_unix)
            );
        }
    });
}

/// Only rows this machine's host key confirmed; the key is read, never created.
fn confirmed_devices<T>(home: &std::path::Path, show: impl FnOnce(&[&Device]) -> T) -> T {
    let host = StaticKey::read(home).ok();
    show(&DeviceStore::new(home).confirmed_devices(host.as_ref()))
}

fn date(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map_or_else(
            || "unknown".to_owned(),
            |timestamp| timestamp.format("%Y-%m-%d UTC").to_string(),
        )
}

pub async fn login(home: &std::path::Path) -> anyhow::Result<()> {
    use std::io::IsTerminal as _;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        anyhow::bail!("Remote sign-in requires a controlling terminal.");
    }
    if !super::enabled() {
        anyhow::bail!("Remote control is disabled.");
    }
    let sessions = Sessions::new(home);
    if !sessions.available() {
        return Err(AuthError::Unavailable.into());
    }
    #[cfg(target_os = "linux")]
    {
        cli_eprintln!("{}", super::auth::LINUX_WARNING);
        cli_eprintln!("Type yes to continue.");
        if prompt().await? != "yes" {
            return Ok(());
        }
    }
    cli_eprintln!("Enter your existing Murage email address (input hidden).");
    let mut attempt = sessions.request_code(prompt().await?).await?;
    cli_eprintln!(
        "If the address belongs to a Murage member, check for the email code. Type the code from the email (input hidden)."
    );
    cli_eprintln!("Type resend to request another code.");
    let code = loop {
        let code = zeroize::Zeroizing::new(prompt().await?);
        if code.as_str() != "resend" {
            break code;
        }
        match sessions.resend(&mut attempt).await {
            Ok(()) => cli_eprintln!("Check your email for the new code."),
            Err(AuthError::Throttled) => cli_eprintln!("{}", AuthError::Throttled),
            Err(error) => return Err(error.into()),
        };
    };
    let candidate = sessions.verify_code(attempt, &code).await?;
    cli_eprintln!(
        "Sign in as {}? Type yes to confirm.",
        untrusted(candidate.email())
    );
    let answer = prompt().await;
    sessions
        .confirm(candidate, answer.as_ref().is_ok_and(|value| value == "yes"))
        .await?;
    answer?;
    Ok(())
}

async fn prompt() -> anyhow::Result<String> {
    tokio::select! {
        line = crate::auth::subscription::prompt_secret() => Ok(line?),
        cancel = tokio::signal::ctrl_c() => {
            cancel?;
            anyhow::bail!("Remote sign-in cancelled.");
        }
    }
}

pub async fn logout(home: &std::path::Path) -> anyhow::Result<()> {
    let sessions = Sessions::new(home);
    match sessions.logout(false).await? {
        Logout::Confirmed => cli_println!("Signed out of Murage Remote."),
        Logout::LocalOnly => cli_println!(
            "Signed out on this computer. Murage did not confirm the server sign-out; use Sign out everywhere in Murage Remote to end it there."
        ),
        Logout::NotSignedIn => cli_println!("Not signed in to Murage Remote."),
    };
    Ok(())
}
