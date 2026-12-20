import {base64, b64, object, pack, random, requireThat, unb64, utf8} from "./bytes.js";
import {deepLink} from "./deep-link.js";
import {pushAck} from "./push.js";
import type {Host, Message} from "./wire.js";
import {button, byId, node, status} from "./ui.js";

type Row = {session: string; repo: string; title: string; activity: string; connected: boolean; owner: boolean; host: Host};
const action = (id: string, call: () => void) => { byId<HTMLButtonElement>(id).onclick = call; };
// imagesLost: restored after a reload without its images, so it can never be sent again.
type Prompt = {machine: string; message: Message; endpoint: string; at: number; late?: HTMLElement; imagesLost?: boolean};
const string = (value: unknown): value is string => typeof value === "string";
export class Sessions {
  private endpoints = new Map<string, Row[]>();
  private selected?: Row;
  private before?: string;
  private older = false;
  private target?: {machine: string; session: string};
  private cards = new Map<string, HTMLElement>();
  private prompts = new Map<string, Prompt>();
  private sub = "";

  constructor(private send: (host: Host, message: Message) => Promise<boolean | void>, private open: (tab: string) => void,
    private retired: (host: Host, registration: string) => void = () => undefined) {
    action("older", () => {
      if (!this.selected || !this.before) return;
      this.older = true;
      this.command("peek", {before: this.before});
    });
    action("cancel-turn", () => this.command("cancel"));
    action("stop-turn", () => { if (confirm("Stop this session?")) this.command("stop"); });
    action("new-session", () => {
      if (this.selected?.connected) void this.send(this.selected.host, {op: "new", source_session: this.selected.session});
    });
    byId<HTMLFormElement>("composer").onsubmit = event => {
      event.preventDefault();
      void this.prompt().catch(() => status("Use PNG or JPEG images up to 5 MiB each and keep the message under 8 MiB."));
    };
  }

  // Unacknowledged prompts survive a reload in this tab only (sessionStorage) and come back as "Not delivered".
  // Images are never stored: such a prompt keeps its text and a mark, and is not offered for sending again.
  private save() {
    try {
      sessionStorage.setItem("fuigo-remote-prompts", JSON.stringify([...this.prompts].map(([id, p]) =>
        ({id, sub: this.sub, machine: p.machine, session: p.message.session, text: p.message.text, at: p.at,
          ...(p.message.images || p.imagesLost ? {imagesLost: true} : {})}))));
    } catch { /* Storage can be full or blocked; the prompt then stays in memory only. */ }
  }

  restore(sub: string) {
    this.sub = sub;
    try {
      const saved = JSON.parse(sessionStorage.getItem("fuigo-remote-prompts") ?? "[]");
      for (const p of saved) {
        if (p.sub !== sub || !string(p.id) || !string(p.machine) || !string(p.session) || !string(p.text) || typeof p.at !== "number" ||
          p.imagesLost !== undefined && p.imagesLost !== true) continue;
        unb64(p.id, 16);
        const prompt: Prompt = {machine: p.machine, endpoint: "", at: p.at, ...(p.imagesLost ? {imagesLost: true} : {}),
          message: {op: "prompt", session: p.session, text: p.text, client_msg_id: p.id}};
        this.prompts.set(p.id, prompt);
        this.undelivered(prompt);
      }
    } catch { /* An unreadable record is ignored. */ }
    this.save();
  }

  forget() {
    try { sessionStorage.removeItem("fuigo-remote-prompts"); } catch { /* Nothing stored. */ }
  }

  // Called now and then: a prompt nobody acknowledged for two minutes is shown as not delivered, whatever became of its session or computer.
  sweep() {
    for (const pending of this.prompts.values()) if (!pending.late && Date.now() - pending.at >= 120000) this.undelivered(pending);
  }

  focus(path: string) {
    try { this.target = deepLink(path); this.render(); } catch { this.target = undefined; }
  }

  leave() {
    this.command("unsubscribe");
    this.selected = undefined;
    this.cards.clear();
    this.clearComposer();
    byId("pending").replaceChildren();
    byId("transcript").replaceChildren();
  }

  clear() {
    this.leave();
    this.prompts.clear();
    byId("undelivered").replaceChildren();
    this.endpoints.clear();
    this.target = undefined;
    byId("rows").replaceChildren();
  }

  loss(host: Host) {
    const endpoint = b64(host.endpoint);
    this.endpoints.delete(endpoint);
    for (const prompt of this.prompts.values()) if (prompt.endpoint === endpoint) prompt.endpoint = "";
    if (this.selected && b64(this.selected.host.endpoint) === endpoint) {
      this.target = {machine: host.machine, session: this.selected.session};
      this.open("machines");
    }
    this.render();
  }

  private command(op: string, extra: Message = {}) {
    const row = this.selected;
    if (row && (row.connected || op === "peek")) void this.send(row.host, {op, session: row.session, ...extra});
  }

  private select(row: Row) {
    this.leave();
    this.selected = row;
    this.before = undefined;
    this.older = false;
    this.open("session");
    byId("session-title").textContent = row.title;
    byId("older").hidden = true;
    byId("composer").hidden = !row.connected;
    this.command("peek");
    this.command("subscribe");
  }

