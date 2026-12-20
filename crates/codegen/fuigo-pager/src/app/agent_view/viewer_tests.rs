//! Mouse-routing tests for the line viewer's plan preview: the scrollbar must own a click-and-drag gesture end-to-end.
//! A press on the track was previously also treated as a comment-gutter anchor (the hit test was row-only).
//! Dragging the thumb then selected plan lines for a comment instead of scrolling.

use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::actions::ActionRegistry;
use crate::app::agent_view::AgentView;
use crate::app::agent_view::test_fixtures::make_agent;
use crate::views::plan_approval_view::PlanApprovalFocus;

const POPUP: Rect = Rect {
    x: 0,
    y: 0,
    width: 80,
    height: 10,
};
/// Scrollbar track column as split off by the list pane render (`maybe_split_for_scrollbar`): last column of the popup area.
const TRACK_X: u16 = 79;

fn mouse(kind: MouseEventKind, col: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::empty(),
    })
}

/// Agent showing a plan-approval preview whose plan overflows the viewport, with the render-time areas planted so mouse dispatch works.
fn agent_with_scrollable_plan() -> AgentView {
    let mut agent = make_agent();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let plan: String = (1..=60).fold(String::new(), |mut acc, i| {
        acc.push_str(&format!("step {i}\n"));
        acc
    });
    let request = crate::views::plan_approval_view::ExitPlanModeExtRequest {
        session_id: "test-session".into(),
        tool_call_id: "call-1".into(),
        plan_content: Some(plan),
    };
    agent.plan_approval_view = Some(
        crate::views::plan_approval_view::PlanApprovalViewState::new(
            request,
            crate::views::prompt_widget::StashedPrompt {
                dictated: Default::default(),
                text: String::new(),
                cursor: 0,
                images: Vec::new(),
                chip_elements: Vec::new(),
                image_counter: 0,
                image_undo_stash: Vec::new(),
            },
            tx,
        ),
    );
    agent.show_plan_preview();

    let viewer = agent
        .line_viewer
        .as_mut()
        .expect("plan preview opens the line viewer");
    viewer.prepare_layout(POPUP.width, POPUP.height);
    viewer.last_popup_area = Some(POPUP);
    viewer.last_modal_area = Some(Rect::new(0, 0, 80, 12));
    viewer
        .list_state
        .set_scrollbar_area(Some(Rect::new(TRACK_X, POPUP.y, 1, POPUP.height)));
    assert!(
        viewer.list_state.total_height() > POPUP.height as usize,
        "plan must overflow the viewport so the scrollbar is live"
    );
    agent
}

/// Presses on the modal border column next to the track used to fall into the click-outside-modal path instead of grabbing the thumb.
/// Users read the thumb and the border as one two-column scrollbar.
#[test]
fn border_column_press_grabs_scrollbar() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X + 1, 5),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().expect("viewer stays open");
    assert!(
        viewer.list_state.is_scrollbar_dragging(),
        "press one column right of the track (modal border) must grab the thumb"
    );
    assert!(
        viewer.list_state.scroll_offset() > 0,
        "the press must scroll toward the clicked track position"
    );
    assert!(
        viewer
            .plan_ref()
            .and_then(|p| p.gutter_drag_start)
            .is_none(),
        "a border-column press must not anchor a comment-gutter drag"
    );
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(pav.focus, PlanApprovalFocus::Preview);

    let offset_after_press = agent
        .line_viewer
        .as_ref()
        .unwrap()
        .list_state
        .scroll_offset();
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), TRACK_X + 1, 9),
        &registry,
    );
    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        viewer.list_state.scroll_offset() > offset_after_press,
        "dragging on the border column must keep scrolling (offset {} -> {})",
        offset_after_press,
        viewer.list_state.scroll_offset()
    );
}

#[test]
fn gap_column_press_grabs_scrollbar() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X - 1, 5),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        viewer.list_state.is_scrollbar_dragging(),
        "press on the gap column must grab the thumb"
    );
    assert!(
        viewer
            .plan_ref()
            .and_then(|p| p.gutter_drag_start)
            .is_none(),
        "a gap-column press must not anchor a comment-gutter drag"
    );
}

