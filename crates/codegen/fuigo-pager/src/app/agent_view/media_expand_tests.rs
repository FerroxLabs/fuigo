//! Click-to-grow pictures beside a pinned prompt header, in short windows, and when the picture cannot load.

use super::test_fixtures::make_agent;
use super::{AgentView, AppRenderParams, BannerSlotParams};
use crate::actions::ActionRegistry;
use crate::prompt_images::ScrollbackImageRef;
use crate::scrollback::EntryId;
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::UserPromptBlock;
use crate::scrollback::blocks::tool::{ToolCallBlock, UseToolCallBlock};
use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::path::{Path, PathBuf};

fn draw(agent: &mut AgentView, width: u16, height: u16) -> Buffer {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    agent.draw(
        area,
        &mut buf,
        &ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        BannerSlotParams::none(),
        &crate::app::bundle::BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        AppRenderParams::default(),
    );
    buf
}

fn text(buf: &Buffer) -> String {
    (0..buf.area.height)
        .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
        .map(|p| {
            buf.cell(p)
                .map_or(" ".to_owned(), |c| c.symbol().to_owned())
        })
        .collect()
}

/// A tall picture, so growing it is limited by the height of the window.
fn tall_png(path: &Path, seed: u8) {
    image::RgbaImage::from_fn(40, 160, |x, y| {
        image::Rgba([(x as u8).wrapping_mul(5), y as u8, seed, 255])
    })
    .save_with_format(path, image::ImageFormat::Png)
    .unwrap();
}

const ROWS_BELOW: usize = 80;

/// A prompt, then (`pasted`) a picture pasted into that prompt, or a tool result with one or two pictures under it, then a long answer.
/// Returns the agent, the entry holding the picture, the picture files and their directory.
fn fixture(pasted: bool, pictures: usize) -> (AgentView, EntryId, Vec<PathBuf>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..pictures)
        .map(|n| {
            let path = dir.path().join(format!("shot-{n}.png"));
            tall_png(&path, n as u8 * 90);
            path
        })
        .collect();
    let refs: Vec<_> = paths
        .iter()
        .map(|p| ScrollbackImageRef::from_path(p).unwrap())
        .collect();
    let mut agent = make_agent();
    let entry = if pasted {
        let mut prompt = UserPromptBlock::new("look [Image #1]");
        prompt.mark_images_sent(&[1]);
        prompt.thumbnails = refs;
        agent.scrollback.push_block(RenderBlock::UserPrompt(prompt))
    } else {
        agent.scrollback.push_block(RenderBlock::user_prompt("ask"));
        let mut tool = UseToolCallBlock::new("pw__shot");
        let mut refs = refs.into_iter();
        tool.image_ref = refs.next();
        tool.extra_image_refs = refs.collect();
        agent
            .scrollback
            .push_block(RenderBlock::ToolCall(ToolCallBlock::UseTool(tool)))
    };
    for i in 0..ROWS_BELOW {
        agent.scrollback.push_block(RenderBlock::stub_non_groupable(
            format!("answer {i}"),
            Color::Blue,
        ));
    }
    (agent, entry, paths, dir)
}

fn grown(agent: &AgentView, id: EntryId) -> usize {
    agent.scrollback.get_by_id(id).unwrap().media_expanded.len()
}

fn content_area(agent: &AgentView) -> Rect {
    agent.last_scrollback_selection_model.content_area
}

/// Click the middle of the first visible picture.
fn click_first_picture(agent: &mut AgentView) {
    let (r, ..) = agent.inline_media_hits.media_areas[0].clone();
    assert!(
        agent
            .handle_inline_media_click(r.x + r.width / 2, r.y + r.height / 2)
            .is_some()
    );
}

