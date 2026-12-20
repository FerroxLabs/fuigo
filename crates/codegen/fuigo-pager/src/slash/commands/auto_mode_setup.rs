use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct AutoModeSetupCommand;

impl SlashCommand for AutoModeSetupCommand {
    slash_meta! {
        name: "auto-mode-setup",
        description: "Check Auto permissions and how to enable them",
        usage: "/auto-mode-setup",
        session_scoped: true,
    }

    fn run(&self, _: &mut CommandExecCtx, _: &str) -> CommandResult {
        CommandResult::Action(Action::AutoModeSetup)
    }
}

pub(crate) fn guide(gate: bool, active: bool, lock: Option<&str>) -> String {
    let pin = fuigo_config::load_merged_requirements()
        .and_then(|cfg| cfg.get("auto_mode")?.get("enabled")?.as_bool());
    let state = if gate { "on" } else { "off" };
    let policy = match pin {
        Some(true) => "Policy pins Auto on.",
        Some(false) => "Policy pins Auto off.",
        None => "No Auto policy pin.",
    };
    let next = if active {
        "Auto is active. Run /auto to return to Ask."
    } else if gate {
        "Run /auto to enable Auto. Run it again to return to Ask."
    } else if pin == Some(false) {
        "Ask your administrator about enabling Auto."
    } else {
        "Set enabled = true under [auto_mode] in ~/.fuigo/config.toml, check FUIGO_AUTO_PERMISSION_MODE, then restart and run /auto."
    };
    let lock = lock.unwrap_or("No Always-approve lock.");
    format!(
        "Auto uses a classifier to approve safe tool calls.\nThe Auto gate is {state}. {policy}\n{lock}\n{next}"
    )
}