#[test]
fn border_column_press_does_not_close_casual_preview() {
    let mut agent = agent_with_scrollable_plan();
    agent.plan_approval_view = None;
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X + 1, 5),
        &registry,
    );

    let viewer = agent
        .line_viewer
        .as_ref()
        .expect("a border-column press must not close the casual preview");
    assert!(viewer.list_state.is_scrollbar_dragging());
}

#[test]
fn press_beyond_grab_zone_still_closes_casual_preview() {
    let mut agent = agent_with_scrollable_plan();
    agent.plan_approval_view = None;
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X + 2, 5),
        &registry,
    );

    assert!(
        agent.line_viewer.is_none(),
        "a click two columns right of the track is outside the modal and must close it"
    );
}

#[test]
fn scrollbar_press_does_not_enter_commenting() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X, 5),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        viewer.list_state.is_scrollbar_dragging(),
        "press on the track must latch a scrollbar drag"
    );
    assert!(
        viewer
            .plan_ref()
            .and_then(|p| p.gutter_drag_start)
            .is_none(),
        "press on the track must not anchor a comment-gutter drag"
    );
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(
        pav.focus,
        PlanApprovalFocus::Preview,
        "press on the track must not enter commenting"
    );
}

#[test]
fn scrollbar_drag_scrolls_plan_instead_of_selecting_lines() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X, 2),
        &registry,
    );
    let offset_after_press = agent
        .line_viewer
        .as_ref()
        .unwrap()
        .list_state
        .scroll_offset();

    // Drag the thumb to the bottom of the track.
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), TRACK_X, 9),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        viewer.list_state.scroll_offset() > offset_after_press,
        "dragging the thumb down must scroll the plan (offset {} -> {})",
        offset_after_press,
        viewer.list_state.scroll_offset()
    );
    assert!(
        viewer.plan_ref().and_then(|p| p.gutter_drag_end).is_none(),
        "thumb drag must not extend a comment line selection"
    );

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), TRACK_X, 9),
        &registry,
    );
    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        !viewer.list_state.is_scrollbar_dragging(),
        "release must end the scrollbar drag"
    );
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(
        pav.commenting_range, None,
        "releasing the thumb must not open a comment on the dragged lines"
    );
    assert_eq!(pav.focus, PlanApprovalFocus::Preview);
}

/// The thumb must keep following the pointer when a drag drifts off the popup rect (standard scrollbar behavior in every toolkit).
#[test]
fn scrollbar_drag_outside_popup_keeps_scrolling() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X, 8),
        &registry,
    );
    let offset_after_press = agent
        .line_viewer
        .as_ref()
        .unwrap()
        .list_state
        .scroll_offset();
    assert!(offset_after_press > 0, "press near the bottom scrolls down");

    // Pointer drifts left of the track and above the popup while dragging.
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), 40, 0),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        viewer.list_state.scroll_offset() < offset_after_press,
        "drag toward the top of the track must scroll back up (offset {} -> {})",
        offset_after_press,
        viewer.list_state.scroll_offset()
    );
    assert!(
        viewer.plan_ref().and_then(|p| p.gutter_drag_end).is_none(),
        "scrollbar drag must never turn into a comment line selection"
    );
}

/// A gutter line-selection whose Up was lost must not survive a later scrollbar gesture.
/// The track press drops the stale anchor, so a stray release afterwards cannot commit the leftover lines as a comment.
#[test]
fn scrollbar_gesture_drops_stale_gutter_anchor() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    // Anchor and extend a comment line selection, then lose the Up
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), 10, 4),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), 10, 6),
        &registry,
    );
    {
        let viewer = agent.line_viewer.as_ref().unwrap();
        let start = viewer.plan_ref().and_then(|p| p.gutter_drag_start);
        let end = viewer.plan_ref().and_then(|p| p.gutter_drag_end);
        assert!(
            start.is_some() && end.is_some() && start != end,
            "precondition: a multi-line gutter drag is live (start {start:?}, end {end:?})"
        );
    }
    // Scrollbar click and release: the track press must drop the stale anchor
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X, 5),
        &registry,
    );
    {
        let viewer = agent.line_viewer.as_ref().unwrap();
        assert!(viewer.list_state.is_scrollbar_dragging());
        assert!(
            viewer
                .plan_ref()
                .and_then(|p| p.gutter_drag_start)
                .is_none()
                && viewer.plan_ref().and_then(|p| p.gutter_drag_end).is_none(),
            "track press must drop a stale comment-gutter anchor"
        );
    }
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), TRACK_X, 5),
        &registry,
    );

    // The track press also discarded the in-progress comment draft (same rule as clicking back into the modal)
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(pav.commenting_range, None);
    assert_eq!(pav.focus, PlanApprovalFocus::Preview);

    // A stray release on content must not commit the leftover lines.
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), 10, 6),
        &registry,
    );
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(
        pav.commenting_range, None,
        "stale gutter lines must not be committed as a comment range"
    );
    assert_eq!(
        pav.focus,
        PlanApprovalFocus::Preview,
        "a stray release must not re-enter commenting"
    );
}

