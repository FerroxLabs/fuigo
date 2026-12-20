import {access, cancelLogin, checkCode, configured, confirmLogin, control, denied, onEnded, Refusal, sendCode, signedOut, signOut, state, watch} from "./auth.js";
import type {Access} from "./auth.js";
import {display, MAX_U64, object, requireThat, unb64} from "./bytes.js";
import {machinePeers, pageOrigin, relayURL, version} from "./config.js";
import {Link, paired} from "./link.js";
import {enablePush, forgetPush, pushRetired, registerPush, retirePush, retryPushCleanup} from "./push.js";
import {scan} from "./scan.js";
import {Sessions} from "./session.js";
import {lock, put} from "./store.js";
import {button, byId, node, status} from "./ui.js";
import {offer} from "./wire.js";

const signIn = byId<HTMLFormElement>("login"), verify = byId<HTMLFormElement>("verify");
const email = byId<HTMLInputElement>("email"), otp = byId<HTMLInputElement>("otp");
const action = (id: string, handler: () => void) => { byId<HTMLButtonElement>(id).onclick = handler; };
let session: Access | undefined, link: Link | undefined, generation = -1;
let attempt: {email: string; generation: number} | undefined;
let offerToStart: ReturnType<typeof offer> | undefined;
let camera: AbortController | undefined;
let authBusy = false;
let transition = 0;
onEnded(identity => denied(() => retirePush(link), () => link?.close(), identity));
const sessions = new Sessions(async (host, data) => link?.send(host, data), screen, (host, registration) => {
  // The lock's typing nests the promise; awaiting the boolean keeps the type checker exact.
  void pushRetired(link, host, registration).then(async off => {
    if (await off) status("Notifications are off: " + host.label + " signed in again. Tap Enable notifications.");
  }).catch(() => status("Could not clear notifications."));
});

function screen(tab: string) {
  for (const id of ["machines", "session", "devices"]) byId(id).hidden = id !== tab;
  if (tab !== "session") sessions.leave();
  if (tab !== "machines") camera?.abort();
  if (tab === "devices") void showPairings();
}

function resetAttempt() {
  attempt = undefined;
  signIn.reset();
  verify.reset();
  verify.hidden = true;
  signIn.hidden = Boolean(session);
}

async function changeLogin(token?: Access) {
  const change = ++transition;
  const saved = await state();
  if (change !== transition) return;
  if (token && generation === saved.generation && session?.session === token.session) return;
  generation = saved.generation;
  link?.close();
  link = undefined;
  session = token;
  offerToStart = undefined;
  camera?.abort();
  sessions.clear();
  if (token) sessions.restore(token.sub);
  else sessions.forget();
  for (const id of ["sessions", "paired"]) byId(id).replaceChildren();
  byId("signed-in").hidden = !token;
  resetAttempt();
  if (!token) {
    signIn.hidden = !configured();
    status(configured() ? "Sign in with your Murage member email." : "Member sign-in is unavailable in this build.");
    return;
  }
  status(token.token ? "Signed in" : "Reconnecting…");
  screen("machines");
  if (relayURL && (!token.token || (await paired(token.sub)).some(entry => !entry.blocked)) && change === transition) startLink();
}

function startLink() {
  if (link || !session) return;
  link = new Link(session, generation, {
    message: (host, message) => sessions.receive(host, message),
    loss: host => sessions.loss(host),
    status: message => {
      status(message);
      if (message === "Connected" && offerToStart) {
        const next = offerToStart;
        offerToStart = undefined;
        void link?.pair(next).catch(() => status("Pair again at the terminal"));
      }
    },
    code: code => { byId("pairing-code").textContent = code; },
    ready: host => {
      void link?.send(host, {op: "list"});
      void link?.send(host, {op: "presence", foreground: !document.hidden});
      if (link) void registerPush(link, host).catch(() => status("Could not register notifications."));
    },
    revoke: identity => {
      void denied(() => retirePush(link), () => link?.close(), identity)
        .then(() => changeLogin()).then(() => status("Session ended. Sign in again.")).catch(() => status("Could not clear the session."));
    },
    paired: () => { void showPairings(); },
    unpaired: () => { void lock(() => retirePush()).catch(() => status("Could not clear notifications.")); }
  });
  void link.connect();
}

async function pairLink(value: string) {
  if (!session) {
    status("Sign in, then scan a new offer.");
    return;
  }
  try {
    const next = offer(value, pageOrigin, relayURL);
    if (!link) {
      offerToStart = next;
      startLink();
    } else await link.pair(next);
  } catch { status("Pair again at the terminal"); }
}

