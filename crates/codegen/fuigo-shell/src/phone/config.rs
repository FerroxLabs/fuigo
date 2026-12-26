use fuigo_config_types::{Feature, FeatureSources};
use serde::Deserialize;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushMode {
    NeedsInput,
    #[default]
    NeedsInputAndDone,
    Off,
}

#[derive(Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub auto_connect: bool,
    page_url: Option<String>,
    pub push: PushMode,
    pub push_preview: bool,
    pub device_ttl_days: u32,
    pub machine_label: Option<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            auto_connect: true,
            page_url: None,
            push: PushMode::NeedsInputAndDone,
            push_preview: true,
            device_ttl_days: 30,
            machine_label: gethostname::gethostname().into_string().ok(),
        }
    }
}

impl RemoteConfig {
    pub fn load() -> Self {
        let mut user = fuigo_config::load_from_disk().ok();
        user.as_mut()
            .and_then(|layer| layer.as_table_mut()?.remove("remote"))
            .and_then(|table| table.try_into().ok())
            .unwrap_or_default()
    }

    /// The device name a Flux sign-in sends: `[remote].machine_label` exactly as the user wrote it, trimmed,
    /// without control characters and at most 64 characters; otherwise "Fuigo on <OS>". Never the hostname.
    pub fn explicit_machine_label() -> String {
        let raw = fuigo_config::load_from_disk().ok().and_then(|layer| {
            layer
                .get("remote")?
                .get("machine_label")?
                .as_str()
                .map(str::to_owned)
        });
        machine_label_from(raw.as_deref())
    }

    pub fn pairing_page(&self) -> Option<&'static str> {
        let origin = super::page_origin()?;
        self.page_url
            .as_deref()
            .is_none_or(|configured| configured == origin)
            .then_some(origin)
    }
}

fn machine_label_from(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    let cleaned = cleaned.trim_end();
    if !cleaned.is_empty() {
        return cleaned.to_owned();
    }
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    format!("Fuigo on {os}")
}

pub fn enabled() -> bool {
    let feature = Feature::RemoteControl;
    let layer_value =
        |layer: Option<toml::Value>| layer?.get("features")?.get(feature.key())?.as_bool();
    let mut sources = FeatureSources::from_process_env(feature);
    sources.pin = layer_value(fuigo_config::load_merged_requirements());
    sources.config = layer_value(crate::config::load_effective_config().ok());
    feature.resolve(sources).value
}

/// X3 connects the production machine adapter, after Devices recovery ships and the gates pass (W-XPEER §2.1). Until
/// then machine messaging stays off even when `features.machine_peers` is turned on.
const MACHINE_ADAPTER: bool = false;