/// A second multi-line gutter drag while already Commenting must not replace the frozen freeform stash with the unsaved comment draft.
#[test]
fn gutter_drag_while_commenting_does_not_clobber_freeform_stash() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    agent.prompt.set_text("keep my freeform notes");
    // First multi-line drag: enter commenting and freeze freeform.
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), 10, 4),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), 10, 6),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), 10, 6),
        &registry,
    );
    {
        let pav = agent.plan_approval_view.as_ref().unwrap();
        assert_eq!(pav.focus, PlanApprovalFocus::Commenting);
        assert_eq!(
            pav.stashed_feedback_prompt
                .as_ref()
                .map(|s| s.text.as_str()),
            Some("keep my freeform notes")
        );
    }
    agent.prompt.set_text("unsaved comment draft");

    // Second multi-line drag: new range, must keep original freeform stash.
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), 10, 5),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Drag(MouseButton::Left), 10, 7),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), 10, 7),
        &registry,
    );
    {
        let pav = agent.plan_approval_view.as_ref().unwrap();
        assert_eq!(pav.focus, PlanApprovalFocus::Commenting);
        assert_eq!(
            pav.stashed_feedback_prompt
                .as_ref()
                .map(|s| s.text.as_str()),
            Some("keep my freeform notes"),
            "second gutter drag must not replace freeform with comment draft"
        );
    }
    // Cancel commenting: freeform must restore, not the abandoned draft.
    agent.prompt.set_text("another draft");
    let esc = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    let _ = agent.handle_plan_feedback_key(&esc);
    assert_eq!(agent.prompt.text(), "keep my freeform notes");
}

/// A lost mouse-up after a track press must not leave `is_scrollbar_dragging` sticky.
/// The next plan-line click must still anchor the gutter and enter click-to-comment.
#[test]
fn lost_scrollbar_up_does_not_block_next_line_click() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X, 5),
        &registry,
    );
    assert!(
        agent
            .line_viewer
            .as_ref()
            .unwrap()
            .list_state
            .is_scrollbar_dragging(),
        "precondition: track press latched a thumb drag"
    );

    // No Up: simulate a dropped release, then click a plan line
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), 10, 4),
        &registry,
    );

    let viewer = agent.line_viewer.as_ref().unwrap();
    assert!(
        !viewer.list_state.is_scrollbar_dragging(),
        "content Down must clear the stale scrollbar latch"
    );
    assert!(
        viewer
            .plan_ref()
            .and_then(|p| p.gutter_drag_start)
            .is_some(),
        "content Down must still anchor a comment-gutter drag"
    );
    let pav = agent.plan_approval_view.as_ref().unwrap();
    assert_eq!(
        pav.focus,
        PlanApprovalFocus::Commenting,
        "content Down must still enter click-to-comment"
    );
}

#[test]
fn wheel_on_border_column_scrolls_plan() {
    let mut agent = agent_with_scrollable_plan();
    let registry = ActionRegistry::defaults();

    let _ = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), TRACK_X + 1, 9),
        &registry,
    );
    let _ = agent.handle_input(
        &mouse(MouseEventKind::Up(MouseButton::Left), TRACK_X + 1, 9),
        &registry,
    );
    let off = agent
        .line_viewer
        .as_ref()
        .unwrap()
        .list_state
        .scroll_offset();
    assert!(off > 0, "border click near track bottom scrolls down");

    agent.handle_scroll(-3, TRACK_X + 1, 5);
    let off_after = agent
        .line_viewer
        .as_ref()
        .unwrap()
        .list_state
        .scroll_offset();
    assert!(
        off_after < off,
        "wheel-up on the border column must scroll up ({off} -> {off_after})"
    );
}

