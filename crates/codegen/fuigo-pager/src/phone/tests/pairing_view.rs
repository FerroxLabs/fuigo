//! The pairing screen: the QR holds the link in byte mode, the code is asked only after the proof, and the typed code
//! reaches the tunnel exactly as typed.

use super::*;
use crossterm::event::KeyEventKind;

const LINK: &str = "https://app.murage.ai/#pair=AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QEFCQ0RFRkdISUpLTE1OT1BRUlNUVVZXWFlaW1xdXl9gYWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXp7fH1-f4A";

fn press(view: &mut PairingView, code: KeyCode) -> PairingKey {
    view.key(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    })
}

fn screen(view: &PairingView, width: u16, height: u16) -> (Buffer, Rect) {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    view.render(area, &mut buf, 1_800_000_000);
    (buf, area)
}

/// The drawn QR is the byte-mode code of exactly the link, two modules per cell, dark on light.
#[test]
fn the_qr_is_the_link_in_byte_mode() {
    let view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    let side = view.modules.len();
    let (buf, _) = screen(&view, 120, 80);
    let mut drawn = vec![vec![false; side]; side];
    for y in 0..side.div_ceil(2) {
        for x in 0..side {
            let cell = &buf[(x as u16, y as u16)];
            assert_eq!(cell.bg, Color::White);
            let (top, bottom) = match cell.symbol() {
                "\u{2588}" => (true, true),
                "\u{2580}" => (true, false),
                "\u{2584}" => (false, true),
                " " => (false, false),
                other => panic!("unexpected cell {other:?}"),
            };
            drawn[2 * y][x] = top;
            if 2 * y + 1 < side {
                drawn[2 * y + 1][x] = bottom;
            }
        }
    }
    // An independent build of the same byte-mode code.
    let mut bits = qrcode::bits::Bits::new(qrcode::Version::Normal(1));
    let version = (1..=40)
        .find(|v| {
            bits = qrcode::bits::Bits::new(qrcode::Version::Normal(*v));
            bits.push_byte_data(LINK.as_bytes()).is_ok()
                && bits.push_terminator(qrcode::EcLevel::M).is_ok()
        })
        .unwrap();
    let code = qrcode::QrCode::with_bits(bits, qrcode::EcLevel::M).unwrap();
    assert_eq!(code.version(), qrcode::Version::Normal(version));
    let width = code.width();
    assert_eq!(side, width + 4);
    let colors = code.to_colors();
    for y in 0..side {
        for x in 0..side {
            let inside = (2..2 + width).contains(&x) && (2..2 + width).contains(&y);
            let dark = inside && colors[(y - 2) * width + (x - 2)] == qrcode::Color::Dark;
            assert_eq!(drawn[y][x], dark, "module {x},{y}");
        }
    }
    // The link follows in full, wrapped.
    let text: String = (0..80u16)
        .flat_map(|y| (0..120u16).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol().to_owned())
        .collect();
    assert!(text.contains("The code expires in 120 s"));
    let compact: String = text.split_whitespace().collect();
    assert!(compact.contains(LINK));
}

/// A terminal too small for the code shows the link alone.
#[test]
fn a_small_terminal_shows_the_link_without_the_code() {
    let view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    let (buf, _) = screen(&view, 40, 20);
    assert!(buf[(0, 0)].symbol() == "E", "Enlarge the terminal ...");
    assert!((0..40u16).all(|x| buf[(x, 0)].bg != Color::White));
}

/// Review note 6: in a window that just fits the code and five rows, the wrapped link and the expiry would fall off;
/// the QR gives way and the whole link and the expiry line are shown.
#[test]
fn the_link_and_the_expiry_are_never_cut_off() {
    let view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    let side = view.modules.len() as u16;
    let (buf, area) = screen(&view, side, side.div_ceil(2) + 5);
    let text: String = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|at| buf[at].symbol().to_owned())
        .collect();
    assert!(text.contains(LINK), "the link is cut");
    assert!(
        text.contains("The code expires in 120 s."),
        "the expiry is cut"
    );
}

/// No code is asked before the proof; then the typed bytes go out exactly as typed (no case folding, spaces kept), and
/// the prompt names the phone.
#[test]
fn the_code_is_asked_only_after_the_proof_and_submitted_as_typed() {
    let mut view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    assert_eq!(press(&mut view, KeyCode::Char('A')), PairingKey::None);
    assert_eq!(press(&mut view, KeyCode::Enter), PairingKey::None);
    view.apply(&Output::AskCode {
        device_name: "iPhone · Safari".into(),
    });
    assert_eq!(
        view.lines(1_800_000_000)[0],
        "Type the code shown on \"iPhone · Safari\":"
    );
    for c in "ab C1".chars() {
        assert_eq!(press(&mut view, KeyCode::Char(c)), PairingKey::None);
    }
    press(&mut view, KeyCode::Backspace);
    press(&mut view, KeyCode::Char('2'));
    assert_eq!(
        press(&mut view, KeyCode::Enter),
        PairingKey::Submit(b"ab C2".to_vec())
    );
    view.apply(&Output::WrongCode { left: 2 });
    assert!(
        view.lines(0)
            .contains(&"Wrong code. 2 tries left.".to_owned())
    );
    assert_eq!(view.lines(0)[1], "> ", "the input starts empty again");
    for _ in 0..40 {
        press(&mut view, KeyCode::Char('Z'));
    }
    assert_eq!(
        press(&mut view, KeyCode::Enter),
        PairingKey::Submit(vec![b'Z'; 16]),
        "input is bounded"
    );
    assert_eq!(press(&mut view, KeyCode::Esc), PairingKey::Cancel);
}

/// The end of the offer is shown with its reason and closes on any key; the link is no longer drawn.
#[test]
fn an_ended_offer_shows_why_and_closes() {
    let mut view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    view.apply(&Output::Burned(Burned::AnotherDevice));
    assert_eq!(view.stage, Stage::Ended(Burned::AnotherDevice));
    let (buf, _) = screen(&view, 120, 80);
    let text: String = (0..80u16)
        .flat_map(|y| (0..120u16).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol().to_owned())
        .collect();
    assert!(text.contains("Another device tried to pair."));
    assert!(!text.contains("#pair="));
    assert_eq!(press(&mut view, KeyCode::Char('x')), PairingKey::Close);
    let mut view = PairingView::new(LINK.into(), 1_800_000_120).unwrap();
    view.apply(&Output::Paired {
        device_name: "Phone".into(),
    });
    assert_eq!(view.lines(0), vec!["Paired with \"Phone\". Press any key."]);
}
