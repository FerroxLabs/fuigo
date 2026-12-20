import assert from "node:assert/strict";
import {after, before, test} from "node:test";
import {pathToFileURL} from "node:url";
import {generateKeyPairSync, sign} from "node:crypto";

const root = pathToFileURL(process.env.REMOTE_TEST_SITE + "/");
const pins = await import(new URL("config.js", root));
const members = {
  a: "00000000-0000-4000-8000-000000000001",
  b: "00000000-0000-4000-8000-000000000002",
  s: "00000000-0000-4000-8000-000000000003",
  t: "00000000-0000-4000-8000-000000000004",
};
const {publicKey, privateKey} = generateKeyPairSync("ec", {namedCurve: "prime256v1"});
const key = {...publicKey.export({format:"jwk"}), kid:"fixture", alg:"ES256", use:"sig"};
const base = object => Buffer.from(JSON.stringify(object)).toString("base64url");
const now = () => Math.floor(Date.now() / 1000);
const claims = (sub = members.a, sid = members.s) => ({
  iss:pins.issuer, aud:pins.audience, role:"authenticated", sub, session_id:sid,
  iat:now(), exp:now()+120, app_metadata:{email_verified:true}, is_anonymous:false
});
function token(fields = claims(), header = {alg:"ES256", kid:"fixture"}, signing = privateKey) {
  const data = base(header) + "." + base(fields);
  return data + "." + sign("sha256", Buffer.from(data), {key:signing, dsaEncoding:"ieee-p1363"}).toString("base64url");
}

const records = new Map(), requests = [], refresh = new Map(), parent = new Map();
let lock = Promise.resolve(), serial = 0, mode = "", nextFields, nextHeader, nextKey, priorLogin, failSave = false;
const emailA = "test-a@example.invalid", emailB = "test-b@example.invalid";
const clock = Date.now;
const epoch = clock();
let elapsed = 0;
Date.now = () => epoch + elapsed;
Object.defineProperty(globalThis, "location", {value: {origin:pins.pageOrigin}});
Object.defineProperty(navigator, "locks", {value: {request:(_, task) => {
  const result = lock.then(task);
  lock = result.catch(() => undefined);
  return result;
}}});
globalThis.BroadcastChannel = class extends EventTarget { postMessage() {} };
globalThis.indexedDB = {
  open() {
    const request = {};
    queueMicrotask(() => {
      request.result = {transaction() {
        const finish = result => { queueMicrotask(() => tx.oncomplete()); return {result}; };
        const tx = {objectStore:() => ({
          get:key => finish(structuredClone(records.get(key))),
          put:(value, key) => {
            if (failSave && key === "login") { queueMicrotask(() => tx.onabort()); return {}; }
            records.set(key, structuredClone(value));
            return finish(key);
          },
          delete:key => { records.delete(key); return finish(undefined); }
        })};
        return tx;
      }};
      request.onsuccess();
    });
    return request;
  }
};

