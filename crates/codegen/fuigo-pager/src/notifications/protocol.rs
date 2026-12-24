use std::borrow::Cow;

use crate::notifications::tmux;
use crate::terminal::{MultiplexerKind, TerminalContext, TerminalName};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationProtocol {
    /// iTerm2/WezTerm/Warp: `\x1b]9;{message}\x07`
    Osc9,
    /// Kitty: `\x1b]99;i=fuigo;{message}\x1b\\`
    Osc99,
    /// Ghostty/VTE: `\x1b]777;notify;{title};{body}\x1b\\`
    Osc777,
    /// Universal fallback: `\x07`
    Bel,
    /// No notification capability
    None,
}

impl NotificationProtocol {
    /// Stable lowercase name for telemetry and analytics output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Osc9 => "osc9",
            Self::Osc99 => "osc99",
            Self::Osc777 => "osc777",
            Self::Bel => "bel",
            Self::None => "none",
        }
    }
}

/// Choose the best notification protocol for the current terminal environment.
pub fn select_protocol(ctx: &TerminalContext) -> NotificationProtocol {
    if ctx.multiplexer == MultiplexerKind::Zellij {
        return NotificationProtocol::Bel;
    }
    match ctx.brand {
        TerminalName::Iterm2 | TerminalName::WezTerm | TerminalName::WarpTerminal => {
            NotificationProtocol::Osc9
        }
        TerminalName::Kitty => NotificationProtocol::Osc99,
        TerminalName::Ghostty
        | TerminalName::Vte
        | TerminalName::Terminator
        | TerminalName::Foot => NotificationProtocol::Osc777,
        TerminalName::FuigoDesktop => NotificationProtocol::None,
        TerminalName::AppleTerminal
        | TerminalName::Alacritty
        | TerminalName::Rio
        | TerminalName::VsCode
        | TerminalName::WindowsTerminal
        | TerminalName::JetBrains
        | TerminalName::Cursor
        | TerminalName::Windsurf
        | TerminalName::Zed
        | TerminalName::Otty
        | TerminalName::Unknown => NotificationProtocol::Bel,
    }
}

const BEL_BYTE: &[u8] = b"\x07";

/// Strip C0/C1 controls (including BEL and C1 ST) so model-derived titles cannot terminate OSC/DCS early.
/// Tag characters, soft hyphens and other invisible format characters go too: a notification shows them as nothing, so they hide text.
fn sanitize_osc_text(s: &str) -> String {
    fuigo_tty_utils::scrub_unsafe_display(s, None).into_owned()
}

/// Build the OSC/BEL payload. `None` means emit nothing.
fn notification_sequence(
    protocol: NotificationProtocol,
    title: &str,
    body: &str,
) -> Option<Cow<'static, str>> {
    // The title is a session name, so it keeps ZWJ emoji and a valid flag; the body is strict
    let title = fuigo_tty_utils::scrub_unsafe_title(title);
    let body = sanitize_osc_text(body);
    Some(match protocol {
        // Body-only protocols fold the title (session name) into the body.
        // OSC 777 already uses the tab title as subtitle, so keep "Fuigo".
        NotificationProtocol::Osc9 => format!("\x1b]9;{body} \u{b7} {title}\x07").into(),
        NotificationProtocol::Osc99 => {
            format!("\x1b]99;i=fuigo;{body} \u{b7} {title}\x1b\\").into()
        }
        NotificationProtocol::Osc777 => format!("\x1b]777;notify;Fuigo;{body}\x1b\\").into(),
        NotificationProtocol::Bel => Cow::Borrowed("\x07"),
        NotificationProtocol::None => return None,
    })
}

/// Build the notification bytes ready for the tty. `None` means emit nothing.
///
/// When running under tmux the sequence is wrapped in DCS passthrough so the outer terminal sees it.
fn notification_bytes(
    protocol: NotificationProtocol,
    title: &str,
    body: &str,
    ctx: &TerminalContext,
) -> Option<Vec<u8>> {
    let sequence = notification_sequence(protocol, title, body)?;
    Some(if matches!(protocol, NotificationProtocol::Bel) {
        // A bell is plain BEL even under tmux: wrapped in DCS passthrough it is lost unless `allow-passthrough` is on.
        BEL_BYTE.to_vec()
    } else if ctx.is_tmux_backed() {
        tmux::tmux_passthrough(&sequence).into_bytes()
    } else {
        sequence.into_owned().into_bytes()
    })
}