/// A sent prompt with a grown pasted picture keeps the picture on screen when the transcript is scrolled past the prompt's
/// top, and its [Open] and [Copy] buttons come into reach.
#[test]
fn a_grown_picture_under_a_sent_prompt_stays_drawn_when_scrolled_past_the_prompt() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, id, _paths, _dir) = fixture(true, 1);
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(0);
    draw(&mut agent, 120, 40);
    click_first_picture(&mut agent);
    assert_eq!(grown(&agent, id), 1);
    let mut buttons_reached = false;
    for offset in 0..=8 {
        agent.scrollback.set_scroll_offset(offset);
        draw(&mut agent, 120, 40);
        assert!(
            !agent.inline_media_hits.media_areas.is_empty(),
            "the grown picture is gone at scroll {offset}"
        );
        buttons_reached |= !agent.inline_media_hits.open_buttons.is_empty();
    }
    assert!(buttons_reached, "[Open] never came into reach");
}

/// The frame never paints onto the rows of a pinned prompt header, and a click on a header row grows nothing.
#[test]
fn the_frame_and_its_click_area_stay_below_a_pinned_header() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, id, _paths, _dir) = fixture(false, 1);
    draw(&mut agent, 120, 40);
    let mut overlapped = false;
    for offset in 2..16 {
        agent.scrollback.set_scroll_offset(offset);
        let buf = draw(&mut agent, 120, 40);
        let below = content_area(&agent).y;
        for (rect, _, _, top) in agent.inline_media_hits.media_areas.clone() {
            assert!(
                rect.y >= below,
                "click area on the header at scroll {offset}"
            );
            overlapped |= below > agent.pane_areas.scrollback.y
                && top + i32::from(agent.pane_areas.scrollback.y) < i32::from(below);
            for y in 0..below {
                assert_ne!(buf.cell((rect.x, y)).unwrap().symbol(), "\u{2502}");
                for x in 0..buf.area.width {
                    let s = buf.cell((x, y)).unwrap().symbol();
                    assert!(
                        !["\u{256d}", "\u{256e}", "\u{2570}", "\u{256f}"].contains(&s),
                        "frame corner on header row {y} at scroll {offset}"
                    );
                }
            }
            if below > 0 {
                agent.handle_inline_media_click(rect.x + 1, below - 1);
                assert_eq!(grown(&agent, id), 0, "a header click grew the picture");
            }
        }
    }
    assert!(overlapped, "the picture never slid under the header");
}

/// With a pinned header, a grown picture with its frame and button row fits the transcript below the header, at two window sizes.
#[test]
fn a_grown_picture_fits_the_content_below_a_pinned_header() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    for (width, height) in [(120, 40), (100, 28)] {
        let (mut agent, id, _paths, _dir) = fixture(false, 1);
        draw(&mut agent, width, height);
        agent.scrollback.set_scroll_offset(6);
        draw(&mut agent, width, height);
        let content = content_area(&agent);
        assert!(content.y > 0, "no pinned header at {width}x{height}");
        click_first_picture(&mut agent);
        let cap = *agent
            .scrollback
            .get_by_id(id)
            .unwrap()
            .media_expanded
            .values()
            .next()
            .expect("grown");
        assert!(
            cap + 4 <= content.height,
            "{width}x{height}: {cap} rows + frame + button row + padding do not fit {}",
            content.height
        );
    }
}

/// A shrink with the picture's top above the transcript lands the picture below the header, not behind it.
#[test]
fn a_shrunk_picture_lands_below_the_pinned_header() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, id, paths, _dir) = fixture(false, 1);
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(5);
    draw(&mut agent, 120, 40);
    agent
        .scrollback
        .toggle_media_expanded(id, &paths[0], 30, 12);
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(5 + 8);
    draw(&mut agent, 120, 40);
    assert!(
        content_area(&agent).y > agent.pane_areas.scrollback.y,
        "no pinned header"
    );
    click_first_picture(&mut agent);
    assert_eq!(grown(&agent, id), 0, "shrunk");
    draw(&mut agent, 120, 40);
    let below = content_area(&agent).y;
    let frame_top =
        agent.inline_media_hits.media_areas[0].3 + i32::from(agent.pane_areas.scrollback.y);
    assert!(
        frame_top >= i32::from(below),
        "frame top row {frame_top} is behind the header, the transcript starts at row {below}"
    );
}

