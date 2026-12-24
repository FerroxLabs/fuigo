# Remote Control from a Phone

> **Not available in this release.** Phone remote control is not available in this release. It is built but not switched on yet, and it arrives in a later release once its service is live. The commands and settings below do not work yet.

Remote control lets a phone signed in to your Murage account follow the sessions of this computer, answer a single
permission request, send a prompt and start or stop a turn while you are away from the keyboard. It is off by
default. If you never turn it on, Fuigo makes no connection, writes no file and shows nothing new apart from the
`/remote` command in the command list. Builds without a configured Murage service have no `/remote` command at all,
so a skill named `remote`, `rc` or `remote-control` keeps that name there.

Everything between the phone and this computer is end-to-end encrypted. The relay in between sees only which devices
of your account are online; it never sees a prompt, a transcript line or a key.

---

## Before you start

1. Turn the feature on in your user `$FUIGO_HOME/config.toml`:

   ```toml
   [features]
   remote_control = true
   ```

   A requirements policy of your organization can keep it off. Builds without a configured Murage service have no
   `/remote` command, and `fuigo remote login` says "Murage Remote sign-in is unavailable in this build."

2. Sign in once in a terminal: `fuigo remote login`, then type the code from the email.

The `[remote]` settings (`auto_connect`, `machine_label`, `device_ttl_days`, push options) are listed in the
[Configuration Reference](26-config-reference.md#phone-remote-control).

---

## Pair a phone

Run `/remote` (or `/rc` or `/remote-control`) in the pager. With no phone paired yet it opens the pairing screen:

1. Scan the QR code with the phone, or open the link shown under it on the phone. The phone must be signed in to the
   same Murage account. The offer expires after two minutes; the screen shows the time left.
2. The phone shows six digits. Type them in the pager and press Enter. Only a matching code pairs the phone; three
   wrong codes end the offer.
3. Esc closes the screen and cancels the offer at any time. If you press Esc while a code you already typed is being
   checked and it was right, the phone is paired all the same and a notice says so.

While the pairing screen is open it takes every key, so nothing you type reaches the prompt. Pairing needs the full
screen: in the minimal view, run `/fullscreen` first. A sandbox that makes the pairing directory read-only refuses
`/remote pair` with a message before any code is shown.

---

## The `/remote` command

| Command | What it does |
|---|---|
| `/remote` | Status: Murage sign-in, paired devices, and the connection of this process. Starts pairing when no phone is paired. |
| `/remote pair` | Pair another phone. |
| `/remote devices` | Paired phones of this computer, and which are connected now. |
| `/remote revoke <id>` | Unpair one phone (`all` for every phone). Its connection ends at once. |
| `/remote off` | No remote control for this process until `/remote on`. Other Fuigo processes are not affected. |
| `/remote on` | Allow it again for this process. |

While a phone is connected to this process, the footer shows `rc`.

When `auto_connect` is on (the default), a pager with a paired phone connects at start. Without a paired phone it
connects only while the pairing screen is open.

---

## What the phone can do

- List the sessions of this computer and read the last part of a session's transcript (other processes' sessions
  are view-only).
- Follow a session of this process live: its replies, its activity and its pending requests.
- Send a prompt to a session of this process, with images. It is queued exactly like a prompt you type. Slash
  commands, `!` shell lines and the exit word are refused; the same message sent twice runs once.
- Answer the front permission request **once**: allow once or reject once. The phone sees the full request first; a
  request that changed or is no longer the front one is not answered.
- Answer a question the agent asks, stop or cancel a turn, and start a new session from an existing one.

The phone can never grant a standing permission, turn on always-approve, change a permission mode, or reach files,
terminals, MCP servers, plugins or settings. Plan approval stays in the terminal: while a plan waits for your review,
the phone can neither answer it nor stop or cancel that turn.

A phone has one connection to this process at a time: when it connects again, its earlier connection ends. If the
link to Murage Remote is too slow for what this process sends, the connection with the most waiting messages ends,
and that phone connects again.

---

## Notifications on the phone

Turn on notifications in Murage Remote on the phone (on an iPhone, add the page to the Home Screen first). From then
on this computer notifies the phone when:

- a session asks for an approval, a plan review or MCP input, or asks a question;
- a usage limit pauses a session;
- with `push = "needs_input_and_done"` (the default), a turn that ran 2 minutes or longer ends.

Nothing is sent while you have typed in this terminal in the last minute, or while Murage Remote is open on that
phone. A request still waiting when that ends is sent within 5 seconds. Each request is notified once, and the
notification goes away when the request is answered. The phone does not have to be connected: a notification for a
request that came in while this computer was offline goes out once it is back online.

Notifications go from this computer straight to the phone's push service (Apple, Google, Mozilla or Microsoft),
encrypted so that only the phone can read them; Murage is not on that path. A notification carries the kind of
request and a link to the session and, with `push_preview = true` (the default), the machine label and the session
title, which is generated from the conversation. It never carries a prompt, a command, a diff or transcript text. Set
`push_preview = false` to leave out the label and title, or `push = "off"` to send none.

---

## Turning it off and unpairing

- `/remote off` stops it for this process; `features.remote_control = false` stops it everywhere.
- `fuigo remote logout` signs this computer out: connections end and no phone is answered.
- `/remote revoke <id>` (or **Unpair all phones** in Murage Remote) removes a phone: from the next message on it gets
  nothing, in this process and in every other one.
