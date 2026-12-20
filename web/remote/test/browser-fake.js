import {authOrigin, issuer, audience, relayURL} from "/config.js";
import {b64, pack, sha, unb64, utf8} from "/bytes.js";

const realFetch = window.fetch.bind(window);
const subject = "00000000-0000-4000-8000-000000000001";
const sid = "00000000-0000-4000-8000-000000000002";
const email = "fixture@example.invalid";
const requestLog = [];
const sessions = [];
let rotated = 0, relayMode = "", network = location.pathname !== "/offline", refuse = false;
const key = await crypto.subtle.generateKey({name: "ECDSA", namedCurve: "P-256"}, true, ["sign", "verify"]);
const jwk = {...await crypto.subtle.exportKey("jwk", key.publicKey), alg: "ES256", use: "sig", kid: "local"};
const mkJwt = async () => {
  const now = Math.floor(Date.now() / 1000);
  const bytes = b64(pack({alg:"ES256",kid:"local"})) + "." + b64(pack({
    iss:issuer,aud:audience,sub:subject,session_id:sid,role:"authenticated",iat:now,exp:now+150,
    app_metadata:{email_verified:true},is_anonymous:false,jti:String(rotated)
  }));
  const signature = new Uint8Array(await crypto.subtle.sign({name:"ECDSA",hash:"SHA-256"}, key.privateKey, utf8.encode(bytes)));
  return bytes + "." + b64(signature);
};
const response = (data, status = 200) => new Response(data === null ? null : JSON.stringify(data), {status});
const equal = (condition, name = "fixture") => { if (!condition) throw Error(name); };

window.fetch = async (input, init) => {
  const url = new URL(input, location.origin);
  equal(!url.hash && !url.searchParams.has("access_token"));
  if (url.origin === location.origin && ["/bundle.sha256", "/fake/start", "/fake/frame"].includes(url.pathname)) {
    if (url.pathname === "/bundle.sha256") equal(input === "/bundle.sha256" && !init.headers);
    return realFetch(input, init);
  }
  if (!network) throw new TypeError("Failed to fetch");
  equal(init.credentials === "omit" && init.redirect === "error" && init.referrerPolicy === "no-referrer");
  const data = init.body && JSON.parse(init.body);
  const auth = init.headers.get("Authorization");
  const operation = url.pathname + url.search;
  requestLog.push(operation);
  if (url.origin === authOrigin) {
    equal(init.headers.has("apikey"));
    switch (operation) {
      case "/auth/v1/otp":
        equal(!auth && data.email === email && data.create_user === false);
        return response(null, 204);
      case "/auth/v1/verify":
        equal(!auth && data.email === email && data.type === "email");
        if (data.token !== "123456") return response({error_code:"otp_expired"}, 403);
        return response({access_token:await mkJwt(),refresh_token:"fixture-" + rotated});
      case "/auth/v1/.well-known/jwks.json":
        equal(!auth);
        return response({keys:[jwk]});
      case "/auth/v1/user":
        equal(auth && init.method === "GET");
        return response({id:subject,email,is_anonymous:false});
      case "/auth/v1/token?grant_type=refresh_token":
        if (location.pathname === "/refused" || refuse) return response({error_code:"refresh_token_already_used"}, 400);
        equal(!auth && data.refresh_token === "fixture-" + rotated);
        return response({access_token:await mkJwt(),refresh_token:"fixture-" + ++rotated});
      case "/auth/v1/logout?scope=local":
        equal(auth && !Object.keys(data).length);
        return response(null, 204);
    }
  }
  if (url.origin === relayURL.replace("wss:", "https:").split("/v1")[0]) {
    equal(auth && !init.headers.has("apikey"));
    if (relayMode === "unnamed") return response({}, 401);
    if (operation === "/v1/remote/sessions") return response({sessions});
    if (operation === "/v1/remote/remove") return relayMode === "full" ? response({error:"block_list_full"}, 409) : response(null, 204);
    if (operation === "/v1/remote/unpair-all") return relayMode === "overflow" ? response({error:"counter_overflow"}, 409) : response({pairing_counter:"1"});
    if (operation === "/v1/remote/unpair-all-machines") {
      equal(!url.search && Object.keys(data).length === 0 && init.body === "{}", "machine reset body");
      // A relay without the route refuses the CORS preflight: the page sees a failed fetch.
      if (relayMode === "old") throw new TypeError("Failed to fetch");
      return relayMode === "overflow" ? response({error:"counter_overflow"}, 409) :
        relayMode === "garbled" ? response({pairing_counter:"1"}) : response({peer_pairing_counter:"2"});
    }
    if (operation === "/v1/remote/logout") return response(null, 204);
    if (operation === "/v1/remote/renew") return response(null, 204);
  }
  throw Error("Unexpected request");
};