// ── Block viewer: Enter quotes the selection into the composer ─────────────

fn enter_key() -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, KeyModifiers::NONE)
}

fn agent_with_markdown_viewer(text: &str) -> AgentView {
    let mut agent = make_agent();
    let id = agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::agent_message(text));
    let mut viewer = {
        let entry = agent.scrollback.get_by_id(id).expect("just pushed");
        crate::views::block_viewer::BlockViewerPane::for_markdown(id, entry)
            .expect("markdown viewer")
    };
    viewer.prepare_for_test(Rect::new(0, 0, 80, 24));
    agent.block_viewer = Some(viewer);
    agent
}

fn agent_with_running_markdown_viewer(text: &str) -> AgentView {
    let mut agent = make_agent();
    let id = agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::agent_message(text));
    agent
        .scrollback
        .get_by_id_mut(id)
        .expect("just pushed")
        .is_running = true;
    let mut viewer = {
        let entry = agent.scrollback.get_by_id(id).expect("just pushed");
        crate::views::block_viewer::BlockViewerPane::for_markdown(id, entry)
            .expect("markdown viewer")
    };
    viewer.prepare_for_test(Rect::new(0, 0, 80, 24));
    agent.block_viewer = Some(viewer);
    agent
}

#[test]
fn block_viewer_enter_quotes_current_line_and_closes() {
    let mut agent = agent_with_markdown_viewer("hello world");
    let outcome = agent.handle_block_viewer_key(&enter_key());
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(agent.block_viewer.is_none());
    assert_eq!(agent.active_pane, crate::app::agent_view::AgentPane::Prompt);
    assert_eq!(agent.prompt.text(), "> hello world\n\n");
}

#[test]
fn block_viewer_enter_starts_quote_on_its_own_line() {
    let mut agent = agent_with_markdown_viewer("hello world");
    agent.prompt.set_text("draft");
    agent.prompt.set_cursor(agent.prompt.text().len());
    agent.handle_block_viewer_key(&enter_key());
    assert_eq!(agent.prompt.text(), "draft\n> hello world\n\n");
}

#[test]
fn block_viewer_enter_delimit_uses_selection_start() {
    let mut agent = agent_with_markdown_viewer("hello world");
    agent.prompt.set_text("prefix\nmore");
    agent.prompt.textarea.set_selection(3, 7);
    agent.handle_block_viewer_key(&enter_key());
    assert_eq!(agent.prompt.text(), "pre\n> hello world\n\nmore");
}

#[test]
fn block_viewer_enter_quotes_last_line_while_following() {
    let mut agent = agent_with_running_markdown_viewer("hello\n\nworld");
    assert!(agent.block_viewer.as_ref().unwrap().list_state.follow_mode);
    assert_eq!(
        agent
            .block_viewer
            .as_ref()
            .unwrap()
            .list_state
            .selected_index(),
        None
    );
    let outcome = agent.handle_block_viewer_key(&enter_key());
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(agent.block_viewer.is_none());
    let text = agent.prompt.text();
    assert!(
        text.contains("> world"),
        "follow-mode Enter should quote the last line, got {text:?}"
    );
}

#[test]
fn block_viewer_enter_pastes_chip_for_four_lines() {
    use crate::views::block_viewer::{TextDrag, TextEndpoint};
    use crate::views::prompt_widget::KIND_PASTE;

    let mut agent = make_agent();
    let mut viewer =
        crate::views::block_viewer::BlockViewerPane::for_plain_text("t", "one\ntwo\nthree\nfour");
    viewer.prepare_for_test(Rect::new(0, 0, 80, 24));
    // `for_plain_text` prepends a title row and a blank row, so the body starts at item 2.
    viewer.text_drag = Some(TextDrag {
        anchor: TextEndpoint {
            item_idx: 2,
            col: 0,
        },
        head: TextEndpoint {
            item_idx: 5,
            col: 3,
        },
        active: false,
    });
    agent.block_viewer = Some(viewer);

    agent.handle_block_viewer_key(&enter_key());
    assert!(agent.block_viewer.is_none());
    assert!(
        agent
            .prompt
            .textarea
            .elements()
            .iter()
            .any(|e| e.kind == KIND_PASTE),
        "4-line quote should become a paste chip"
    );
    let text = agent.prompt.text();
    assert!(text.contains("> one"));
    assert!(text.contains("> four"));
    assert!(
        text.ends_with("\n\n"),
        "quote should end with a blank line, got {text:?}"
    );
}

