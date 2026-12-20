//! The pairing screen of `/remote` (design 3.2, `W-REMOTE-WIRE.md` "Offer and Noise"): the one-time offer as a QR code
//! and as its link, then, only after the phone proved the offer, the prompt for the code the phone shows.
//!
//! The QR holds exactly the ASCII link in byte mode. The link carries the offer's psk: it is drawn and nowhere else (no
//! log, no toast, no clipboard), and it is wiped when the screen closes. The typed code goes to the tunnel exactly as
//! typed: no case folding, no trimming of spaces, nothing but the Enter key removed.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use fuigo_shell::leader::PairRef;
use fuigo_shell::phone::devices::PeerPin;
use fuigo_shell::phone::peer_pairing::PairingEvent;
use fuigo_shell::phone::tunnel::{Burned, Output};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::peer_ui::MachineChoice;

/// Longest input kept; the tunnel accepts exactly six characters and counts anything else as a wrong code.
const TYPED_MAX: usize = 16;
/// Light modules around the code, as scanners expect.
const QUIET: usize = 2;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Waiting for a phone to scan the offer.
    Scan,
    /// The phone proved the offer; its code is asked.
    Code {
        device_name: String,
        left: u8,
    },
    Paired {
        device_name: String,
    },
    Ended(Burned),
}

/// What a key press asks of the pager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PairingKey {
    None,
    /// The typed bytes for [`fuigo_shell::phone::tunnel::Host::confirm`].
    Submit(Vec<u8>),
    /// Esc: burn the offer and close.
    Cancel,
    /// The pairing ended; any key closes the screen.
    Close,
}

pub(crate) struct PairingView {
    link: String,
    /// Dark modules, row by row, with the quiet zone.
    modules: Vec<Vec<bool>>,
    expires: u64,
    pub(crate) stage: Stage,
    typed: String,
}

impl Drop for PairingView {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.link).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

/// The QR of `text` in byte mode at the smallest version that holds it, error correction M.
fn byte_mode_qr(text: &str) -> Option<Vec<Vec<bool>>> {
    use qrcode::bits::Bits;
    use qrcode::{EcLevel, QrCode, Version};
    let code = (1..=40).find_map(|version| {
        let mut bits = Bits::new(Version::Normal(version));
        bits.push_byte_data(text.as_bytes()).ok()?;
        bits.push_terminator(EcLevel::M).ok()?;
        QrCode::with_bits(bits, EcLevel::M).ok()
    })?;
    let width = code.width();
    let colors = code.to_colors();
    let side = width + 2 * QUIET;
    Some(
        (0..side)
            .map(|y| {
                (0..side)
                    .map(|x| {
                        let inside = (QUIET..QUIET + width).contains(&x)
                            && (QUIET..QUIET + width).contains(&y);
                        inside && colors[(y - QUIET) * width + (x - QUIET)] == qrcode::Color::Dark
                    })
                    .collect()
            })
            .collect(),
    )
}

impl PairingView {
    /// `link` is the offer's link (`Offer::link`), `expires` its expiry in Unix seconds.
    pub(crate) fn new(link: String, expires: u64) -> Option<Self> {
        let modules = byte_mode_qr(&link)?;
        Some(Self {
            link,
            modules,
            expires,
            stage: Stage::Scan,
            typed: String::new(),
        })
    }

    /// A tunnel event about this offer.
    pub(crate) fn apply(&mut self, output: &Output) {
        self.stage = match output {
            Output::AskCode { device_name } => Stage::Code {
                device_name: device_name.clone(),
                left: 3,
            },
            Output::WrongCode { left } => match &self.stage {
                Stage::Code { device_name, .. } => Stage::Code {
                    device_name: device_name.clone(),
                    left: *left,
                },
                _ => return,
            },
            Output::Paired { device_name } => Stage::Paired {
                device_name: device_name.clone(),
            },
            Output::Burned(why) => Stage::Ended(*why),
            _ => return,
        };
        self.typed.clear();
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> PairingKey {
        if matches!(self.stage, Stage::Paired { .. } | Stage::Ended(_)) {
            return PairingKey::Close;
        }
        match key.code {
            KeyCode::Esc => PairingKey::Cancel,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                PairingKey::Cancel
            }
            _ if !matches!(self.stage, Stage::Code { .. }) => PairingKey::None,
            KeyCode::Enter => PairingKey::Submit(std::mem::take(&mut self.typed).into_bytes()),
            KeyCode::Backspace => {
                self.typed.pop();
                PairingKey::None
            }
            KeyCode::Char(c) if self.typed.len() + c.len_utf8() <= TYPED_MAX => {
                self.typed.push(c);
                PairingKey::None
            }
            _ => PairingKey::None,
        }
    }