async function showPairings() {
  const identity = session;
  const root = byId("paired");
  if (!identity) return;
  const records = await paired(identity.sub);
  if (session !== identity) return;
  root.replaceChildren();
  for (const machine of records) {
    const line = node("p", machine.label + (machine.blocked ? " · Pair again at the terminal" : ""));
    line.append(" ", button("Forget this machine", () => void lock(async () => {
      if ((await state()).generation !== generation || session !== identity) return;
      await put("machines:" + identity.sub, (await paired(identity.sub)).filter(entry => entry.id !== machine.id));
      try { await forgetPush(link, machine.id); }
      finally { link?.forget(machine.id); await showPairings(); }
    }).catch(() => status("Could not forget this machine."))));
    root.append(line);
  }
}

async function remoteControl(op: "sessions" | "remove" | "unpair-all" | "unpair-all-machines", data: Record<string, unknown> = {}) {
  const selected = session;
  if (!selected) return;
  try {
    const token = await access();
    // A named refusal: access() has already erased the login, so the sign-in form comes up at once.
    if (!token) {
      if (session === selected) await changeLogin();
      return;
    }
    requireThat(token.session === selected.session && (await state()).generation === generation && session === selected);
    const response = await control(op, data, token);
    if (session !== selected) return;
    if (op === "sessions") {
      const {sessions: rows} = object(response, "sessions");
      requireThat(Array.isArray(rows) && rows.length <= 16);
      const seen = new Set();
      const items = rows.map(row => {
        const {handle, label} = object(row, "handle label");
        unb64(handle, 32);
        requireThat(display(label) && !seen.has(handle));
        seen.add(handle);
        const item = node("p", label);
        item.append(" ", button("Remove session", () => {
          if (confirm("Remove Remote access for this session?")) void remoteControl("remove", {handle});
        }));
        return item;
      });
      byId("sessions").replaceChildren(...items);
    } else if (op === "unpair-all") {
      const {pairing_counter: counter} = object(response, "pairing_counter");
      requireThat(typeof counter === "string" && /^(0|[1-9]\d{0,19})$/.test(counter) && BigInt(counter) <= MAX_U64);
      await lock(async () => {
        if ((await state()).generation !== generation || session !== selected) return;
        await retirePush(link);
        await put("machines:" + selected.sub, (await paired(selected.sub)).map(entry => ({...entry, blocked: true})));
        link?.close();
        link = undefined;
        sessions.clear();
      });
      await showPairings();
      status("Pair again at the terminal");
    } else if (op === "unpair-all-machines") {
      // W-XPEER 2.4: only machine pairings end; this phone's pins, link, push and sessions stay as they are.
      const {peer_pairing_counter: counter} = object(response, "peer_pairing_counter");
      requireThat(typeof counter === "string" && /^(0|[1-9]\d{0,19})$/.test(counter) && BigInt(counter) <= MAX_U64);
      status("Machines unpaired. Pair each machine again at its terminal. Phones stay paired.");
    } else {
      status("Remote session removed.");
      await remoteControl("sessions");
    }
  } catch (error) {
    if (error instanceof Refusal && error.status === 409 && error.code === "block_list_full") status("The list of removed sessions is full. Use Unpair all phones.");
    else if (error instanceof Refusal && error.status === 409 && error.code === "counter_overflow") status((op === "unpair-all-machines" ? "Unpair all machines" : "Unpair all") + " has reached its counter limit and cannot run again.");
    else if (signedOut(error)) {
      await denied(() => retirePush(link), () => link?.close(), selected);
      await changeLogin();
    } else status(op === "unpair-all-machines" ? "Machines not reset. Try again later." : "The relay did not confirm the request. Refresh sessions before trying again.");
  }
}

function loginError(error: unknown) {
  if (error instanceof Refusal && error.code === "captcha_failed") {
    resetAttempt();
    status(error.message);
  } else status(error instanceof Error && (error instanceof Refusal ||
    ["The verified email does not match.", "The code could not be verified.", "Wait before requesting another code."].includes(error.message))
    ? error.message : "Could not complete sign-in. Check the code or try again.");
}

async function requestCode(resend: boolean) {
  if (authBusy) return;
  authBusy = true;
  try {
    if (!resend) attempt = {email: email.value.trim(), generation: (await state()).generation};
    const current = attempt;
    if (!current) return;
    await sendCode(current.email);
    if (attempt !== current) return;
    signIn.hidden = true;
    verify.hidden = false;
    status("If the address can receive a code, check your email.");
    otp.focus();
  } catch (error) { loginError(error); }
  finally { authBusy = false; }
}