  private render() {
    const unique = new Map<string, Row>();
    for (const rows of this.endpoints.values()) for (const row of rows) {
      const current = unique.get(row.session);
      if (!current || row.owner && !current.owner || row.connected && !current.connected && row.owner === current.owner) {
        unique.set(row.session, row);
      }
    }
    const root = byId("rows");
    root.replaceChildren();
    const groups = new Map<string, Map<string, Row[]>>();
    for (const row of unique.values()) {
      if (!groups.has(row.host.machine)) groups.set(row.host.machine, new Map());
      const repos = groups.get(row.host.machine)!;
      if (!repos.has(row.repo)) repos.set(row.repo, []);
      repos.get(row.repo)!.push(row);
    }
    for (const repos of groups.values()) {
      const first = repos.values().next().value as Row[];
      root.append(node("h2", first[0].host.label));
      for (const [repo, rows] of repos) {
        root.append(node("h3", repo));
        rows.sort((a, b) => Number(b.activity === "NeedsInput") - Number(a.activity === "NeedsInput"));
        for (const row of rows) root.append(button(row.title + " · " + row.activity + (row.connected ? "" : " · View only"), () => this.select(row)));
      }
    }
    if (this.target) {
      const row = unique.get(this.target.session);
      if (row?.host.machine === this.target.machine) {
        this.target = undefined;
        this.select(row);
      }
    }
  }

  private clearComposer() { byId<HTMLFormElement>("composer").reset(); }

  private async prompt() {
    const row = this.selected;
    if (!row?.connected || this.prompts.size >= 256) return;
    const value = byId<HTMLTextAreaElement>("prompt").value;
    if (/^\//.test(value.trim()) || value.trim() === "exit") {
      status("Slash commands run in the terminal");
      return;
    }
    const images = [];
    let total = 0;
    for (const file of byId<HTMLInputElement>("images").files ?? []) {
      requireThat(["image/png", "image/jpeg"].includes(file.type) && file.size <= 5 * 1024 * 1024);
      total += file.size;
      requireThat(total <= 6 * 1024 * 1024);
      images.push({mime: file.type, data: base64(new Uint8Array(await file.arrayBuffer()))});
    }
    if (this.selected !== row || !value.trim() && !images.length) return;
    const id = b64(random(16));
    const message = {op: "prompt", session: row.session, text: value, ...(images.length ? {images} : {}), client_msg_id: id};
    requireThat(pack(message).length <= 8388608);
    this.prompts.set(id, {machine: row.host.machine, message, endpoint: b64(row.host.endpoint), at: Date.now()});
    this.save();
    this.clearComposer();
    await this.send(row.host, message);
  }

  // A prompt restored after a reload (or whose computer went away) has no endpoint: its own machine's answer still counts.
  private answered(id: string, host: Host) {
    const pending = this.prompts.get(id);
    if (!pending || pending.endpoint !== b64(host.endpoint) && !(pending.endpoint === "" && pending.machine === host.machine)) return;
    pending.late?.remove();
    this.prompts.delete(id);
    this.save();
  }

  // An unacknowledged prompt older than two minutes is never sent again by itself.
  private undelivered(pending: Prompt) {
    const line = node("p", "Not delivered: " + String(pending.message.text).slice(0, 80));
    pending.late = line;
    byId("undelivered").append(line);
    if (pending.imagesLost) {
      line.append(" ", node("span", "Its image is gone after the reload. Write the message again with the image."));
      return;
    }
    line.append(" ", button("Send again", () => {
      const row = [...this.endpoints.values()].flat().find(row => row.host.machine === pending.machine && row.owner && row.connected &&
        row.session === pending.message.session);
      if (!row) { status("That session is not available on a connected computer."); return; }
      void this.send(row.host, pending.message).then(accepted => {
        if (!accepted) { status("Not sent. Try again."); return; }
        line.remove();
        pending.late = undefined;
        pending.at = Date.now();
        pending.endpoint = b64(row.host.endpoint);
        this.save();
      });
    }));
  }