const answer = (value, status = 200) => Response.json(value, {status});
const captcha = () => answer({error_code:"captcha_failed"}, 400);
function response(email, fields = claims(email === emailB ? members.b : members.a, email === emailB ? members.t : members.s)) {
  const serialNumber = String(++serial);
  refresh.set(serialNumber, {email, fields});
  return answer({access_token: token(nextFields ?? fields, nextHeader, nextKey), refresh_token: serialNumber});
}
globalThis.fetch = async (input, init) => {
  const url = new URL(input);
  const data = init.body && JSON.parse(init.body);
  const path = url.pathname + url.search;
  requests.push([url.origin, path, init.method, Boolean(init.headers.get("Authorization")), Object.keys(data ?? {})]);
  assert.ok(init.credentials === "omit" && init.cache === "no-store" && init.redirect === "error" && init.referrerPolicy === "no-referrer");
  if (mode === "offline") throw Error("offline");
  if (url.origin === pins.authOrigin) {
    assert.ok(init.headers.has("apikey"));
    switch (path) {
      case "/auth/v1/otp":
        assert.ok(init.method === "POST" && data.create_user === false && !init.headers.has("Authorization"));
        return mode === "captcha" ? captcha() : mode === "throttled" ? answer({error_code:"over_email_send_rate_limit"}, 429) :
          data.email.endsWith("example.invalid") ? new Response(null, {status:204}) : answer({error_code:"user_not_found"}, 422);
      case "/auth/v1/verify":
        assert.ok(init.method === "POST" && data.type === "email" && !init.headers.has("Authorization"));
        if (mode === "captcha") return captcha();
        if (mode === "wrong") return answer({error_code:"bad_otp"}, 400);
        if (mode === "expired" || mode === "spent") return answer({error_code:"otp_expired"}, 403);
        return response(data.email);
      case "/auth/v1/user": {
        assert.ok(init.method === "GET" && !data);
        if (mode === "revoked") return answer({error_code:"session_not_found"}, 401);
        if (mode === "user-503") return answer({}, 503);
        if (mode === "banned") return answer({error_code:"user_banned"}, 403);
        if (mode === "revoked403") return answer({error_code:"session_not_found"}, 403);
        const jwt = init.headers.get("Authorization");
        const fields = JSON.parse(Buffer.from(jwt.split(".")[1], "base64url"));
        return answer({id:mode === "id-mismatch" ? members.t : fields.sub, email:mode === "email-mismatch" || fields.sub === members.b ? emailB : emailA, is_anonymous: false});
      }
      case "/auth/v1/.well-known/jwks.json":
        assert.ok(init.method === "GET" && !init.headers.has("Authorization"));
        if (mode === "keys-503") return answer({}, 503);
        return answer({keys:mode === "no-keys" ? [] : mode === "duplicate-key" ? [key,key] : [key]});
      case "/auth/v1/token?grant_type=refresh_token": {
        assert.ok(init.method === "POST" && !init.headers.has("Authorization") && Object.keys(data).length === 1);
        if (mode === "token-timeout") throw new DOMException("aborted", "AbortError");
        if (mode === "token-429") return answer({error_code:"over_request_rate_limit"}, 429);
        if (mode === "token-503") return answer({}, 503);
        if (mode === "token-garbage") return new Response("<html>", {status:200});
        if (mode === "token-unknown-400") return answer({error_code:"validation_failed"}, 400);
        if (mode === "token-used") return answer({error_code:"refresh_token_already_used"}, 400);
        if (mode === "token-session-gone") return answer({code:"session_not_found"}, 403);
        const rotating = refresh.get(data.refresh_token);
        if (!rotating) {
          // R-409: the previous token is answered with the current one when the client lost the answer.
          const next = parent.get(data.refresh_token), live = next && refresh.get(next);
          if (!live) return answer({error_code:"refresh_token_not_found"}, 400);
          return answer({access_token: token({...live.fields, iat:now(), exp:now()+120}), refresh_token: next});
        }
        refresh.delete(data.refresh_token);
        const rotated = response(rotating.email, {...rotating.fields, iat:now(), exp:now()+120});
        parent.set(data.refresh_token, String(serial));
        if (mode === "lost-rotation") throw Error("lost response");
        return rotated;
      }
      case "/auth/v1/logout?scope=local":
      case "/auth/v1/logout?scope=global":
        assert.ok(init.method === "POST" && init.headers.has("Authorization") && !Object.keys(data).length);
        return new Response(null, {status:204});
    }
  }
  if (url.origin === pins.relayURL.replace("wss:", "https:").split("/v1")[0]) {
    assert.ok(init.method === "POST" && init.headers.has("Authorization") && !init.headers.has("apikey"));
    if (mode === "relay-down") throw new TypeError("relay unreachable");
    if (mode === "relay-name") return answer({code:"session_not_found"}, 403);
    if (mode === "relay-numeric") return answer({code:403}, 403);
    if (mode === "relay-unnamed") return answer({}, 401);
    if (path === "/v1/remote/sessions") return answer({sessions:[]});
    if (path === "/v1/remote/unpair-all") return answer({pairing_counter:"1"});
    if (path === "/v1/remote/unpair-all-machines") return answer({peer_pairing_counter:"1"});
    return new Response(null, {status:204});
  }
  throw Error("Unexpected destination or operation");
};
const auth = await import(new URL("auth.js", root));
const advance = (ms = 61000) => { elapsed += ms; };
const clear = () => { mode = ""; nextFields = nextHeader = nextKey = undefined; };
const verify = email => auth.checkCode(email, "123456", records.get("login")?.generation ?? 0);
const reject = async action => assert.ok(await action.then(() => false, () => true));
const fresh = () => { mode = ""; advance(); };
before(() => assert.ok(pins.authOrigin && pins.relayURL));
after(() => { Date.now = clock; });