#[test]
fn block_viewer_search_enter_does_not_quote() {
    let mut agent = agent_with_markdown_viewer("hello world");
    agent.handle_block_viewer_key(&crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('/'),
        KeyModifiers::NONE,
    ));
    assert!(
        agent
            .block_viewer
            .as_ref()
            .unwrap()
            .list_state
            .input_mode()
            .is_some()
    );
    agent.handle_block_viewer_key(&crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('h'),
        KeyModifiers::NONE,
    ));
    agent.handle_block_viewer_key(&enter_key());
    assert!(
        agent.block_viewer.is_some(),
        "search-bar Enter must keep the viewer open"
    );
    assert!(
        agent.prompt.text().is_empty(),
        "search-bar Enter must not quote into the prompt"
    );
}

#[test]
fn block_viewer_enter_on_empty_selection_keeps_viewer_open() {
    let mut agent = make_agent();
    let mut viewer =
        crate::views::block_viewer::BlockViewerPane::for_plain_text("t", "hello\n\nworld");
    viewer.prepare_for_test(Rect::new(0, 0, 80, 24));
    // Body item 3 is the blank line between "hello" and "world" (items 0-1 are the title rows).
    viewer.select_body_line_for_test(3);
    agent.block_viewer = Some(viewer);

    let outcome = agent.handle_block_viewer_key(&enter_key());
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(
        agent.block_viewer.is_some(),
        "Enter with nothing to quote must keep the viewer open"
    );
    assert!(
        agent.prompt.text().is_empty(),
        "Enter with nothing to quote must not insert into the prompt"
    );
}

#[test]
fn block_viewer_enter_from_fullscreen_child_quotes_into_parent() {
    let mut child = agent_with_markdown_viewer("hello world");
    child.prompt.set_text("child-draft");
    let mut parent = make_agent();
    parent.prompt.set_text("parent-draft");
    parent.prompt.set_cursor(parent.prompt.text().len());
    parent.insert_subagent_view("child-sid".into(), Box::new(child));
    parent.open_subagent_fullscreen("child-sid".into());
    let registry = ActionRegistry::defaults();
    let outcome = parent.handle_input(&Event::Key(enter_key()), &registry);
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(parent.active_subagent.is_none());
    assert_eq!(parent.prompt.text(), "parent-draft\n> hello world\n\n");
    assert_eq!(
        parent.active_pane,
        crate::app::agent_view::AgentPane::Prompt
    );
    if let Some(child) = parent.subagent_views.get("child-sid") {
        assert!(child.block_viewer.is_none());
        assert_eq!(child.prompt.text(), "child-draft");
    }
}

// ── Block viewer: Shift+Y copies the code block under the cursor ───────────

const CODE_REPLY: &str = "intro text\n\n```rust\nfn main() {}\nlet x = 1;\n```\n\nbetween\n\n```\nplain body\n```\n\noutro";

fn shift_y() -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('Y'), KeyModifiers::SHIFT)
}

/// Move the cursor onto pre-wrap line `line`, press Shift+Y, and return what the viewer asks to copy.
fn copy_code_at(agent: &mut AgentView, line: usize) -> Option<String> {
    let id = agent.block_viewer.as_ref().unwrap().entry_id;
    agent
        .block_viewer
        .as_mut()
        .unwrap()
        .list_state
        .select_by_id(line as u64);
    agent.block_viewer.as_mut().unwrap().handle_key(&shift_y());
    let entry = agent.scrollback.get_by_id(id).unwrap();
    agent
        .block_viewer
        .as_mut()
        .unwrap()
        .process_pending_copy(entry)
}

fn code_block_lines(agent: &AgentView) -> Vec<std::ops::Range<usize>> {
    let id = agent.block_viewer.as_ref().unwrap().entry_id;
    agent
        .scrollback
        .get_by_id(id)
        .unwrap()
        .block
        .with_code_blocks(|blocks| blocks.iter().map(|b| b.output_line_range.clone()).collect())
}

