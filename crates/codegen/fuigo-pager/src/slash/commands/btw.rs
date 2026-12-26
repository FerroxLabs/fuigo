//! `/btw` asks a side question without interrupting the running agent.
//!
//! Fullscreen keeps side answers in separate tabs. Dispatch sends each question through `fuigo/btw` beside the main turn.

use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct BtwCommand;

impl SlashCommand for BtwCommand {
    slash_meta! {
        name: "btw",
        aliases: ["side"],
        description: "Ask a side question without interrupting",
        usage: "/btw <question>",
        takes_args: true,
        args_required: true,
        session_scoped: true,
        can_hoist_from_mid_text: true,
        arg_placeholder: "<question>",
    }

    fn run(&self, _ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        CommandResult::Action(Action::SendBtw {
            question: args.trim().to_string(),
            images: Vec::new(),
        })
    }
}
