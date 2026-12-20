//! Working tree changes from the session's repository.
use crate::app::actions::Action;
use crate::app::agent_view::AgentView;
use crate::scrollback::block::RenderBlock;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};
use crate::slash::{ModeSupport, Remedy};

pub struct DiffCommand;

impl SlashCommand for DiffCommand {
    slash_meta! {
        name: "diff",
        description: "Show working tree changes since HEAD",
        usage: "/diff",
        session_scoped: true,
        mode_support: ModeSupport::FullscreenOnly(Remedy::SwitchMode {
            why: "the diff viewer needs fullscreen",
        }),
    }

    fn run(&self, ctx: &mut CommandExecCtx, _args: &str) -> CommandResult {
        if ctx.session_id.is_none() {
            return CommandResult::Error("No active session".into());
        }
        CommandResult::Action(Action::ShowWorkingDiff)
    }
}

pub(crate) fn show_result(agent: &mut AgentView, result: Result<String, String>) {
    match result {
        Ok(patch) => {
            agent.block_viewer = Some(crate::views::block_viewer::BlockViewerPane::for_patch(
                &patch,
            ))
        }
        Err(message) => {
            agent.scrollback.push_block(RenderBlock::system(message));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::actions::TaskResult;
    use agent_client_protocol as acp;
    use serde_json::json;

    async fn reply(body: serde_json::Value) -> AgentView {
        let mut agent = crate::app::agent_view::test_fixtures::make_agent();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let fetch = crate::app::fetch_working_diff(agent.session.id, acp::SessionId::new("s"), tx);
        let fake = async {
            let Some(fuigo_acp_lib::AcpAgentMessage::ExtMethod(args)) = rx.recv().await else {
                panic!("expected git request")
            };
            assert_eq!(args.request.method.as_ref(), "fuigo/git/diffs");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(args.request.params.get()).unwrap(),
                json!({"sessionId":"s","from":"HEAD","to":"working","includePatch":true,"maxPatchBytes":2097152,"maxPatchLines":20000})
            );
            let raw = serde_json::value::to_raw_value(&body).unwrap();
            args.response_tx
                .send(Ok(acp::ExtResponse::new(std::sync::Arc::from(raw))))
                .unwrap();
        };
        let (TaskResult::WorkingDiffLoaded { result, .. }, ()) = tokio::join!(fetch, fake) else {
            panic!("expected diff result")
        };
        show_result(&mut agent, result);
        agent
    }

    #[tokio::test]
    async fn opens_real_patches_including_untracked_files() {
        let mut agent = reply(json!({"result":{"files":[
            {"path":"a","type":"edit","additions":1,"deletions":1,"patch":"diff --git a/a b/a\n@@ -4 +4 @@\n-old\n+new\n"},
            {"path":"b","type":"untracked","additions":1,"deletions":0,"patch":"diff --git a/b b/b\n@@ -0,0 +1 @@\n+shell-created\n"}
        ]}})).await;
        let area = ratatui::layout::Rect::new(0, 0, 80, 20);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let entry = crate::scrollback::entry::ScrollbackEntry::new(RenderBlock::system(""));
        agent
            .block_viewer
            .as_mut()
            .unwrap()
            .render_content(area, &mut buf, &entry, true, &[]);
        let screen: String = buf.content.iter().map(|c| c.symbol()).collect();
        for line in ["@@ -4 +4 @@", "-old", "+new", "+shell-created"] {
            assert!(screen.contains(line));
        }
    }

    #[tokio::test]
    async fn size_and_repository_failures_only_show_a_system_row() {
        for message in [
            "Diff exceeds size limits for 1 file(s): big",
            "Not a git repository",
        ] {
            let agent = reply(json!({"result":null,"error":message})).await;
            assert!(agent.block_viewer.is_none());
            assert!(
                agent
                    .scrollback
                    .iter_entries()
                    .any(|(_, e)| matches!(&e.block, RenderBlock::System(b) if b.text == message))
            );
        }
    }
}