test("typed member request and resend use neutral replies and fixed destinations", async () => {
  await auth.sendCode(emailA);
  await reject(auth.sendCode(emailA));
  advance();
  await auth.sendCode("unknown@example.test");
  assert.ok(requests.every(([origin, path, method, bearer]) =>
    origin === pins.authOrigin && path === "/auth/v1/otp" && method === "POST" && !bearer));
  assert.equal(requests.length, 2);
});

test("wrong, expired and used codes, captcha on request, resend and verify, throttling", async () => {
  for (const reason of ["wrong","expired","spent","captcha"]) {
    mode = reason;
    if (reason === "captcha") await assert.rejects(verify(emailA), /requires CAPTCHA/);
    else await reject(verify(emailA));
  }
  for (const reason of ["captcha","captcha","throttled"]) {
    advance();
    mode = reason;
    await assert.rejects(auth.sendCode(emailA), reason === "captcha" ? /requires CAPTCHA/ : /Wait/);
  }
  clear();
});

test("cancel, mismatch, live-user denial and confirmation preserve previous login", async () => {
  let retired = 0;
  const retire = async () => { retired++; };
  const initial = await verify(emailA);
  assert.equal(records.has("login"), false);
  await auth.confirmLogin(initial, retire);
  priorLogin = structuredClone(records.get("login"));
  assert.equal(retired, 0);
  assert.ok(!JSON.stringify(priorLogin).includes(initial.token), "access token persisted");
  const other = await verify(emailB);
  await auth.cancelLogin(other);
  for (const cause of ["email-mismatch", "id-mismatch", "revoked"]) {
    mode = cause;
    await reject(verify(emailA));
  }
  clear();
  assert.ok(JSON.stringify(records.get("login")) === JSON.stringify(priorLogin), "previous login changed");
  assert.equal(requests.some(([origin]) => origin !== pins.authOrigin), false);
});

test("ES256 signature and exact Murage claims, revoked user, and JWKS cache", async () => {
  const before = requests.filter(([, path]) => path.endsWith("jwks.json")).length;
  for (const changes of [
    {iss:pins.issuer + "/"}, {aud:[pins.audience]}, {aud:"other"}, {role:"anon"},
    {app_metadata:{}}, {app_metadata:{email_verified:false}}, {app_metadata:{email_verified:"true"}},
    {app_metadata:{}, email_verified:true}, {is_anonymous:true}, {sub:"no"}, {session_id:undefined},
    {exp:now()}, {exp:String(now()+3600)}, {iat:now()+31}, {nbf:now()+31}
  ]) {
    nextFields = {...claims(), ...changes};
    await reject(verify(emailA));
  }
  nextFields = undefined;
  for (const alg of ["HS256","RS256","none"]) {
    nextHeader = {alg, kid:"fixture"};
    await reject(verify(emailA));
  }
  nextHeader = undefined;
  nextKey = generateKeyPairSync("ec", {namedCurve:"prime256v1"}).privateKey;
  await reject(verify(emailA));
  clear();
  await auth.cancelLogin(await verify(emailA));
  assert.equal(requests.filter(([, path]) => path.endsWith("jwks.json")).length, before);
  advance(301000);
  mode = "no-keys";
  await reject(verify(emailA));
  advance(31000);
  mode = "duplicate-key";
  await reject(verify(emailA));
  fresh();
  advance(301000);
});