let opened = 0;
const buffers = new WeakMap();
class RelaySocket extends EventTarget {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  readyState = 0;
  protocol = "fuigo-remote.v1";
  constructor(url, protocols) {
    super();
    equal(url === relayURL && protocols[0] === this.protocol && protocols[1].startsWith("bearer.") && protocols.length === 2);
    opened++;
    buffers.set(this, Promise.resolve());
    setTimeout(() => {
      if (this.readyState !== 0) return;
      this.readyState = 1;
      this.onopen?.();
      this.dispatch("/fake/start");
    }, 0);
  }
  dispatch(path, data) {
    const next = buffers.get(this).then(async () => {
      if (this.readyState !== 1) return;
      const response = await realFetch(path, data ? {method:"POST",body:data} : {});
      const reply = await response.json();
      if (reply.close) this.close(reply.close);
      else for (const chunk of reply) this.onmessage?.({data:unb64(chunk).buffer});
    }).catch(() => this.close(4000));
    buffers.set(this, next);
  }
  send(data) {
    if (data === "ping") this.onmessage?.({data:"pong"});
    else this.dispatch("/fake/frame", data);
  }
  close(code = 1000) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({code});
  }
}
window.WebSocket = RelaySocket;
const confirmations = [];
let confirmAnswer = true;
window.confirm = message => { confirmations.push(message); return confirmAnswer; };
const {deepLink} = await import("/deep-link.js");
const {get, put, remove} = await import("/store.js");
const {access} = await import("/auth.js");
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
async function wait(condition, check) {
  for (let i = 0; i < 160; i++) {
    if (condition()) return;
    await pause(40);
  }
  throw Error(check);
}
const el = id => document.getElementById(id);
let stage = "start";
if (location.pathname === "/offline") {
  try {
    stage = "offline start";
    await put("login", {generation: 1, sub: subject, session: sid, refresh: "fixture-0"});
    await import("/app.js");
    await wait(() => !el("signed-in").hidden && el("status").textContent.startsWith("Reconnecting"), "saved login shown while offline");
    equal(el("login").hidden && (await get("login")).refresh === "fixture-0", "the sign-in form stays away and the token stays");
    stage = "back online";
    network = true;
    await wait(() => el("status").textContent === "Connected", "reconnect with the same token");
    equal((await get("login")).refresh === "fixture-1" && opened === 1, "renewed once");
    document.documentElement.dataset.result = "pass";
  } catch {
    await realFetch("/fake/fail/" + encodeURIComponent(stage));
    document.documentElement.dataset.result = "fail";
  }
} else if (location.pathname === "/refused") {
  try {
    stage = "refused start";
    await put("login", {generation: 1, sub: subject, session: sid, refresh: "fixture-0"});
    await put("push", {sub: subject, session: sid, generation: 1, registration_id: "AAAAAAAAAAAAAAAAAAAAAA", machines: []});
    await import("/app.js");
    await wait(() => !el("login").hidden && el("signed-in").hidden, "sign-in form after a named refusal");
    const login = await get("login");
    equal(!login.refresh && !login.sub && !(await get("push")), "login and push registration erased");
    document.documentElement.dataset.result = "pass";
  } catch {
    await realFetch("/fake/fail/" + encodeURIComponent(stage));
    document.documentElement.dataset.result = "fail";
  }
} else if (location.pathname === "/refresh") {
  try {
    stage = "refresh start";
    await put("login", {generation: 1, sub: subject, session: sid, refresh: "fixture-0"});
    await import("/app.js");
    await wait(() => !el("signed-in").hidden && el("status").textContent === "Signed in", "signed in");
    stage = "refused on Refresh sessions";
    // The access token is near its end, so Refresh sessions renews it and sign-in refuses by name.
    refuse = true;
    const now = Date.now;
    Date.now = () => now() + 120000;
    el("devices-nav").click();
    el("list-sessions").click();
    await wait(() => !el("login").hidden && el("signed-in").hidden, "sign-in form at once after a refusal on Refresh sessions");
    equal(!(await get("login")).sub, "login erased");
    document.documentElement.dataset.result = "pass";
  } catch {
    await realFetch("/fake/fail/" + encodeURIComponent(stage));
    document.documentElement.dataset.result = "fail";
  }
} else try {
  const pairing = await realFetch("/fake/offer").then(value => value.json());
  location.hash = "pair=" + pairing.offer;
  await import("/app.js");
  await wait(() => !el("login").hidden && !document.querySelector("main").hidden, "shell");
  equal(!location.hash && !opened && !requestLog.length, "fragment");
  stage = "otp";
  el("email").value = email;
  el("login").requestSubmit();
  await wait(() => !el("verify").hidden, "code prompt");
  equal(el("verify").textContent.includes("Type the code, do not tap the link."), "instruction");
  el("otp").value = "111111";
  el("verify").requestSubmit();
  await wait(() => el("status").textContent.includes("expired"), "expired");
  el("otp").value = "123456";
  el("verify").requestSubmit();
  await wait(() => !el("signed-in").hidden, "signed-in");
  equal(confirmations.length === 1 && confirmations[0].includes(email), "verified email confirmation");
  equal(!opened && requestLog.every(path => path.startsWith("/auth/")), "sign-in bearer");
  stage = "rotate";
  const fresh = await access(true);
  equal(fresh?.sub === subject && rotated === 1, "rotation");
  equal(!(await get("login")).token, "persisted access");
  stage = "pair";
  const probe = await crypto.subtle.generateKey("X25519", false, ["deriveBits"]);
  let nativeKeyStore = false;
  try {
    await put("fixture-probe", probe.privateKey);
    nativeKeyStore = (await get("fixture-probe")) instanceof CryptoKey;
    await remove("fixture-probe");
  } catch { /* The unmodified browser must refuse pairing when keys cannot be stored. */ }
  location.hash = "pair=" + pairing.offer;
  if (!nativeKeyStore) {
    await wait(() => el("status").textContent === "This browser cannot retain a non-extractable device key.", "unsupported device store");
    equal(!(await get("machines:" + subject)) && !el("pairing-code").textContent, "pairing fails before confirmation");
    const putKey = IDBObjectStore.prototype.put, getKey = IDBObjectStore.prototype.get;
    const slot = "key:" + subject;
    let opaqueKey;
    IDBObjectStore.prototype.put = function(value, id) {
      if (id !== slot) return putKey.call(this, value, id);
      equal(value.privateKey instanceof CryptoKey && !value.privateKey.extractable, "non-extractable fixture key");
      opaqueKey = value;
      return putKey.call(this, {fixtureKey: true}, id);
    };
    IDBObjectStore.prototype.get = function(id) {
      const request = getKey.call(this, id);
      if (id === slot) request.addEventListener("success", () => {
        if (request.result?.fixtureKey) Object.defineProperty(request, "result", {value:opaqueKey});
      });
      return request;
    };
    location.hash = "pair=" + pairing.offer;
  }
  await wait(() => opened === 1 && el("rows").textContent.includes("NeedsInput"), "paired rows");
  equal(!location.hash, "paired fragment");
  const stored = await get("machines:" + subject);
  equal(stored.length === 1 && stored[0].id === pairing.machine, "pair persisted");
  stage = "device key storage";
  const savedPair = await get("key:" + subject);
  equal(Boolean(savedPair?.privateKey && !savedPair.privateKey.extractable && savedPair.publicKey), "device key persisted");
  const path = "/#m=" + pairing.machine + "&s=s";
  equal(deepLink(path).url === location.origin + path, "open link");
  el("rows").querySelector("button").click();
  await wait(() => !el("session").hidden && el("transcript").textContent.includes("<script>"), "transcript");
  equal(!el("transcript").querySelector("script") && !window.injected, "text rendering");
  stage = "renew";
  await access(true);
  await wait(() => requestLog.includes("/v1/remote/renew"), "renew with a replacement token");
  stage = "recovery admission";
  el("prompt").value = "x".repeat(61441);
  el("composer").requestSubmit();
  await wait(() => opened >= 2, "fresh admission");
  stage = "recovery KK";
  await wait(() => !el("session").hidden && el("transcript").textContent.includes("<script>"), "fresh KK");
  stage = "recovery delivery";
  for (let i=0;i<80;i++) {
    const {connections, delivery} = await realFetch("/fake/summary").then(response => response.json());
    if (connections === 2 && delivery === 1) break;
    await pause(40);
    equal(i < 79, "single prompt delivery");
  }
  stage = "relay answers";
  el("devices-nav").click();
  relayMode = "unnamed";
  el("list-sessions").click();
  await wait(() => el("status").textContent.includes("did not confirm the request. Refresh sessions before trying again."), "unnamed 401 keeps the generic text");
  equal(Boolean((await get("login")).sub) && !el("signed-in").hidden, "an unnamed 401 keeps the login");
  relayMode = "";
  sessions.push({handle: b64(new Uint8Array(32)), label: "Other phone"});
  el("list-sessions").click();
  await wait(() => el("sessions").querySelector("button"), "session row");
  relayMode = "full";
  el("sessions").querySelector("button").click();
  await wait(() => el("status").textContent.includes("Unpair all"), "full block list");
  relayMode = "overflow";
  el("unpair").click();
  await wait(() => el("status").textContent.includes("counter limit"), "counter overflow");
  relayMode = "";
  stage = "machine recovery";
  // W-XPEER 2.4: Unpair all machines leaves this phone's pins, link, push and sessions alone.
  const phoneMachines = JSON.stringify(await get("machines:" + subject));
  const sockets = opened, asked = confirmations.length;
  equal(!el("unpair-machines").hidden, "machine control shown when the build turns machines on");
  confirmAnswer = false;
  el("unpair-machines").click();
  await pause(200);
  equal(!requestLog.includes("/v1/remote/unpair-all-machines"), "declined confirmation sends nothing");
  confirmAnswer = true;
  el("unpair-machines").click();
  await wait(() => el("status").textContent.includes("Phones stay paired"), "machine reset done");
  equal(confirmations.length === asked + 2 && /every machine/.test(confirmations.at(-1)) &&
    /Phones stay paired/.test(confirmations.at(-1)), "confirmation names the devices that pair again");
  equal(requestLog.filter(path => path === "/v1/remote/unpair-all-machines").length === 1, "one request, no retry");
  equal(JSON.stringify(await get("machines:" + subject)) === phoneMachines && opened === sockets, "phone pairing untouched");
  stage = "unpair all machines on a relay without it";
  relayMode = "old";
  el("unpair-machines").click();
  await wait(() => el("status").textContent === "Machines not reset. Try again later.", "an old relay is not success");
  equal(JSON.stringify(await get("machines:" + subject)) === phoneMachines && opened === sockets, "old relay leaves the phone alone");
  el("status").textContent = "";
  stage = "machine reset with a wrong answer";
  relayMode = "garbled";
  el("unpair-machines").click();
  await wait(() => el("status").textContent === "Machines not reset. Try again later.", "a wrong answer is not success");
  relayMode = "overflow";
  el("unpair-machines").click();
  await wait(() => el("status").textContent.includes("Unpair all machines has reached"), "machine counter overflow");
  equal(requestLog.filter(path => path === "/v1/remote/unpair-all-machines").length === 4, "no automatic retry");
  relayMode = "";
  stage = "signout";
  el("signout").click();
  await wait(() => el("status").textContent === "Signed out.", "logout");
  equal(el("signed-in").hidden && !(await get("login")).sub, "logout storage");
  const delivered = await realFetch("/fake/summary").then(response => response.json());
  equal(delivered.connections === 2 && delivered.delivery === 1, "prompt delivered exactly once");
  document.documentElement.dataset.result = "pass";
} catch {
  const savedKey = await get("key:" + subject);
  const savedMachines = await get("machines:" + subject);
  const state = [opened, Number(el("session").hidden), el("rows").querySelectorAll("button").length,
    Number(el("status").textContent === "Connected"), Number(Boolean(savedKey?.privateKey)),
    savedMachines?.length ?? 0, Number(Boolean(savedMachines?.[0]?.blocked))].join("/");
  await realFetch("/fake/fail/" + encodeURIComponent(stage) + "/" + state);
  document.documentElement.dataset.result = "fail";
}