    /// The text under the code (or instead of it once the phone proved the offer).
    pub(crate) fn lines(&self, now: u64) -> Vec<String> {
        match &self.stage {
            Stage::Scan => {
                let left = self.expires.saturating_sub(now);
                vec![
                    "Scan this code with the phone signed in to the same Murage account,".into(),
                    "or open the link below on it.".into(),
                    self.link.clone(),
                    format!("The code expires in {left} s. Esc cancels."),
                ]
            }
            Stage::Code { device_name, left } => {
                let mut lines = vec![
                    format!("Type the code shown on \"{device_name}\":"),
                    format!("> {}", self.typed),
                ];
                if *left < 3 {
                    lines.push(format!(
                        "Wrong code. {left} {} left.",
                        if *left == 1 { "try" } else { "tries" }
                    ));
                }
                lines.push("Esc cancels.".into());
                lines
            }
            Stage::Paired { device_name } => {
                vec![format!("Paired with \"{device_name}\". Press any key.")]
            }
            Stage::Ended(why) => vec![why.message().to_owned(), "Press any key.".into()],
        }
    }

    /// Draw the QR (two modules per cell, dark on light whatever the theme) and the text below it. A terminal too small
    /// for the code shows the link alone.
    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, now: u64) {
        let mut y = area.y;
        let side = self.modules.len();
        let width = usize::from(area.width.max(1));
        let lines = self.lines(now);
        // Every text row as wrapped below: the link and the expiry stay on screen whole (REM/R3 review note 6).
        let text_rows: usize = lines
            .iter()
            .map(|line| line.chars().count().div_ceil(width).max(1))
            .sum();
        let fits = side <= usize::from(area.width)
            && side.div_ceil(2) + 1 + text_rows <= usize::from(area.height);
        if matches!(self.stage, Stage::Scan) && fits {
            let style = Style::default().fg(Color::Black).bg(Color::White);
            for pair in self.modules.chunks(2) {
                for (x, top) in pair[0].iter().enumerate() {
                    let bottom = pair.get(1).is_some_and(|row| row[x]);
                    let symbol = match (*top, bottom) {
                        (true, true) => "\u{2588}",
                        (true, false) => "\u{2580}",
                        (false, true) => "\u{2584}",
                        (false, false) => " ",
                    };
                    buf[(area.x + x as u16, y)]
                        .set_symbol(symbol)
                        .set_style(style);
                }
                y += 1;
            }
            y += 1;
        } else if matches!(self.stage, Stage::Scan) {
            buf.set_string(
                area.x,
                y,
                "Enlarge the terminal to show the QR code.",
                Style::default(),
            );
            y += 2;
        }
        draw_wrapped(area, buf, y, lines);
    }
}

/// Long lines (the link, the warning) wrap rather than lose their end.
fn draw_wrapped(area: Rect, buf: &mut Buffer, mut y: u16, lines: Vec<String>) {
    let width = usize::from(area.width.max(1));
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        for part in chars.chunks(width) {
            if y >= area.bottom() {
                return;
            }
            let part: String = part.iter().collect();
            buf.set_string(area.x, y, part, Style::default());
            y += 1;
        }
    }
}

/// Each pairing's live state as the link has it at draw time (R-456 (6)): online only with a route after the tunnel's
/// authenticated hellos (W-XPEER §2.3), incompatible on another wire version, else offline. No link: all offline.
#[derive(Default)]
pub(crate) struct MachineLive {
    pub(crate) online: std::collections::BTreeSet<[u8; 16]>,
    pub(crate) incompatible: std::collections::BTreeSet<[u8; 16]>,
}