test("renew and controls serialize operations without attaching credentials on rejection", async () => {
  const access = await auth.access();
  assert.ok(access);
  for (const args of [
    ["renew", {}], ["renew", {endpoint:"AB"}], ["renew", {endpoint:"AAAAAAAAAAA"}], ["renew", {endpoint:"AQAAAAAAAAA", more:0}],
    ["remove", {endpoint:"AAAAAAAAAAA"}], ["remove", {handle:"other"}], ["sessions", {x:1}],
    ["sessions?token=x", {}], ["logout-all", {scope:"local"}],
    ["unpair-all-machines", {x:1}], ["unpair-all-machines", {peer_pairing_counter:"2"}], ["unpair-machines", {}],
    ["unpair-all-machines?x=1", {}], ["unpair-all-machines/", {}], ["UNPAIR-ALL-MACHINES", {}], ["unpair-all%2Dmachines", {}]
  ]) {
    const before = requests.length;
    assert.throws(() => auth.control(...args, access));
    assert.equal(requests.length, before);
  }
  await auth.control("renew", {endpoint:"AQAAAAAAAAA"}, access);
  await auth.control("sessions", {}, access);
  await auth.control("remove", {handle:Buffer.alloc(32).toString("base64url")}, access);
  await auth.control("unpair-all", {}, access);
  // W-XPEER 2.4: the sixth bearer control is one query-free POST of `{}` to the relay, nothing to Members Auth.
  const before = requests.length;
  assert.deepEqual(await auth.control("unpair-all-machines", {}, access), {peer_pairing_counter:"1"});
  const relay = pins.relayURL.replace("wss:", "https:").split("/v1")[0];
  assert.deepEqual(requests.slice(before), [[relay, "/v1/remote/unpair-all-machines", "POST", true, []]]);
  // An old relay refuses the preflight, so fetch fails like an outage: one request, rejected, no retry.
  mode = "relay-down";
  await assert.rejects(auth.control("unpair-all-machines", {}, access));
  clear();
  assert.equal(requests.length, before + 2);
});

test("single rotation, independent accounts, uncertain consumption and sign-out", async () => {
  advance();
  const before = requests.length;
  const [a, b] = await Promise.all([auth.access(), auth.access()]);
  assert.ok(a && a.token === b?.token);
  assert.equal(requests.slice(before).filter(([, path]) => path.includes("grant_type")).length, 1);
  const attempt = await verify(emailB);
  await auth.confirmLogin(attempt, async () => {});
  assert.equal((await auth.access()).sub, members.b);
  advance();
  mode = "lost-rotation";
  await reject(auth.access());
  clear();
  assert.ok(records.get("login").refresh && !records.get("login").pending, "the saved token stays until a new one is saved");
  const retry = requests.length;
  assert.equal((await auth.access()).sub, members.b);
  assert.equal(requests.slice(retry).filter(([, path]) => path.includes("grant_type")).length, 1);
  mode = "offline";
  assert.match(await auth.signOut(false, async () => {}, () => {}), /Server sign-out unconfirmed/);
  clear();
  assert.ok(!records.get("login").sub);
  const count = requests.length;
  const clean = records.get("login");
  records.set("login", {...clean, sub:"corrupt", session:members.s, refresh:"fixture"});
  await reject(auth.access());
  assert.equal(requests.length, count);
  records.set("login", clean);
  const valid = await verify(emailA);
  await auth.confirmLogin(valid, async () => {});
  advance(121000);
  assert.equal(await auth.signOut(true, async () => {}, () => {}), "Signed out.");
  assert.equal(requests.at(-1)[1], "/v1/remote/logout-all");
});