/// Build the escape sequence for a notification and enqueue it on the terminal writer
/// (notifications fire from the event-loop thread; see `EscapeWriter`).
pub fn emit_notification(
    protocol: NotificationProtocol,
    title: &str,
    body: &str,
    ctx: &TerminalContext,
    writer: &crate::render::draw::EscapeWriter,
) {
    if let Some(bytes) = notification_bytes(protocol, title, body, ctx) {
        writer.emit(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P181: tag characters, soft hyphens and line separators must not reach an OSC notification.
    #[test]
    fn notification_text_drops_hidden_characters() {
        assert_eq!(
            sanitize_osc_text("a\u{e0041}b\u{00ad}c\u{2028}d\x07"),
            "abcd"
        );
        let seq = notification_sequence(
            NotificationProtocol::Osc777,
            "t\u{e0041}",
            "b\u{00ad}o\u{2028}dy",
        )
        .expect("a sequence");
        assert_eq!(seq.as_ref(), "\x1b]777;notify;Fuigo;body\x1b\\");
        // The title is a session name: its emoji joiners stay, its hidden characters go
        let seq = notification_sequence(
            NotificationProtocol::Osc9,
            "\u{1f468}\u{200d}\u{1f469}\u{e0041}\u{00ad}",
            "body",
        )
        .expect("a sequence");
        assert_eq!(
            seq.as_ref(),
            "\x1b]9;body \u{b7} \u{1f468}\u{200d}\u{1f469}\x07"
        );
    }
    use crate::terminal::{MultiplexerKind, TerminalContext, TerminalName};

    fn ctx_with_brand(brand: TerminalName) -> TerminalContext {
        TerminalContext {
            brand,
            ..Default::default()
        }
    }

    fn ctx_with_brand_and_mux(brand: TerminalName, mux: MultiplexerKind) -> TerminalContext {
        TerminalContext {
            brand,
            multiplexer: mux,
            ..Default::default()
        }
    }

    // --- tmux does NOT override protocol selection (passthrough is handled at emission time, not selection time) ---

    #[test]
    fn tmux_preserves_osc9_for_iterm2() {
        assert_eq!(
            select_protocol(&ctx_with_brand_and_mux(
                TerminalName::Iterm2,
                MultiplexerKind::Tmux
            )),
            NotificationProtocol::Osc9
        );
    }

    #[test]
    fn tmux_preserves_osc99_for_kitty() {
        assert_eq!(
            select_protocol(&ctx_with_brand_and_mux(
                TerminalName::Kitty,
                MultiplexerKind::Tmux
            )),
            NotificationProtocol::Osc99
        );
    }

    /// tmux drops a DCS-wrapped BEL unless `allow-passthrough` is on; a bell is just BEL to tmux.
    #[test]
    fn bel_under_tmux_is_a_raw_bell() {
        let ctx = ctx_with_brand_and_mux(TerminalName::Iterm2, MultiplexerKind::Tmux);
        let bytes = notification_bytes(NotificationProtocol::Bel, "t", "b", &ctx).unwrap();
        assert_eq!(bytes, b"\x07");
    }

    // --- screen does not override ---

    #[test]
    fn screen_preserves_osc777_for_ghostty() {
        assert_eq!(
            select_protocol(&ctx_with_brand_and_mux(
                TerminalName::Ghostty,
                MultiplexerKind::Screen
            )),
            NotificationProtocol::Osc777
        );
    }

    fn capture_writer() -> (
        crate::render::draw::EscapeWriter,
        std::sync::mpsc::Receiver<crate::render::draw::WriterPayload>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let writer =
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new());
        (writer, rx)
    }

    /// The emit path enqueues the built bytes on the writer queue (never an inline tty write).
    #[test]
    fn emit_enqueues_bytes_on_writer_queue() {
        let ctx = ctx_with_brand(TerminalName::Ghostty);
        let (writer, rx) = capture_writer();
        emit_notification(NotificationProtocol::Osc777, "title", "body", &ctx, &writer);
        let payload = rx.try_recv().expect("one payload enqueued");
        assert_eq!(
            payload.data(),
            "\x1b]777;notify;Fuigo;body\x1b\\".as_bytes()
        );
    }

    #[test]
    fn emit_none_enqueues_nothing() {
        let ctx = ctx_with_brand(TerminalName::FuigoDesktop);
        let (writer, rx) = capture_writer();
        emit_notification(NotificationProtocol::None, "title", "body", &ctx, &writer);
        assert!(rx.try_recv().is_err(), "no payload expected");
    }

    #[test]
    fn emit_bel_enqueues_the_bell_byte() {
        let ctx = ctx_with_brand(TerminalName::Unknown);
        let (writer, rx) = capture_writer();
        emit_notification(NotificationProtocol::Bel, "", "", &ctx, &writer);
        assert_eq!(rx.try_recv().expect("bell enqueued").data(), b"\x07");
    }

    #[test]
    fn bytes_tmux_backed_wraps_in_dcs_passthrough() {
        let ctx = TerminalContext {
            brand: TerminalName::Iterm2,
            multiplexer: MultiplexerKind::Tmux,
            tmux_version: Some("tmux 3.3".into()),
            ..Default::default()
        };
        let bytes = notification_bytes(NotificationProtocol::Osc9, "t", "b", &ctx).expect("bytes");
        assert!(bytes.starts_with(b"\x1bPtmux;"), "missing DCS passthrough");
    }

    #[test]
    fn notification_sequence_strips_controls_from_title_and_body() {
        let seq = notification_sequence(
            NotificationProtocol::Osc9,
            "ti\x1btle\u{9c}",
            "bo\x07dy\x18",
        )
        .expect("osc9 yields a sequence");
        assert_eq!(seq.as_ref(), "\x1b]9;body \u{b7} title\x07");
    }

    #[test]
    fn notification_sequence_osc99_and_osc777_strip_controls() {
        let osc99 = notification_sequence(NotificationProtocol::Osc99, "t\x1b", "b\x07")
            .expect("osc99 yields a sequence");
        assert_eq!(osc99.as_ref(), "\x1b]99;i=fuigo;b \u{b7} t\x1b\\");

        let osc777 = notification_sequence(NotificationProtocol::Osc777, "ignored\x1b", "b\x1body")
            .expect("osc777 yields a sequence");
        assert_eq!(osc777.as_ref(), "\x1b]777;notify;Fuigo;body\x1b\\");
    }

    #[test]
    fn notification_sequence_none_is_none() {
        assert!(notification_sequence(NotificationProtocol::None, "t", "b").is_none());
    }

    // --- exhaustive brand coverage in a table-driven test ---

    #[test]
    fn all_brands_have_defined_protocol() {
        let cases: &[(TerminalName, NotificationProtocol)] = &[
            (TerminalName::Iterm2, NotificationProtocol::Osc9),
            (TerminalName::WezTerm, NotificationProtocol::Osc9),
            (TerminalName::WarpTerminal, NotificationProtocol::Osc9),
            (TerminalName::Kitty, NotificationProtocol::Osc99),
            (TerminalName::Ghostty, NotificationProtocol::Osc777),
            (TerminalName::Vte, NotificationProtocol::Osc777),
            (TerminalName::Foot, NotificationProtocol::Osc777),
            (TerminalName::FuigoDesktop, NotificationProtocol::None),
            (TerminalName::AppleTerminal, NotificationProtocol::Bel),
            (TerminalName::Alacritty, NotificationProtocol::Bel),
            (TerminalName::VsCode, NotificationProtocol::Bel),
            (TerminalName::WindowsTerminal, NotificationProtocol::Bel),
            (TerminalName::Unknown, NotificationProtocol::Bel),
        ];

        for &(brand, expected) in cases {
            let ctx = ctx_with_brand(brand);
            assert_eq!(
                select_protocol(&ctx),
                expected,
                "protocol mismatch for {brand:?}"
            );
        }
    }

    #[test]
    fn zellij_forces_bel_for_all_osc_brands() {
        let osc_brands = [
            TerminalName::Iterm2,
            TerminalName::WezTerm,
            TerminalName::WarpTerminal,
            TerminalName::Kitty,
            TerminalName::Ghostty,
            TerminalName::Vte,
        ];
        for brand in osc_brands {
            let ctx = ctx_with_brand_and_mux(brand, MultiplexerKind::Zellij);
            assert_eq!(
                select_protocol(&ctx),
                NotificationProtocol::Bel,
                "zellij should force BEL for {brand:?}"
            );
        }
    }
}