impl MachineLive {
    pub(crate) fn state(&self, pair_ref: &[u8; 16]) -> &'static str {
        if self.incompatible.contains(pair_ref) {
            "incompatible"
        } else if self.online.contains(pair_ref) {
            "online"
        } else {
            "offline"
        }
    }

    /// R-460 (2): the update guidance under an incompatible row.
    pub(crate) fn guidance(&self, pair_ref: &[u8; 16]) -> Option<String> {
        self.incompatible
            .contains(pair_ref)
            .then(|| format!("    {}", fuigo_shell::phone::peer::UPDATE_GUIDANCE))
    }
}

/// `/remote machines` (W-XPEER §§2.2, 2.3): the machines paired here, and on one of them the choice to deliver its
/// messages without asking. The choice and its warning are shown before Enter can change it; Enter there is the local
/// key confirmation for that exact pairing, Esc leaves it unchanged. Labels are drawn escaped and capped.
pub(crate) struct MachinesView {
    /// Every row of this account's store, with whether it qualifies now; one that does not is "Pairing incomplete".
    rows: Vec<(PeerPin, bool)>,
    selected: usize,
    /// The selected row's choice and warning are on screen.
    shown: bool,
    /// A save runs off the UI thread; Enter waits for its answer.
    pub(crate) saving: bool,
    note: Option<String>,
}

/// What a key press on Machines asks of the pager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MachinesKey {
    None,
    Close,
    /// Enter on the shown choice: the key confirmation, checked against the store as it is now.
    Confirm(KeyEvent),
    /// Enter on a shown incomplete row: remove that one row here (W-XPEER §2.2).
    Remove([u8; 16]),
}

/// The X2a choice of one stored pin; its counter is the generation a confirmation must still match.
pub(crate) fn machine_choice(pin: &PeerPin) -> MachineChoice {
    MachineChoice {
        pair: PairRef(pin.pair_ref),
        generation: pin.counter,
        enabled: pin.deliver_without_asking,
    }
}

impl MachinesView {
    pub(crate) fn new(rows: Vec<(PeerPin, bool)>) -> Self {
        Self {
            rows,
            selected: 0,
            shown: false,
            saving: false,
            note: None,
        }
    }

    /// The rows as the store has them now; the selection stays on the same pairing when it is still there.
    pub(crate) fn reload(&mut self, rows: Vec<(PeerPin, bool)>, note: Option<String>) {
        let at = self.shown_row().and_then(|(pin, _)| {
            rows.iter()
                .position(|(row, _)| row.pair_ref == pin.pair_ref)
        });
        self.shown &= at.is_some();
        self.selected = at.unwrap_or(0);
        self.rows = rows;
        self.note = note;
    }

    fn shown_row(&self) -> Option<&(PeerPin, bool)> {
        self.rows.get(self.selected).filter(|_| self.shown)
    }

