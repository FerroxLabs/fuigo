//! `/remote` (aliases `/rc`, `/remote-control`): remote control from a phone (W-REMOTE 3.4). Bare `/remote` shows the status, or starts
//! pairing when no phone is paired; `pair`, `devices`, `revoke <id|all>`, `on` and `off` (this process only).

use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct RemoteCommand;

impl SlashCommand for RemoteCommand {
    slash_meta! {
        name: "remote",
        aliases: ["rc", "remote-control"],
        description: "Remote control from your phone: pair, devices, revoke, on, off",
        usage: "/remote [pair | devices | revoke <id|all> | on | off]",
        takes_args: true,
    }

    fn run(&self, _ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        CommandResult::Action(Action::Remote {
            args: args.to_owned(),
        })
    }
}