test("shared phone retires A's cached push, refuses stale clicks and waits for unsubscribe before B", async () => {
  const {put} = await import(new URL("store.js", root));
  const {retirePush, retryPushCleanup} = await import(new URL("push.js", root));
  await auth.confirmLogin(await verify(emailA), async () => {});
  const first = await auth.state();
  const idA = Buffer.alloc(16, 1).toString("base64url"), idB = Buffer.alloc(16, 2).toString("base64url");
  const machine = "AAAAAAAAAAAAAAAAAAAAAA", path = "/#m=" + machine + "&s=session";
  const displayed = [], clicked = [], neutral = [];
  let subscribed = true, canUnsubscribe = false;
  const subscription = {async unsubscribe() {
    subscribed = !canUnsubscribe;
    return canUnsubscribe;
  }};
  const registration = {
    pushManager:{async getSubscription() { return subscribed ? subscription : null; }},
    async showNotification(title, options) {
      (options?.body === undefined ? neutral : displayed).push({title, ...options, closed:false, close() { this.closed = true; }});
    },
    async getNotifications({tag} = {}) { return displayed.filter(event => !event.closed && (!tag || event.tag === tag)); }
  };
  Object.defineProperty(navigator, "serviceWorker", {value: {async getRegistration() { return registration; }}});
  globalThis.self = Object.assign(new EventTarget(), {
    location:{origin:pins.pageOrigin}, registration,
    clients:{async matchAll() { return []; }, async openWindow(url) { clicked.push(url); }}
  });
  await import(new URL("sw.js", root));
  const fire = async (type, options) => {
    let promised;
    const event = Object.assign(new Event(type), options, {waitUntil(task) { promised = task; }});
    self.dispatchEvent(event);
    await promised;
  };
  const publish = (registration_id, link, title) => fire("push", {
    data:{arrayBuffer:() => new TextEncoder().encode(JSON.stringify({registration_id, link, kind:"ApprovalRequired", title})).buffer}
  });
  await put("machines:" + first.sub, [{id:machine}]);
  await put("push", {sub:first.sub, session:first.session, generation:first.generation, registration_id:idA, machines:[]});
  await publish(idA, path, "A preview");
  assert.equal(displayed.length, 1);
  await publish(idA, "https://outside.invalid/#m=AAAAAAAAAAAAAAAAAAAAAA&s=session", "wrong origin");
  assert.equal(displayed.length, 1);
  assert.equal(neutral.length, 1, "a signed-in phone shows a neutral line for a push it cannot show");
  await auth.confirmLogin(await verify(emailB), () => retirePush());
  assert.equal(displayed[0].closed, true);
  assert.equal(records.has("push"), false);
  assert.equal(records.get("push-cleanup"), true);
  await publish(idA, path, "A queued preview");
  await fire("notificationclick", {notification:displayed[0]});
  assert.equal(displayed.length, 1);
  assert.equal(clicked.length, 0);
  canUnsubscribe = true;
  await retryPushCleanup();
  assert.equal(subscribed || records.has("push-cleanup"), false);
  const second = await auth.state();
  await put("machines:" + second.sub, [{id:machine}]);
  await put("push", {sub:second.sub, session:second.session, generation:second.generation, registration_id:idB, machines:[]});
  await publish(idB, path, "B preview");
  assert.equal(displayed.length, 2);
  await fire("notificationclick", {notification:displayed[1]});
  assert.deepEqual(clicked, [pins.pageOrigin + path]);
  await put("machines:" + second.sub, []);
  await publish(idB, path, "Forgotten machine");
  assert.equal(neutral.length, 2);
  await fire("notificationclick", {notification:displayed[1]});
  assert.equal(displayed.length, 2);
  assert.equal(clicked.length, 1);
});

async function signedIn(email = emailA) {
  await auth.confirmLogin(await verify(email), async () => {});
  advance();
}

test("R-409: no answer, timeout, 429, 5xx, unreadable answer, lost answer or failed save keep the login; the same token works next time", async () => {
  await signedIn();
  for (const failure of ["token-timeout", "token-429", "token-503", "token-garbage", "token-unknown-400", "lost-rotation", "save"]) {
    const saved = records.get("login").refresh;
    mode = failure;
    failSave = failure === "save";
    const before = requests.length;
    await reject(auth.access());
    failSave = false;
    clear();
    assert.equal(records.get("login").refresh, saved, failure + " kept the saved token");
    assert.ok(records.get("login").sub && !records.get("login").pending);
    assert.equal(requests.slice(before).some(([, path]) => path.startsWith("/auth/v1/logout")), false, failure + " ended no session");
    assert.equal((await auth.access()).sub, members.a, failure + " succeeds next time");
    assert.notEqual(records.get("login").refresh, saved);
    advance();
  }
});

