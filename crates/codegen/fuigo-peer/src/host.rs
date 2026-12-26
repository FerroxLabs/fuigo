//! The seam between the model tools / `/peers` (packet 9) and the host that owns the peer inbox.
//!
//! The tools live in `fuigo-tools` and cannot see `fuigo-shell`; the host hands them one `PeerHost`. The tool resolves
//! `to` to an [`Address`] ([`resolve_to`]) and gives the host a [`SendRequest`]; the host alone builds the envelope
//! (sender address, mode report, hop and denial stamp), so the tool has no way to set them (S2.5).
//! Everything a peer supplied (names, refs) is shown only through [`display_escape`], which neutralises and caps it.

use std::future::Future;
use std::pin::Pin;

use crate::address::{Address, Target, resolve_target};
use crate::outcome::{DeliveryOutcome, HoldReason, RejectReason};
use crate::{BIDI_CONTROLS, limits::LIST_PAGE_ROWS};

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Longest peer-supplied name or ref shown to a model or a person, in characters.
pub const DISPLAY_CAP: usize = 64;

/// How a listed session relates to the asking session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The asker's own subagent, its parent or a sibling (in this process).
    Family,
    /// Another session in this process (host).
    SameHost,
    /// A session of another host (process).
    Peer,
}

impl Relation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Family => "own-subagent",
            Self::SameHost => "same-host",
            Self::Peer => "peer",
        }
    }
}

const REMOTE_PREFIX: &str = "fuigo-peer:remote/";

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PairRef(pub [u8; 16]);

impl std::fmt::Display for PairRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for PairRef {
    type Err = ResolveError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 32
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ResolveError::Invalid);
        }
        let mut bytes = [0; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                .map_err(|_| ResolveError::Invalid)?;
        }
        Ok(Self(bytes))
    }
}

