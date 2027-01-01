use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct ComputerCommand;

impl SlashCommand for ComputerCommand {
    slash_meta! {
        name: "computer",
        description: "Check or change computer and browser control",
        usage: "/computer [status|on|off]",
        takes_args: true,
        arg_placeholder: "[status|on|off]",
    }

    fn run(&self, _ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        let enabled = match args.trim() {
            "" | "status" => None,
            "on" => Some(true),
            "off" => Some(false),
            _ => return CommandResult::Error(self.usage().into()),
        };
        CommandResult::Action(Action::ComputerControl(enabled))
    }
}

pub(crate) fn configure(enabled: Option<bool>) -> Result<String, String> {
    if let Some(enabled) = enabled {
        let path = fuigo_config::user_fuigo_home()
            .ok_or("Set FUIGO_HOME to an absolute directory to save this setting.")?
            .join(fuigo_config::USER_CONFIG_FILENAME);
        crate::config_toml_edit::edit_config_at(&path, |doc| {
            let invalid = || "Check [toolset] and its screen boolean in config.toml.".to_owned();
            let tools = doc
                .entry("toolset")
                .or_insert(toml_edit::table())
                .as_table_like_mut()
                .ok_or_else(invalid)?;
            if let Some(item) = tools.get_mut("screen") {
                let old = item
                    .as_value_mut()
                    .filter(|v| v.as_bool().is_some())
                    .ok_or_else(invalid)?;
                let mut new = toml_edit::Value::from(enabled);
                *new.decor_mut() = old.decor().clone();
                *old = new;
            } else {
                tools.insert("screen", toml_edit::value(enabled));
            }
            Ok(())
        })?;
    }

    let effective = fuigo_shell::config::load_effective_config()
        .ok()
        .and_then(|raw| fuigo_shell::agent::config::Config::new_from_toml_cfg(&raw).ok())
        .map(|config| config.toolset.screen);
    let state = match effective {
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown (check config.toml)",
    };
    let mut message = format!("Computer and browser control is {state} for new terminal sessions.");
    if let Some(value) = enabled {
        if effective != Some(value) {
            message.push_str(&format!(
                " Saved screen = {value}. Check for configuration overrides."
            ));
        }
        message.push_str("\nExisting sessions keep their tools. Start a new session with /new.");
    } else {
        message.push_str("\nUse /computer on or /computer off, then /new to apply the change.");
    }
    message.push_str(
        "\nBy default, Fuigo asks to use each desktop app, then works behind your windows where supported. \
         It asks separately to use your pointer and keyboard in front or to use the clean browser. \
         The model may see screen content.\nFuigo downloads missing drivers only after you say yes. \
         Installed drivers can update automatically.\n",
    );
    message.push_str(&fuigo_shell::session::screen_status());
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> u8;
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        // SAFETY: Both are argument-free preflight checks that never request access.
        let (access, capture) =
            unsafe { (AXIsProcessTrusted() != 0, CGPreflightScreenCaptureAccess()) };
        let permission = |granted| if granted { "granted" } else { "not granted" };
        message.push_str(&format!(
            "\nAccessibility {}. Screen Recording {}.",
            permission(access),
            permission(capture),
        ));
    }
    Ok(message)
}