test("R-409: only the named refusals end a login", async () => {
  for (const refusal of ["token-used", "token-session-gone"]) {
    await signedIn();
    mode = refusal;
    assert.equal(await auth.access(), undefined, refusal);
    clear();
  }
  await signedIn();
  const saved = records.get("login");
  records.set("login", {...saved, refresh:"never-issued"});
  assert.equal(await auth.access(), undefined, "refresh_token_not_found");
});

test("R-409: a key or user lookup without an answer after renewal never ends the new session", async () => {
  await signedIn();
  advance(301000);
  for (const lookup of ["keys-503", "user-503"]) {
    const saved = records.get("login").refresh;
    const before = requests.length;
    mode = lookup;
    await reject(auth.access());
    clear();
    assert.equal(requests.slice(before).some(([, path]) => path.startsWith("/auth/v1/logout")), false, lookup);
    assert.equal(records.get("login").refresh, saved);
    assert.equal((await auth.access()).sub, members.a);
    advance(301000);
  }
  mode = "revoked";
  assert.equal(await auth.access(), undefined, "a named refusal on the user lookup ends the login");
  clear();
});

test("R-408: the same name list on 401 and 403, read from code or error_code", async () => {
  for (const status of [401, 403]) {
    for (const name of ["session_not_found", "session_expired", "user_not_found", "bad_jwt", "user_banned"]) {
      assert.equal(auth.signedOut(new auth.Refusal(status, name, 1000)), true, status + name);
    }
    assert.equal(auth.signedOut(new auth.Refusal(status, "other_name", 1000)), false);
    assert.equal(auth.signedOut(new auth.Refusal(status, "", 1000)), false);
  }
  assert.equal(auth.signedOut(new auth.Refusal(500, "session_not_found", 1000)), false);
  await signedIn();
  const access = await auth.access();
  for (const [relay, expected] of [["relay-name", true], ["relay-numeric", false], ["relay-unnamed", false]]) {
    mode = relay;
    await assert.rejects(auth.control("sessions", {}, access), error => auth.signedOut(error) === expected, relay);
  }
  clear();
});

test("sign-out with the relay down still asks sign-in and says what was not confirmed", async () => {
  await signedIn();
  const before = requests.length;
  mode = "relay-down";
  const message = await auth.signOut(true, async () => {}, () => {});
  clear();
  assert.ok(requests.slice(before).some(([origin, path]) => origin === pins.authOrigin && path === "/auth/v1/logout?scope=global"));
  assert.match(message, /relay/i);
  assert.doesNotMatch(message, /Server sign-out unconfirmed/);
  assert.ok(!records.get("login").sub);
});

async function worker() {
  globalThis.self ??= Object.assign(new EventTarget(), {location:{origin:pins.pageOrigin}});
  await import(new URL("sw.js", root));
  const {put} = await import(new URL("store.js", root));
  await signedIn();
  const login = await auth.state();
  records.delete("push-cleanup");
  const id = Buffer.alloc(16, 3).toString("base64url"), machine = "AAAAAAAAAAAAAAAAAAAAAA", path = "/#m=" + machine + "&s=session";
  await put("machines:" + login.sub, [{id:machine}]);
  await put("push", {sub:login.sub, session:login.session, generation:login.generation, registration_id:id, machines:[]});
  const shown = [], opened = [], notices = [], calls = {skip: 0, claim: 0};
  Object.assign(self, {
    skipWaiting: async () => { calls.skip++; },
    registration: {
      showNotification: async (title, options) => shown.push({title, ...options}),
      getNotifications: async ({tag} = {}) => notices.filter(notice => !notice.closed && (!tag || notice.tag === tag))
    },
    clients: {
      claim: async () => { calls.claim++; }, openWindow: async url => opened.push(url),
      matchAll: async () => [{url: pins.pageOrigin + "/", navigate: async () => { throw Error("not controlled"); }, focus: async () => {}}]
    }
  });
  const fire = async (type, options = {}) => {
    let promised;
    self.dispatchEvent(Object.assign(new Event(type), options, {waitUntil(task) { promised = task; }}));
    await promised;
  };
  const resolved = () => fire("push", {data:{arrayBuffer:() => new TextEncoder().encode(JSON.stringify({registration_id:id, link:path, kind:"resolved"})).buffer}});
  return {put, login, id, path, shown, opened, notices, calls, fire, resolved};
}