    /// The pin whose choice is on screen; an incomplete row has none.
    pub(crate) fn shown_pin(&self) -> Option<&PeerPin> {
        self.shown_row()
            .filter(|(_, qualifies)| *qualifies)
            .map(|(pin, _)| pin)
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> MachinesKey {
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                MachinesKey::Close
            }
            KeyCode::Esc if self.shown => {
                self.shown = false;
                self.note = None;
                MachinesKey::None
            }
            KeyCode::Esc => MachinesKey::Close,
            KeyCode::Enter if self.shown && !self.saving => match self.shown_row() {
                Some((pin, false)) => MachinesKey::Remove(pin.pair_ref),
                _ => MachinesKey::Confirm(key),
            },
            KeyCode::Enter if !self.rows.is_empty() => {
                self.shown = true;
                self.note = None;
                MachinesKey::None
            }
            KeyCode::Up if !self.shown => {
                self.selected = self.selected.saturating_sub(1);
                MachinesKey::None
            }
            KeyCode::Down if !self.shown => {
                self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
                MachinesKey::None
            }
            _ => MachinesKey::None,
        }
    }

    pub(crate) fn lines(&self, live: &MachineLive) -> Vec<String> {
        let mut lines = vec!["Machines paired with this one".to_owned(), String::new()];
        if self.rows.is_empty() {
            lines.push("No paired machines.".into());
        }
        for (at, (pin, qualifies)) in self.rows.iter().enumerate() {
            lines.push(format!(
                "{} {}  {}  {}",
                if at == self.selected { '>' } else { ' ' },
                crate::peer_ui::text_field(&pin.label, 40),
                PairRef(pin.pair_ref),
                if *qualifies {
                    format!(
                        "{}  {}",
                        machine_choice(pin).checkbox(),
                        live.state(&pin.pair_ref)
                    )
                } else {
                    "Pairing incomplete".to_owned()
                },
            ));
            if *qualifies {
                lines.extend(live.guidance(&pin.pair_ref));
            }
        }
        lines.push(String::new());
        match self.shown_row() {
            Some((pin, false)) => {
                lines.push(format!(
                    "Pairing incomplete with {}: it cannot be used. Remove it, then pair again with /remote pair --peer.",
                    crate::peer_ui::text_field(&pin.label, 40)
                ));
                lines.push(if self.saving {
                    "Removing...".to_owned()
                } else {
                    "Enter removes it here. Esc keeps it.".to_owned()
                });
            }
            Some((pin, true)) => {
                let choice = machine_choice(pin);
                lines.push(format!(
                    "On this machine, for {}:",
                    crate::peer_ui::text_field(&pin.label, 40)
                ));
                lines.push(choice.checkbox());
                lines.push(choice.warning().to_owned());
                lines.push(if self.saving {
                    "Saving...".to_owned()
                } else {
                    "Enter changes it. Esc leaves it as it is.".to_owned()
                });
            }
            None => lines.push(
                "Up/Down select, Enter shows the delivery choice or removes an incomplete pairing, Esc closes."
                    .into(),
            ),
        }
        lines.push(
            "Unpair one: /remote revoke --peer <ref>, or all: /remote revoke --peer all.".into(),
        );
        if let Some(note) = &self.note {
            lines.push(note.clone());
        }
        lines
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, live: &MachineLive) {
        draw_wrapped(area, buf, area.y, self.lines(live));
    }
}

/// Shown on both machines before consent (W-XPEER §2.2), with the other machine's label and key fingerprint.
pub(crate) const MACHINE_PAIRING_WARNING: &str = "Each machine can see the names, references and addresses of your open, opted-in sessions while connected. Murage sees machine labels and IDs. Every message from the other machine waits for you by default. You have five minutes to release it at the receiving terminal. A phone cannot release it. Delivery can start a paid turn and use tools. Pairing gives no permission to type as you or approve a tool. If you lose a machine, sign in at https://app.murage.ai and open Devices. Choose Unpair all machines, then Sign out everywhere.";
/// Longest offer paste kept; the engine's strict decoder refuses anything else.
const PASTE_MAX: usize = 4096;

/// Where `/remote pair --peer` is (W-XPEER §2.2 steps 1, 3 and 5). The screen drives the link's machine control only:
/// it sends commands and shows the engine's events, with the engine's fixed texts.
pub(crate) enum MachineStage {
    /// Show offer (this machine offers) or Enter offer (the other one did).
    Choose {
        enter: bool,
    },
    Waiting(&'static str),
    /// A: the paste to carry to the other machine privately; drawn here and nowhere else.
    Offer {
        paste: String,
        expires: u64,
    },
    /// B: hidden input for the other machine's paste.
    Paste {
        typed: String,
    },
    /// B: the warning and the other machine, before consent.
    Consent {
        label: String,
        fingerprint: String,
    },
    /// B: the code for the other machine.
    ShowCode {
        label: String,
        code: String,
    },
    /// A: the warning, the other machine and the typed code.
    Code {
        label: String,
        fingerprint: String,
        typed: String,
        left: u8,
    },
    Paired {
        label: String,
        pair_ref: [u8; 16],
    },
    Ended(String),
}

/// What a key on the machine pairing screen asks of the pager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MachinePairingKey {
    None,
    /// Before any command, or after the pairing ended: the screen closes.
    Close,
    /// Esc during an attempt: cancel it and close.
    Cancel,
    Offer,
    Enter(String),
    Consent,
    Code(Vec<u8>),
}

pub(crate) struct MachinePairingView {
    pub(crate) stage: MachineStage,
    /// The other machine's authenticated label, kept from consent for the code it is shown with.
    other: String,
}

