use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct ModelsCommand;

impl SlashCommand for ModelsCommand {
    slash_meta! {
        name: "models",
        description: "Refresh the list of available models",
        usage: "/models",
    }

    fn run(&self, _: &mut CommandExecCtx, _: &str) -> CommandResult {
        CommandResult::Action(Action::RefreshModels)
    }
}