#[cfg(test)]
thread_local! {
    static FORCE_MACHINE_ADAPTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn force_machine_adapter_for_test(on: bool) {
    FORCE_MACHINE_ADAPTER.with(|cell| cell.set(on));
}

/// Whether this process may take part in machine messaging at all: the adapter is connected, `features.machine_peers`
/// is on (requirements first, then the environment, then the user's own config only), Remote is on and local peer
/// messaging is on. Off reads no file: a user who never turns it on sees nothing new.
pub fn machines_enabled() -> bool {
    #[cfg(test)]
    let adapter = MACHINE_ADAPTER || FORCE_MACHINE_ADAPTER.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let adapter = MACHINE_ADAPTER;
    adapter
        && machine_switch()
        && enabled()
        && crate::session::peer_message::peer_messaging_enabled()
}

fn machine_switch() -> bool {
    let feature = Feature::MachinePeers;
    let layer_value =
        |layer: Option<toml::Value>| layer?.get("features")?.get(feature.key())?.as_bool();
    let mut sources = FeatureSources::from_process_env(feature);
    sources.pin = layer_value(fuigo_config::load_merged_requirements());
    sources.config = layer_value(fuigo_config::load_from_disk().ok());
    feature.resolve(sources).value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "fixtures in isolated temporary homes"
    )]
    fn the_machine_switch_stays_off_until_the_adapter_and_every_gate_are_on() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "phone::config::tests::the_machine_switch_stays_off_until_the_adapter_and_every_gate_are_on",
        ) else {
            // The parent: fresh_process_home ran this test in a child with its own home and asserted that the child
            // entered it and passed; a failed fixture or child panics there (REVIEW-1 item 8).
            return;
        };
        let _peers = crate::session::peer_message::force_peer_messaging_for_test(true);
        // SAFETY: this test is running alone in a child.
        unsafe {
            std::env::set_var("FUIGO_REMOTE", "1");
            std::env::set_var("FUIGO_MACHINE_PEERS", "1");
        }
        assert!(enabled() && machine_switch());
        assert!(!machines_enabled(), "production adapter stays disconnected");
        force_machine_adapter_for_test(true);
        assert!(machines_enabled());
        // Off by default; a project file cannot turn it on.
        // SAFETY: this test is running alone in a child.
        unsafe { std::env::remove_var("FUIGO_MACHINE_PEERS") };
        assert!(!machines_enabled());
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join(".fuigo")).unwrap();
        std::fs::write(
            project.path().join(".fuigo/config.toml"),
            "[features]\nmachine_peers = true",
        )
        .unwrap();
        std::env::set_current_dir(project.path()).unwrap();
        assert!(!machines_enabled(), "project config");
        std::fs::write(home.join("config.toml"), "[features]\nmachine_peers = true").unwrap();
        assert!(machines_enabled(), "the user's own config");
        // Each other gate turns it off.
        let off = crate::session::peer_message::force_peer_messaging_for_test(false);
        assert!(!machines_enabled(), "local peer messaging off");
        drop(off);
        // SAFETY: this test is running alone in a child.
        unsafe { std::env::set_var("FUIGO_REMOTE", "0") };
        assert!(!machines_enabled(), "Remote off");
        // SAFETY: this test is running alone in a child.
        unsafe {
            std::env::set_var("FUIGO_REMOTE", "1");
            std::env::set_var("FUIGO_MACHINE_PEERS", "1");
        }
        assert!(machines_enabled());
        std::fs::write(
            home.join("requirements.toml"),
            "[features]\nmachine_peers = false",
        )
        .unwrap();
        assert!(!machines_enabled(), "a false requirements pin wins");
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "fixtures in isolated temporary homes"
    )]
    fn only_user_remote_settings_apply_and_false_pin_wins() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "phone::config::tests::only_user_remote_settings_apply_and_false_pin_wins",
        ) else {
            return;
        };
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join(".fuigo")).unwrap();
        std::fs::write(
            project.path().join(".fuigo/config.toml"),
            "[remote]\ndevice_ttl_days = 4",
        )
        .unwrap();
        std::env::set_current_dir(project.path()).unwrap();
        std::fs::write(
            home.join("managed_config.toml"),
            "[remote]\ndevice_ttl_days = 5",
        )
        .unwrap();
        // SAFETY: this test is running alone in a child.
        unsafe {
            std::env::set_var("FUIGO_CONFIG", "[remote]\ndevice_ttl_days = 6");
            std::env::set_var("FUIGO_REMOTE_RELAY_URL", "wss://untrusted.invalid");
            std::env::remove_var("FUIGO_REMOTE");
        }
        assert_eq!(RemoteConfig::load().device_ttl_days, 30);
        assert!(!enabled());
        assert!(!fuigo_config::remote_control_enabled());
        std::fs::write(home.join("config.toml"),
            "[features]\nremote_control = true\n[remote]\ndevice_ttl_days = 8\nrelay_url = 'wss://untrusted.invalid'\nsecret = 'synthetic'\npage_url = 'http://untrusted.invalid'"
        ).unwrap();
        assert_eq!(RemoteConfig::load().device_ttl_days, 8);
        assert!(RemoteConfig::load().pairing_page().is_none());
        assert!(enabled());
        assert!(fuigo_config::remote_control_enabled());
        // SAFETY: this test is running alone in a child.
        unsafe { std::env::set_var("FUIGO_REMOTE", "1") };
        std::fs::write(
            home.join("requirements.toml"),
            "[features]\nremote_control = false",
        )
        .unwrap();
        assert!(!enabled());
        assert!(!fuigo_config::remote_control_enabled());
    }
}

#[cfg(test)]
mod machine_label_tests {
    use super::machine_label_from;

    #[test]
    fn the_default_label_names_the_os_never_the_host() {
        let label = machine_label_from(None);
        assert!(label.starts_with("Fuigo on "), "{label}");
        assert_ne!(
            Some(label.clone()),
            gethostname::gethostname().into_string().ok()
        );
        assert_eq!(machine_label_from(Some("  \t ")), label);
    }

    #[test]
    fn an_explicit_label_is_trimmed_capped_and_cleaned() {
        assert_eq!(machine_label_from(Some("  my box  ")), "my box");
        assert_eq!(machine_label_from(Some("a\u{1b}[31mb\nc")), "a[31mbc");
        let long = "x".repeat(100);
        assert_eq!(machine_label_from(Some(&long)).chars().count(), 64);
    }
}