signIn.onsubmit = event => { event.preventDefault(); void requestCode(false); };
verify.onsubmit = event => {
  event.preventDefault();
  if (authBusy || !attempt) return;
  const request = attempt;
  const code = otp.value;
  otp.value = "";
  authBusy = true;
  void checkCode(request.email, code, request.generation).then(async next => {
    if (attempt !== request || !confirm("Sign in as " + next.email + "?") || attempt !== request) {
      await cancelLogin(next);
      resetAttempt();
      status("Sign-in cancelled.");
      return;
    }
    const token = await confirmLogin(next, async () => { await retirePush(link); link?.close(); });
    await changeLogin(token);
  }).catch(loginError).finally(() => { authBusy = false; });
};

function logout(global: boolean) {
  resetAttempt();
  void signOut(global, () => retirePush(link), () => link?.close()).then(async message => {
    await changeLogin();
    status(message);
  }).catch(() => status("Could not clear the local session."));
}

action("resend", () => void requestCode(true));
action("cancel-login", resetAttempt);
action("cancel-code", resetAttempt);
for (const id of ["machines-nav", "back"]) action(id, () => screen("machines"));
action("devices-nav", () => screen("devices"));
action("list-sessions", () => void remoteControl("sessions"));
action("unpair", () => {
  if (confirm("Unpair every phone on every machine? Each phone will need terminal pairing again.")) void remoteControl("unpair-all");
});
byId("unpair-machines").hidden = !machinePeers;
action("unpair-machines", () => {
  if (confirm("Unpair every machine from every other machine? Each machine will need pairing again at its terminal. Phones stay paired.")) void remoteControl("unpair-all-machines");
});
action("signout", () => logout(false));
action("global-signout", () => { if (confirm("Sign out everywhere, including other Murage apps?")) logout(true); });
action("enable-push", () => {
  void enablePush(generation).then(async () => {
    if (link) await Promise.all(link.active().map(host => registerPush(link!, host)));
    status("Notifications enabled.");
  }).catch(() => status("Could not enable notifications. On iOS, open the app from the Home Screen."));
});
action("stop-scan", () => camera?.abort());
action("scan", () => {
  if (camera) return;
  const video = byId<HTMLVideoElement>("video");
  const controller = new AbortController();
  camera = controller;
  byId("stop-scan").hidden = video.hidden = false;
  void scan(video, controller.signal).then(result => { if (result) return pairLink(result); })
    .catch(() => status("Could not read the QR code. Try scanning a fresh offer."))
    .finally(() => { byId("stop-scan").hidden = video.hidden = true; camera = undefined; });
});

function fragment() {
  const hash = location.pathname === "/" && !location.search ? location.hash : "";
  if (location.hash) history.replaceState(null, "", "/");
  return hash;
}

async function start() {
  const incoming = fragment();
  if (window.top !== window.self || !pageOrigin || location.origin !== pageOrigin) return;
  document.querySelector("main")!.hidden = false;
  byId("build").textContent = version;
  if ("serviceWorker" in navigator) void navigator.serviceWorker.register("/sw.js", {type: "module"}).catch(() => undefined);
  void fetch("/bundle.sha256", {cache: "no-store", credentials: "omit", redirect: "error", referrerPolicy: "no-referrer"})
    .then(response => response.ok ? response.text() : "").then(value => {
      const hash = value.trim().split(/\s/)[0];
      if (/^[0-9a-f]{64}$/.test(hash)) byId("build").textContent = version + " · SHA-256 " + hash;
    }).catch(() => undefined);
  // A saved login that cannot renew right now (offline, 429, 5xx) is kept and shown as reconnecting, never as signed out.
  const resume = () => access().catch(async () => {
    const saved = await state();
    return saved.refresh && saved.sub && saved.session ? {sub: saved.sub, session: saved.session, expiry: 0, token: ""} : undefined;
  });
  watch(() => {
    void resume().then(changeLogin).catch(() => changeLogin()).catch(() => status("Phone storage unavailable."));
  });
  await changeLogin(configured() ? await resume() : undefined);
  if (incoming.startsWith("#pair=")) await pairLink(pageOrigin + "/" + incoming);
  else if (incoming.startsWith("#m=")) sessions.focus("/" + incoming);
  window.addEventListener("hashchange", () => {
    const hash = fragment();
    if (hash.startsWith("#pair=")) void pairLink(pageOrigin + "/" + hash);
    else if (hash.startsWith("#m=")) sessions.focus("/" + hash);
  });
  const heartbeat = () => {
    for (const host of link?.active() ?? []) void link?.send(host, {op: "presence", foreground: !document.hidden});
  };
  document.addEventListener("visibilitychange", () => {
    heartbeat();
    if (!document.hidden) void retryPushCleanup().catch(() => undefined);
    else camera?.abort();
  });
  setInterval(() => { sessions.sweep(); if (!document.hidden) heartbeat(); }, 20000);
  void retryPushCleanup().catch(() => undefined);
}
void start().catch(() => status("Phone storage unavailable."));