test("service worker takes over at once", async () => {
  const {calls, fire} = await worker();
  await fire("install");
  await fire("activate");
  assert.deepEqual([calls.skip, calls.claim], [1, 1]);
});

test("a resolved request shows a neutral line without content, and nothing after sign-out", async () => {
  const {put, login, shown, resolved} = await worker();
  await resolved();
  assert.equal(shown.length, 1);
  assert.ok(shown[0].title && shown[0].body === undefined && shown[0].data === undefined, "neutral line without content");
  assert.equal(shown[0].silent, true, "silent");
  await put("login", {generation: login.generation + 1});
  await resolved();
  assert.equal(shown.length, 1, "nothing after sign-out");
});

test("a tap on a page the worker does not control yet still opens the request", async () => {
  const {id, path, opened, fire} = await worker();
  await fire("notificationclick", {notification:{close() {}, data:{id, path}}});
  assert.deepEqual(opened, [pins.pageOrigin + path]);
});

test("a resolved push closes the notification on screen and adds no second line", async () => {
  const {id, path, shown, notices, resolved} = await worker();
  let closed = false;
  notices.push({tag: id + path, get closed() { return closed; }, close() { closed = true; }});
  await resolved();
  assert.equal(closed, true);
  assert.equal(shown.length, 0);
});

test("a named refusal at a cold start takes the denied path: no login, no push, nothing shown", async () => {
  globalThis.self ??= Object.assign(new EventTarget(), {location:{origin:pins.pageOrigin}});
  await import(new URL("sw.js", root));
  const {put} = await import(new URL("store.js", root));
  const {retirePush} = await import(new URL("push.js", root));
  auth.onEnded(identity => auth.denied(() => retirePush(), () => {}, identity));
  const shown = [];
  Object.assign(self, {registration: {showNotification: async title => shown.push(title), getNotifications: async () => []}});
  const id = Buffer.alloc(16, 5).toString("base64url"), machine = "AAAAAAAAAAAAAAAAAAAAAA", path = "/#m=" + machine + "&s=session";
  for (const refusal of ["token-used", "not-found", "banned", "revoked403"]) {
    await signedIn();
    const login = await auth.state();
    await put("machines:" + login.sub, [{id:machine}]);
    await put("push", {sub:login.sub, session:login.session, generation:login.generation, registration_id:id, machines:[]});
    if (refusal === "not-found") records.set("login", {...login, refresh:"never-issued"});
    else mode = refusal;
    assert.equal(await auth.access(), undefined, refusal);
    clear();
    const after = records.get("login");
    assert.ok(!after.refresh && !after.sub, refusal + ": login erased");
    assert.equal(records.has("push"), false, refusal + ": push registration erased");
    let promised;
    const bytes = new TextEncoder().encode(JSON.stringify({registration_id:id, link:path, kind:"ApprovalRequired", title:"secret"})).buffer;
    self.dispatchEvent(Object.assign(new Event("push"), {data:{arrayBuffer:() => bytes}}, {waitUntil(task) { promised = task; }}));
    await promised;
    assert.equal(shown.length, 0, refusal + ": nothing shown");
  }
});

test("a login saved while the previous one is being refused stays", async () => {
  await signedIn();
  const old = await auth.state(), newer = {...old, generation: old.generation + 1, session: members.t};
  const hits = [];
  auth.onEnded(async identity => { hits.push(identity.session); });
  mode = "token-used";
  const before = requests.length, refused = auth.access();
  while (requests.length === before) await Promise.resolve();
  // The refused renewal now holds the lock; this is queued behind it and runs before access() continues.
  await navigator.locks.request("fuigo-remote", async () => { records.set("login", newer); });
  assert.equal(await refused, undefined);
  clear();
  assert.deepEqual(hits.filter(session => session === newer.session), [], "the new login is not the refused one");
});