#[test]
fn shift_y_in_the_markdown_viewer_copies_the_code_block_under_the_cursor() {
    let mut agent = agent_with_markdown_viewer(CODE_REPLY);
    let ranges = code_block_lines(&agent);
    assert_eq!(ranges.len(), 2, "two fenced blocks: {ranges:?}");
    assert_eq!(
        copy_code_at(&mut agent, ranges[0].start).as_deref(),
        Some("fn main() {}\nlet x = 1;\n")
    );
    assert_eq!(
        copy_code_at(&mut agent, ranges[0].end - 1).as_deref(),
        Some("fn main() {}\nlet x = 1;\n"),
        "any line of the body selects the block"
    );
    assert_eq!(
        copy_code_at(&mut agent, ranges[1].start).as_deref(),
        Some("plain body\n")
    );
}

/// Copying a code block keeps the tabs it was written with.
#[test]
fn shift_y_keeps_tabs_in_the_copied_code_block() {
    let mut agent =
        agent_with_markdown_viewer("intro\n\n```go\nfunc main() {\n\tfmt.Println(1)\n}\n```\n");
    let ranges = code_block_lines(&agent);
    assert_eq!(ranges.len(), 1);
    assert_eq!(
        copy_code_at(&mut agent, ranges[0].start).as_deref(),
        Some("func main() {\n\tfmt.Println(1)\n}\n")
    );
}

#[test]
fn shift_y_outside_a_code_block_copies_nothing() {
    let mut agent = agent_with_markdown_viewer(CODE_REPLY);
    assert_eq!(copy_code_at(&mut agent, 0), None);
    let ranges = code_block_lines(&agent);
    assert_eq!(copy_code_at(&mut agent, ranges[1].end + 2), None);
}

#[test]
fn shift_y_is_consumed_so_it_does_not_reach_the_list() {
    let mut agent = agent_with_markdown_viewer(CODE_REPLY);
    assert!(agent.block_viewer.as_mut().unwrap().handle_key(&shift_y()));
}

fn plain_key(c: char) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char(c), KeyModifiers::NONE)
}

/// A stray `a` that reaches the preview as the review opens types into the notes instead of approving.
#[test]
fn first_a_in_the_preview_after_open_does_not_approve() {
    let mut agent = agent_with_scrollable_plan();
    agent.plan_approval_view.as_mut().unwrap().focus = PlanApprovalFocus::Preview;
    let _ = agent.handle_line_viewer_key(&plain_key('a'));
    assert!(
        agent.plan_approval_view.is_some(),
        "the first key after open must not approve the plan"
    );
    assert_eq!(agent.prompt.text(), "a");
}

/// Once a key has reached the review, `a` in the preview approves as before.
#[test]
fn a_in_the_preview_approves_once_the_review_has_seen_a_key() {
    let mut agent = agent_with_scrollable_plan();
    agent.plan_approval_view.as_mut().unwrap().focus = PlanApprovalFocus::Preview;
    let _ = agent.handle_line_viewer_key(&plain_key('j'));
    agent.plan_approval_view.as_mut().unwrap().focus = PlanApprovalFocus::Preview;
    let _ = agent.handle_line_viewer_key(&plain_key('a'));
    assert!(
        agent.plan_approval_view.is_none(),
        "`a` approves after the first key"
    );
}

/// W-TUI-115: a click on the button asks for the same action as the key; a plan-less review offers no button.
#[test]
fn clear_context_button_click_asks_for_the_new_tab() {
    let mut agent = agent_with_scrollable_plan();
    let plan = agent.line_viewer.as_mut().unwrap().plan_mut();
    assert!(plan.clear_context, "the review has a plan");
    plan.clear_context_button_area = Some(Rect::new(10, 11, 24, 1));
    let outcome = agent.handle_input(
        &mouse(MouseEventKind::Down(MouseButton::Left), 12, 11),
        &ActionRegistry::defaults(),
    );
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Action(
            crate::app::actions::Action::ImplementPlanInNewTab
        )
    ));
    let pav = agent.plan_approval_view.as_mut().unwrap();
    (pav.plan_content, pav.has_plan) = (None, false);
    agent.show_plan_preview();
    assert!(!agent.line_viewer.as_mut().unwrap().plan_mut().clear_context);
}