/// Following the bottom was on before the grow: the shrink resumes it, so new output stays in view.
#[test]
fn a_shrink_resumes_following_the_bottom() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last.png");
    tall_png(&path, 3);
    let mut agent = make_agent();
    agent.scrollback.push_block(RenderBlock::user_prompt("ask"));
    for i in 0..30 {
        agent.scrollback.push_block(RenderBlock::stub_non_groupable(
            format!("early {i}"),
            Color::Blue,
        ));
    }
    let mut tool = UseToolCallBlock::new("pw__shot");
    tool.image_ref = ScrollbackImageRef::from_path(&path);
    let id = agent
        .scrollback
        .push_block(RenderBlock::ToolCall(ToolCallBlock::UseTool(tool)));
    draw(&mut agent, 120, 40);
    draw(&mut agent, 120, 40);
    click_first_picture(&mut agent);
    assert_eq!(grown(&agent, id), 1);
    draw(&mut agent, 120, 40);
    click_first_picture(&mut agent);
    assert_eq!(grown(&agent, id), 0);
    draw(&mut agent, 120, 40);
    agent
        .scrollback
        .push_block(RenderBlock::stub_non_groupable("LATE LINE", Color::Blue));
    let screen = text(&draw(&mut agent, 120, 40));
    assert!(screen.contains("LATE LINE"), "new output ran off screen");
}

/// A grown picture whose file is gone still has a frame and a click area, and one click shrinks it.
#[test]
fn a_grown_picture_that_cannot_load_can_still_be_shrunk() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, id, paths, _dir) = fixture(false, 1);
    std::fs::remove_file(&paths[0]).unwrap();
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(0);
    agent.scrollback.toggle_media_expanded(id, &paths[0], 20, 6);
    draw(&mut agent, 120, 40);
    assert!(
        !agent.inline_media_hits.media_areas.is_empty(),
        "no click area for the grown picture"
    );
    click_first_picture(&mut agent);
    assert_eq!(grown(&agent, id), 0);
}

/// A loading or changed label never runs out of a narrow thumbnail.
#[test]
fn a_label_stays_inside_a_narrow_thumbnail() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, _id, paths, _dir) = fixture(false, 1);
    std::fs::remove_file(&paths[0]).unwrap();
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(0);
    let screen = text(&draw(&mut agent, 120, 40));
    assert!(
        !screen.contains("Loading") && !screen.contains("Image changed"),
        "the label spilled out of the thumbnail"
    );
}

/// Growing the second of two pictures in one block keeps the clicked picture's top edge where it was.
#[test]
fn growing_the_second_of_two_pictures_keeps_its_top_edge() {
    let _modes = crate::theme::cache::pin_theme();
    let _kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
    let (mut agent, id, paths, _dir) = fixture(false, 2);
    draw(&mut agent, 120, 40);
    agent.scrollback.set_scroll_offset(0);
    draw(&mut agent, 120, 40);
    let top_of = |agent: &AgentView| {
        agent
            .inline_media_hits
            .media_areas
            .iter()
            .find(|(_, p, ..)| *p == paths[1])
            .map(|(.., top)| *top)
            .expect("second picture on screen")
    };
    let (r, ..) = agent
        .inline_media_hits
        .media_areas
        .iter()
        .find(|(_, p, ..)| *p == paths[1])
        .cloned()
        .expect("second picture hit area");
    let before = top_of(&agent);
    assert!(
        agent
            .handle_inline_media_click(r.x + r.width / 2, r.y + r.height / 2)
            .is_some()
    );
    assert_eq!(grown(&agent, id), 1);
    draw(&mut agent, 120, 40);
    assert_eq!(top_of(&agent), before, "the clicked picture moved");
}