  receive(host: Host, message: Message) {
    try {
      if (message.op === "rows") {
        const {rows} = object(message, "op rows");
        requireThat(Array.isArray(rows));
        const values = rows.map(value => {
          const r = object(value, "session repo title activity connected owner");
          requireThat(string(r.session) && string(r.repo) && string(r.title) && string(r.activity) &&
            typeof r.connected === "boolean" && typeof r.owner === "boolean");
          return {...r, host} as Row;
        });
        this.endpoints.set(b64(host.endpoint), values);
        for (const pending of this.prompts.values()) {
          if (pending.machine === host.machine && pending.endpoint !== b64(host.endpoint) && !pending.late &&
            !this.endpoints.has(pending.endpoint) && values.some(row => row.owner && row.connected && row.session === pending.message.session)) {
            if (Date.now() - pending.at < 120000) {
              pending.endpoint = b64(host.endpoint);
              void this.send(host, pending.message);
            } else this.undelivered(pending);
          }
          // Its session is no longer listed where it was sent.
          else if (!pending.late && pending.endpoint === b64(host.endpoint) && !values.some(row => row.session === pending.message.session)) {
            this.undelivered(pending);
          }
        }
        this.render();
      } else if (message.op === "ack") {
        const ack = object(message, "op", "client_msg_id registration_id action");
        if (typeof ack.client_msg_id === "string" && Object.keys(ack).length === 2) {
          unb64(ack.client_msg_id, 16);
          this.answered(ack.client_msg_id, host);
        } else if (ack.action === "push_register" && typeof ack.registration_id === "string" && Object.keys(ack).length === 3) {
          unb64(ack.registration_id, 16);
          void pushAck(host, ack.registration_id).catch(() => status("Could not save notification state."));
        } else if (ack.action === "push_unregister" && typeof ack.registration_id === "string" && Object.keys(ack).length === 3) {
          unb64(ack.registration_id, 16);
          this.retired(host, ack.registration_id);
        }
      } else if (message.op === "err") {
        const error = object(message, "op code", "client_msg_id");
        if (string(error.client_msg_id)) this.answered(error.client_msg_id, host);
        if (string(error.code) && ["unsupported", "invalid", "denied", "stale", "too_large", "slash"].includes(error.code)) {
          status(error.code === "slash" ? "Slash commands run in the terminal" : "Fuigo refused the request (" + error.code + ").");
        }
      } else if (!["transcript", "update", "resync", "pending", "resolved"].includes(String(message.op))) {
        void this.send(host, {op: "err", code: "unsupported"});
      } else if (this.selected && this.selected.session === message.session && b64(this.selected.host.endpoint) === b64(host.endpoint)) {
        this.sessionMessage(message);
      }
    } catch { if (message.op !== "err") void this.send(host, {op: "err", code: "invalid"}); }
  }

  private sessionMessage(message: Message) {
    const transcript = byId("transcript");
    switch (message.op) {
      case "transcript": {
        const {items, before} = object(message, "op session items", "before");
        requireThat(Array.isArray(items) && items.length <= 40 && (before === undefined || string(before)));
        const paragraphs = items.map(value => {
          const item = object(value, "role text");
          requireThat(string(item.role) && string(item.text) && utf8.encode(item.text).length <= 4096);
          return node("p", item.role + " · " + item.text);
        });
        if (this.older) transcript.prepend(...paragraphs);
        else transcript.replaceChildren(...paragraphs);
        this.older = false;
        this.before = before;
        byId("older").hidden = !before;
        break;
      }
      case "update": {
        const {kind, text, status} = object(message, "op session kind text", "status");
        requireThat(string(kind) && ["text", "tool", "plan", "activity"].includes(kind) && string(text) &&
          (status === undefined || string(status)));
        transcript.append(node("p", status ? text + " · " + status : text));
        while (transcript.childElementCount > 160) transcript.firstElementChild?.remove();
        break;
      }
      case "resync":
        object(message, "op session");
        this.older = false;
        this.command("peek");
        break;
      case "pending": this.card(message); break;
      case "resolved": {
        const {tool_call_id: id} = object(message, "op session tool_call_id");
        requireThat(string(id));
        this.cards.get(id)?.remove();
        this.cards.delete(id);
        break;
      }
    }
  }

  private card(message: Message) {
    const card = object(message, "op session tool_call_id kind title detail diff truncated options digest");
    const {tool_call_id: id, title, detail, diff, kind, options, truncated, digest} = card;
    requireThat(string(id) && string(title) && string(detail) && string(diff) && utf8.encode(diff).length <= 262144 &&
      string(kind) && ["permission", "question", "plan", "terminal"].includes(kind) && Array.isArray(options) &&
      typeof truncated === "boolean");
    unb64(digest, 32);
    this.cards.get(id)?.remove();
    const article = node("article");
    article.append(node("h3", title), node("pre", [detail, diff].filter(Boolean).join("\n")));
    const answer = (choice: Message) => {
      if (this.cards.get(id) !== article || article.dataset.answered) return;
      article.dataset.answered = "true";
      article.querySelectorAll("button,input").forEach(element => element.setAttribute("disabled", ""));
      this.command("answer", {tool_call_id: id, digest, choice});
    };
    for (const value of options) {
      const option = object(value, "id kind label");
      requireThat(string(option.id) && string(option.kind) && string(option.label));
      if (kind === "question" && option.kind === "text" && option.id === "text") {
        const input = node("input"), label = node("label", option.label);
        label.append(input);
        article.append(label, button("Answer", () => answer({text: input.value})));
      } else if (kind === "question" && option.kind === "option" ||
        kind === "permission" && !["enable-always-approve", "allow-always-command", "allow-always-mcp"].includes(option.id) &&
          (option.kind === "reject_once" || option.kind === "allow_once" && !truncated) ||
        kind === "plan" && option.id === option.kind && (option.kind === "reject" || option.kind === "approve" && !truncated)) {
        article.append(button(option.label, () => answer({id: option.id})));
      }
    }
    if (truncated || kind === "terminal") article.append(node("p", "Answer in the terminal"));
    this.cards.set(id, article);
    byId("pending").append(article);
  }
}