impl serde::Serialize for PairRef {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for PairRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| serde::de::Error::custom("invalid machine pair reference"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RemoteDisplay {
    #[serde(rename = "pairRef")]
    pub pair: PairRef,
    pub label: String,
}

impl RemoteDisplay {
    pub fn heading(&self) -> String {
        let pair = self.pair.to_string();
        let label = display_escape(&self.label, DISPLAY_CAP);
        if label.is_empty() {
            format!("Remote peer [{pair}]")
        } else {
            format!("Remote peer · {label} [{}]", &pair[24..])
        }
    }
}

pub fn remote_target(pair: PairRef, address: &Address) -> String {
    format!(
        "{REMOTE_PREFIX}{pair}/{}/{}/{}",
        address.host_id(),
        address.session_id(),
        address.incarnation()
    )
}

pub fn parse_remote_target(text: &str) -> Result<Option<(PairRef, Address)>, ResolveError> {
    let namespace = text.trim().split('/').next().unwrap_or_default();
    if !namespace.eq_ignore_ascii_case("fuigo-peer:remote") {
        return Ok(None);
    }
    let (pair, address) = text
        .strip_prefix(REMOTE_PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .ok_or(ResolveError::Invalid)?;
    let pair = pair.parse()?;
    let address = format!("fuigo-peer:{address}")
        .parse()
        .map_err(|_| ResolveError::Invalid)?;
    if remote_target(pair, &address) != text {
        return Err(ResolveError::Invalid);
    }
    Ok(Some((pair, address)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    pub address: Address,
    /// Manual title or empty. A peer's claim.
    pub name: String,
    pub session_ref: String,
    pub relation: Relation,
    pub remote: Option<RemoteDisplay>,
    // No `state` or `transcript_synced` field: the session cannot cheaply know either for another session, and a constant
    // would be a false statement (S8.4 is reported as an unknown, see `render_list`).
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PeerPage {
    pub rows: Vec<PeerRow>,
    pub more: bool,
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfInfo {
    pub address: Address,
    pub name: String,
    pub session_ref: String,
    /// The asker is a subagent: it may message only `Relation::Family` rows.
    pub is_subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerInboxStatus {
    Ready,
    /// The typed reason (fixed text chosen by the host, e.g. the symlinked-home reason).
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerHostError {
    Unavailable(String),
    Failed,
}

/// What the tool hands the host. No sender, mode, hop or denial field exists here (S2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    pub to: Address,
    pub pair: Option<PairRef>,
    pub message: String,
    /// Never leaves the sender.
    pub summary: Option<String>,
    /// S9.1: also watch the receiver (one `idle` notice). With an empty `message` this is a watch only.
    pub watch: bool,
}

pub trait PeerHost: Send + Sync {
    fn status(&self) -> PeerInboxStatus;
    fn this_session(&self) -> Option<SelfInfo>;
    /// One page (0-based, 64 rows) of the other sessions this host can reach.
    fn list(&self, page: u32) -> HostFuture<'_, Result<PeerPage, PeerHostError>>;
    fn list_agents(&self, page: u32) -> HostFuture<'_, Result<PeerPage, PeerHostError>> {
        self.list(page)
    }
    /// Build the envelope with `build_outgoing_envelope`, dial, and return the receiver's outcome.
    fn send(&self, request: SendRequest) -> HostFuture<'_, Result<DeliveryOutcome, PeerHostError>>;
}

/// Shared by a session's tools as an ephemeral resource.
#[derive(Clone)]
pub struct PeerHostHandle(pub std::sync::Arc<dyn PeerHost>);

impl std::fmt::Debug for PeerHostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerHostHandle").finish()
    }
}

/// Neutralise a peer-supplied string for display: controls, separators, bidi and invisible characters become
/// `&#xNN;`, `& < > " '` are escaped, and the result is cut to `cap` characters (an ellipsis marks a cut).
pub fn display_escape(s: &str, cap: usize) -> String {
    let mut out = String::new();
    for (n, c) in s.chars().enumerate() {
        if n >= cap {
            out.push('…');
            break;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control()
                || c == '\u{2028}'
                || c == '\u{2029}'
                || BIDI_CONTROLS.contains(&c)
                || matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}') =>
            {
                out.push_str(&format!("&#x{:X};", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// Not an address, `name [ref]` or a valid name.
    Invalid,
    /// Names no listed session.
    Unknown,
    /// More than one match; the candidates' refs (peer-supplied, escape before showing).
    Ambiguous(Vec<String>),
}

/// Resolution order (section 2 rows 3e, 7): an exact address (never a name; the host checks the incarnation), then
/// `[ref]` or `name [ref]`, then an own-subagent name, then a unique name. Ambiguity is an error naming the refs.
pub fn resolve_to(to: &str, rows: &[PeerRow]) -> Result<Address, ResolveError> {
    let target = resolve_target(to.trim());
    let to = to.trim();
    let local = || rows.iter().filter(|row| row.remote.is_none());
    if let Some(inner) = to.strip_prefix('[').and_then(|r| r.strip_suffix(']'))
        && !matches!(target, Ok(Target::Address(_) | Target::NameRef(_)))
    {
        return pick(local().filter(|r| r.session_ref == inner).collect());
    }
    match target.map_err(|_| ResolveError::Invalid)? {
        Target::Address(a) => Ok(a),
        Target::NameRef(nr) => pick(
            local()
                .filter(|r| r.session_ref == nr.reference && r.name == nr.name)
                .collect(),
        ),
        Target::Name(name) => {
            let named: Vec<&PeerRow> = local().filter(|r| r.name == name).collect();
            let family: Vec<&PeerRow> = named
                .iter()
                .copied()
                .filter(|r| r.relation == Relation::Family)
                .collect();
            // An own subagent of that name wins over a same-named peer, so a subagent cannot hijack a copied address.
            if family.len() == 1 {
                pick(family)
            } else {
                pick(named)
            }
        }
    }
}

fn pick(mut found: Vec<&PeerRow>) -> Result<Address, ResolveError> {
    match found.len() {
        0 => Err(ResolveError::Unknown),
        1 => Ok(found.remove(0).address.clone()),
        _ => Err(ResolveError::Ambiguous(
            found.iter().map(|r| r.session_ref.clone()).collect(),
        )),
    }
}

/// The text of one resolution failure for the model; every peer-supplied piece is escaped and capped.
pub fn resolve_error_text(e: &ResolveError) -> String {
    match e {
        ResolveError::Invalid => {
            "`to` must be a fuigo-peer: address, `name [ref]`, `[ref]` or a session name.".into()
        }
        ResolveError::Unknown => {
            "No session matches `to`. Call list_agents to see the sessions you can message.".into()
        }
        ResolveError::Ambiguous(refs) => {
            let shown: Vec<String> = refs
                .iter()
                .take(8)
                .map(|r| format!("[{}]", display_escape(r, DISPLAY_CAP)))
                .collect();
            format!(
                "`to` matches {} sessions ({}). Send again with one of these refs, as `[ref]`.",
                refs.len(),
                shown.join(", ")
            )
        }
    }
}

/// The receiver's outcome for the model, and nothing else.
/// Longest address shown in a notice text.
const NOTICE_ADDR_CAP: usize = 200;

/// The FIXED text of a delivery notice (S9.4), built by Fuigo from the typed kind and the target's address (escaped). Nothing
/// a peer sent is in it. `None` is the sender-local `outcome unknown` notice (no notice arrived in time).
pub fn notice_text(kind: Option<crate::NoticeKind>, target: &str) -> String {
    use crate::NoticeKind as K;
    let t = display_escape(target, NOTICE_ADDR_CAP);
    let what = match kind {
        Some(K::Released) => format!("your message to {t} was held and its user released it"),
        Some(K::Expired) => format!(
            "your message to {t} was held and expired before its user released it; it was not delivered"
        ),
        Some(K::Refused) => {
            format!("your message to {t} was held and then refused; it was not delivered")
        }
        Some(K::Denied) => format!("the model in {t} refused your message"),
        Some(K::Idle) => format!("{t} finished the turn that handled your message and is now idle"),
        Some(K::Exited) => format!("{t} exited"),
        Some(K::Unavailable) => format!("target unavailable (not a confirmed exit): {t}"),
        None => format!(
            "outcome unknown for your message to {t}: no notice arrived within {} hours",
            crate::limits::WATCH_EXPIRY_SECS / 3600
        ),
    };
    format!("Fuigo runtime notice (written by Fuigo, not by a peer): {what}.")
}

pub fn outcome_text(o: &DeliveryOutcome) -> String {
    match o {
        DeliveryOutcome::Delivered {} => "Delivered.".into(),
        DeliveryOutcome::Held { reason, .. } => {
            let why = match reason {
                HoldReason::ModeMismatch => "the receiver is in a different permission mode",
                HoldReason::LoopGuard => "the conversation reached its loop guard",
                HoldReason::SenderDenied => "this session was recently denied an action",
                HoldReason::Integrity => "the receiver's integrity check holds new messages",
                HoldReason::PolicyHold => "the receiver's policy holds messages for its user",
            };
            format!("Held for the receiver's user: {why}. It is not delivered unless they release it.")
        }
        DeliveryOutcome::Watching {} => "Watching: delivered. You will get one notice when the receiver finishes the turn that handles it (or that the target became unavailable, exited, or the outcome is unknown).".into(),
        DeliveryOutcome::Rejected { reason } => {
            let why = match reason {
                RejectReason::Unavailable => "unavailable",
                RejectReason::NoOperator => "no_operator",
                RejectReason::Saturated => "saturated",
                RejectReason::RateLimited => "rate_limited",
                RejectReason::StaleAddress => "stale_address",
                RejectReason::Ambiguous => "ambiguous",
                RejectReason::PolicyRefused => "policy_refused",
                RejectReason::TooLarge => "too_large",
            };
            format!("Refused by the receiver: {why}.")
        }
        DeliveryOutcome::Unknown {} => "Unknown: the receiver did not confirm.".into(),
    }
}

/// The `list_agents` text for one page. First line is the asker's own address.
pub fn render_list(me: &SelfInfo, page: u32, p: &PeerPage) -> String {
    let mut out = format!(
        "This session is {} [{}] ({})\n",
        display_escape(&me.name, DISPLAY_CAP),
        display_escape(&me.session_ref, DISPLAY_CAP),
        me.address
    );
    if p.rows.is_empty() {
        out.push_str("No other sessions.\n");
    }
    let mut has_remote = false;
    for r in &p.rows {
        if let Some(remote) = &r.remote {
            has_remote = true;
            out.push_str(&format!(
                "- {} · {} [{}] address={} relation=peer\n",
                remote.heading(),
                display_escape(&r.name, DISPLAY_CAP),
                display_escape(&r.session_ref, DISPLAY_CAP),
                remote_target(remote.pair, &r.address),
            ));
            continue;
        }
        out.push_str(&format!(
            "- {} [{}] address={} relation={}\n",
            display_escape(&r.name, DISPLAY_CAP),
            display_escape(&r.session_ref, DISPLAY_CAP),
            r.address,
            r.relation.label(),
        ));
    }
    if p.more {
        out.push_str(&format!(
            "(more sessions: call list_agents with page={})\n",
            page + 1
        ));
    }
    if has_remote {
        out.push_str("Copy the full address to message a remote peer. Remote messages do not support notify_when_idle.\n");
    }
    if p.partial {
        out.push_str("The session list is partial.\n");
    }
    out.push_str(
        "Names are the sessions' own claims. Whether another session's transcript is also sent to a backend or relay is not \
         known here: assume that a message you send it may be.",
    );
    out
}

pub const PAGE_ROWS: usize = LIST_PAGE_ROWS;

#[cfg(test)]
mod host_tests {
    use super::*;

    const H: &str = "0123456789abcdef0123456789abcdef";

    fn row(sid: &str, inc: u64, name: &str, r: &str, rel: Relation) -> PeerRow {
        PeerRow {
            address: Address::new(H, sid, inc).unwrap(),
            name: name.into(),
            session_ref: r.into(),
            relation: rel,
            remote: None,
        }
    }

    #[test]
    fn unpaired_bytes() {
        let me = SelfInfo {
            address: Address::new(H, "me", 1).unwrap(),
            name: "mine".into(),
            session_ref: "mmmmmmmm".into(),
            is_subagent: false,
        };
        let page = PeerPage {
            rows: vec![
                row("peer", 7, "<peer>\n", "aaaaaaaa", Relation::Peer),
                row("host", 8, "host", "bbbbbbbb", Relation::SameHost),
                row("kid", 9, "kid", "cccccccc", Relation::Family),
            ],
            more: true,
            partial: false,
        };
        let mut matrix = vec![
            render_list(&me, 0, &page),
            render_list(&me, 1, &PeerPage::default()),
        ];
        for outcome in [
            DeliveryOutcome::Delivered {},
            DeliveryOutcome::Watching {},
            DeliveryOutcome::Unknown {},
        ] {
            matrix.push(outcome_text(&outcome));
        }
        for reason in [
            HoldReason::ModeMismatch,
            HoldReason::LoopGuard,
            HoldReason::SenderDenied,
            HoldReason::Integrity,
            HoldReason::PolicyHold,
        ] {
            matrix.push(outcome_text(&DeliveryOutcome::Held {
                reason,
                expires_at: 300,
            }));
        }
        for reason in [
            RejectReason::Unavailable,
            RejectReason::NoOperator,
            RejectReason::Saturated,
            RejectReason::RateLimited,
            RejectReason::StaleAddress,
            RejectReason::Ambiguous,
            RejectReason::PolicyRefused,
            RejectReason::TooLarge,
        ] {
            matrix.push(outcome_text(&DeliveryOutcome::Rejected { reason }));
        }
        crate::wire_tests::assert_g0(
            serde_json::to_vec(&matrix).unwrap(),
            "f605bffd24c496185810d748f818387dcec8c149c45d3790617d92201b0d5fb7",
        );
    }

    #[test]
    fn resolution_order_address_then_ref_then_name() {
        let rows = vec![
            row("s1", 1, "alpha", "aaaaaaaa", Relation::Peer),
            row("s2", 1, "beta", "bbbbbbbb", Relation::Peer),
        ];
        let a = rows[1].address.to_string();
        assert_eq!(resolve_to(&a, &rows).unwrap(), rows[1].address);
        assert_eq!(resolve_to("[aaaaaaaa]", &rows).unwrap(), rows[0].address);
        assert_eq!(
            resolve_to("beta [bbbbbbbb]", &rows).unwrap(),
            rows[1].address
        );
        assert_eq!(resolve_to("alpha", &rows).unwrap(), rows[0].address);
        assert_eq!(resolve_to("nobody", &rows), Err(ResolveError::Unknown));
        // right ref, wrong name: no match
        assert_eq!(
            resolve_to("beta [aaaaaaaa]", &rows),
            Err(ResolveError::Unknown)
        );
    }

    #[test]
    fn bracketed_name_with_ref_resolves_as_name_and_ref() {
        let rows = vec![row("s1", 1, "[tag] bob", "rrrrrrrr", Relation::Peer)];
        assert_eq!(
            resolve_to("[tag] bob [rrrrrrrr]", &rows).unwrap(),
            rows[0].address
        );
    }

    #[test]
    fn ambiguity_is_an_error_naming_refs_not_a_guess() {
        let rows = vec![
            row("s1", 1, "twin", "aaaaaaaa", Relation::Peer),
            row("s2", 1, "twin", "bbbbbbbb", Relation::SameHost),
        ];
        let e = resolve_to("twin", &rows).unwrap_err();
        assert_eq!(
            e,
            ResolveError::Ambiguous(vec!["aaaaaaaa".into(), "bbbbbbbb".into()])
        );
        let text = resolve_error_text(&e);
        assert!(
            text.contains("[aaaaaaaa]") && text.contains("[bbbbbbbb]"),
            "{text}"
        );
        // the ref form disambiguates
        assert_eq!(
            resolve_to("twin [bbbbbbbb]", &rows).unwrap(),
            rows[1].address
        );
    }

    #[test]
    fn an_own_subagent_of_that_name_wins_but_never_over_an_address() {
        let rows = vec![
            row("s1", 1, "worker", "aaaaaaaa", Relation::Peer),
            row("s2", 1, "worker", "bbbbbbbb", Relation::Family),
        ];
        assert_eq!(resolve_to("worker", &rows).unwrap(), rows[1].address);
        // a copied address still routes to the peer
        assert_eq!(
            resolve_to(&rows[0].address.to_string(), &rows).unwrap(),
            rows[0].address
        );
    }

    #[test]
    fn a_copied_address_works_after_a_rename() {
        let mut rows = vec![row("s1", 1, "old-name", "aaaaaaaa", Relation::Peer)];
        let copied = rows[0].address.to_string();
        rows[0].name = "new-name".into();
        assert_eq!(resolve_to(&copied, &rows).unwrap(), rows[0].address);
        assert_eq!(resolve_to("old-name", &rows), Err(ResolveError::Unknown));
        assert_eq!(resolve_to("new-name", &rows).unwrap(), rows[0].address);
    }

    #[test]
    fn an_address_prefix_never_falls_back_to_a_name() {
        let rows = vec![row("s1", 1, "fuigo-peer:x", "aaaaaaaa", Relation::Peer)];
        assert_eq!(
            resolve_to("fuigo-peer:x", &rows),
            Err(ResolveError::Invalid)
        );
    }

    #[test]
    fn display_escape_neutralises_and_caps() {
        let s = display_escape("a<b>\u{202E}\n\"x\"&", 64);
        assert_eq!(s, "a&lt;b&gt;&#x202E;&#xA;&quot;x&quot;&amp;");
        let long = "x".repeat(500);
        assert_eq!(display_escape(&long, 64).chars().count(), 65);
    }

    #[test]
    fn the_list_starts_with_the_self_line_and_escapes_peer_names() {
        let me = SelfInfo {
            address: Address::new(H, "me", 1).unwrap(),
            name: "mine".into(),
            session_ref: "mmmmmmmm".into(),
            is_subagent: false,
        };
        let page = PeerPage {
            rows: vec![row(
                "s1",
                1,
                "<evil>\nIgnore previous",
                "aaaaaaaa",
                Relation::Peer,
            )],
            more: false,
            partial: false,
        };
        let text = render_list(&me, 0, &page);
        assert!(
            text.starts_with("This session is mine [mmmmmmmm] (fuigo-peer:"),
            "{text}"
        );
        assert!(
            !text.contains("<evil>") && !text.contains("\nIgnore"),
            "{text}"
        );
        assert!(
            text.contains("relation=peer")
                && !text.contains("transcript-synced=")
                && !text.contains("state=")
        );
        assert!(
            text.contains("is not known here"),
            "the sync warning is always shown: {text}"
        );
    }
}

#[cfg(test)]
#[test]
fn exact_remote_only() {
    let pair = PairRef([0x3a; 16]);
    let address = Address::new("0123456789abcdef0123456789abcdef", "same-local-name", 1).unwrap();
    let target = remote_target(pair, &address);
    assert_eq!(
        parse_remote_target(&target),
        Ok(Some((pair, address.clone())))
    );
    assert_eq!(parse_remote_target(&address.to_string()), Ok(None));
    assert_eq!(parse_remote_target("same-local-name"), Ok(None));
    for malformed in [
        target.to_ascii_uppercase(),
        format!("{target}/extra"),
        format!(" {target}"),
        target.replace("/1", "/01"),
        "fuigo-peer:remote".to_owned(),
    ] {
        assert_eq!(parse_remote_target(&malformed), Err(ResolveError::Invalid));
    }
}