/// The offer and typed text are pairing material: wiped when the screen closes or moves on, as the phone screen does.
impl Drop for MachineStage {
    fn drop(&mut self) {
        let secret = match self {
            Self::Offer { paste, .. } => paste,
            Self::Paste { typed } | Self::Code { typed, .. } => typed,
            _ => return,
        };
        let mut bytes = std::mem::take(secret).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

impl MachinePairingView {
    pub(crate) fn new() -> Self {
        Self {
            stage: MachineStage::Choose { enter: false },
            other: String::new(),
        }
    }

    /// The answer to Show offer: the paste, or why there is none.
    pub(crate) fn offered(&mut self, answer: Result<String, String>, now: u64) {
        self.stage = match answer {
            Ok(paste) => MachineStage::Offer {
                paste,
                expires: now + fuigo_shell::phone::peer_pairing::OFFER_SECONDS,
            },
            Err(why) => MachineStage::Ended(why),
        };
    }

    /// The answer to Enter offer: refused, or started (the events follow).
    pub(crate) fn entered(&mut self, answer: Result<(), String>) {
        if let Err(why) = answer {
            self.stage = MachineStage::Ended(why);
        }
    }

    /// One event of the engine about this attempt.
    pub(crate) fn apply(&mut self, event: PairingEvent) {
        if let PairingEvent::AskConsent { label, .. } | PairingEvent::TypeCode { label, .. } =
            &event
        {
            self.other.clone_from(label);
        }
        self.stage = match event {
            PairingEvent::AskConsent { label, fingerprint } => {
                MachineStage::Consent { label, fingerprint }
            }
            PairingEvent::ShowCode(code) => MachineStage::ShowCode {
                label: self.other.clone(),
                code,
            },
            PairingEvent::TypeCode { label, fingerprint } => MachineStage::Code {
                label,
                fingerprint,
                typed: String::new(),
                left: 3,
            },
            PairingEvent::WrongCode { left } => match &self.stage {
                MachineStage::Code {
                    label, fingerprint, ..
                } => MachineStage::Code {
                    label: label.clone(),
                    fingerprint: fingerprint.clone(),
                    typed: String::new(),
                    left,
                },
                _ => return,
            },
            PairingEvent::Paired { label, pair_ref } => MachineStage::Paired { label, pair_ref },
            PairingEvent::Incomplete => {
                MachineStage::Ended(fuigo_shell::phone::peer_pairing::INCOMPLETE.to_owned())
            }
            PairingEvent::Failed(why) => MachineStage::Ended(why.to_owned()),
        };
    }

    /// Whether a command was sent for this screen (Esc then cancels it).
    pub(crate) fn attempting(&self) -> bool {
        !matches!(
            self.stage,
            MachineStage::Choose { .. }
                | MachineStage::Paste { .. }
                | MachineStage::Paired { .. }
                | MachineStage::Ended(_)
        )
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> MachinePairingKey {
        if matches!(
            self.stage,
            MachineStage::Paired { .. } | MachineStage::Ended(_)
        ) {
            return MachinePairingKey::Close;
        }
        let cancel = key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL));
        if cancel {
            return if self.attempting() {
                MachinePairingKey::Cancel
            } else {
                MachinePairingKey::Close
            };
        }
        match (&mut self.stage, key.code) {
            (MachineStage::Choose { enter }, KeyCode::Up | KeyCode::Down) => {
                *enter = !*enter;
                MachinePairingKey::None
            }
            (MachineStage::Choose { enter: false }, KeyCode::Enter) => {
                self.stage = MachineStage::Waiting("Preparing the offer...");
                MachinePairingKey::Offer
            }
            (MachineStage::Choose { enter: true }, KeyCode::Enter) => {
                // Sized once, so typing or pasting never leaves an unwiped copy behind a reallocation.
                self.stage = MachineStage::Paste {
                    typed: String::with_capacity(PASTE_MAX),
                };
                MachinePairingKey::None
            }
            (MachineStage::Paste { typed }, KeyCode::Enter) if !typed.is_empty() => {
                let paste = std::mem::take(typed);
                self.stage = MachineStage::Waiting("Connecting to the other machine...");
                MachinePairingKey::Enter(paste)
            }
            (MachineStage::Consent { .. }, KeyCode::Enter) => {
                self.stage = MachineStage::Waiting("Waiting for the other machine...");
                MachinePairingKey::Consent
            }
            (MachineStage::Code { typed, .. }, KeyCode::Enter) => {
                MachinePairingKey::Code(std::mem::take(typed).into_bytes())
            }
            (MachineStage::Paste { typed }, KeyCode::Backspace)
            | (MachineStage::Code { typed, .. }, KeyCode::Backspace) => {
                typed.pop();
                MachinePairingKey::None
            }
            (MachineStage::Paste { typed }, KeyCode::Char(c)) => {
                push_capped(typed, c, PASTE_MAX);
                MachinePairingKey::None
            }
            (MachineStage::Code { typed, .. }, KeyCode::Char(c)) => {
                push_capped(typed, c, TYPED_MAX);
                MachinePairingKey::None
            }
            _ => MachinePairingKey::None,
        }
    }

    /// A paste goes into the hidden Enter-offer input only, as typed characters do: never drawn, never submitted by
    /// itself (control characters, a newline included, are dropped), wiped with the stage.
    pub(crate) fn paste(&mut self, text: &str) {
        if let MachineStage::Paste { typed } = &mut self.stage {
            for c in text.chars() {
                push_capped(typed, c, PASTE_MAX);
            }
        }
    }

    pub(crate) fn lines(&self, now: u64) -> Vec<String> {
        let other = |label: &str, fingerprint: &str| {
            format!(
                "The other machine: \"{}\", key {}",
                crate::peer_ui::text_field(label, 40),
                crate::peer_ui::text_field(fingerprint, 64)
            )
        };
        let mut lines = vec![
            "Pair with another of your machines".to_owned(),
            String::new(),
        ];
        match &self.stage {
            MachineStage::Choose { enter } => {
                let mark = |on: bool| if on { '>' } else { ' ' };
                lines.push(format!("{} Show offer (start here)", mark(!enter)));
                lines.push(format!(
                    "{} Enter offer (the other machine showed one)",
                    mark(*enter)
                ));
                lines.push("Up/Down select, Enter chooses, Esc cancels.".into());
            }
            MachineStage::Waiting(what) => lines.push((*what).to_owned()),
            MachineStage::Offer { paste, expires } => {
                lines.push("Copy this offer to the other machine privately, then choose Enter offer there:".into());
                lines.push(paste.clone());
                lines.push(format!(
                    "The offer expires in {} s. Esc cancels.",
                    expires.saturating_sub(now)
                ));
            }
            MachineStage::Paste { typed } => {
                lines.push("Paste the offer from the other machine. It is not shown.".into());
                lines.push(format!("Received: {} characters", typed.chars().count()));
                lines.push("Enter connects, Esc cancels.".into());
            }
            MachineStage::Consent { label, fingerprint } => {
                lines.push(other(label, fingerprint));
                lines.push(MACHINE_PAIRING_WARNING.to_owned());
                lines.push("Enter pairs, Esc cancels.".into());
            }
            MachineStage::ShowCode { label, code } => {
                lines.push(format!(
                    "Type this code on \"{}\": {code}",
                    crate::peer_ui::text_field(label, 40)
                ));
                lines.push("Esc cancels.".into());
            }
            MachineStage::Code {
                label,
                fingerprint,
                typed,
                left,
            } => {
                lines.push(other(label, fingerprint));
                lines.push(MACHINE_PAIRING_WARNING.to_owned());
                lines.push("Type the code the other machine shows to pair:".into());
                lines.push(format!("> {typed}"));
                if *left < 3 {
                    lines.push(format!(
                        "Wrong code. {left} {} left.",
                        if *left == 1 { "try" } else { "tries" }
                    ));
                }
                lines.push("Esc cancels.".into());
            }
            MachineStage::Paired { label, pair_ref } => {
                lines.push(format!(
                    "Paired with \"{}\" ({}). Its messages wait for you; /remote machines changes that.",
                    crate::peer_ui::text_field(label, 40),
                    PairRef(*pair_ref)
                ));
                lines.push("Press any key.".into());
            }
            MachineStage::Ended(why) => {
                lines.push(why.clone());
                lines.push("Press any key.".into());
            }
        }
        lines
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, now: u64) {
        draw_wrapped(area, buf, area.y, self.lines(now));
    }
}

fn push_capped(typed: &mut String, c: char, max: usize) {
    if !c.is_control() && typed.len() + c.len_utf8() <= max {
        typed.push(c);
    }
}

#[cfg(test)]
#[path = "tests/pairing_view.rs"]
mod tests;
