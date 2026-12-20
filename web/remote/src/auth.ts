import {audience, authOrigin, issuer, machinePeers, pageOrigin, publicClientKey, relayURL} from "./config.js";
import {json, object, record, requireThat, unb64, utf8} from "./bytes.js";
import {get, lock, put} from "./store.js";

const authPaths = {
  otp: ["POST", "/otp"], verify: ["POST", "/verify"], user: ["GET", "/user"],
  keys: ["GET", "/.well-known/jwks.json"], token: ["POST", "/token?grant_type=refresh_token"],
  local: ["POST", "/logout?scope=local"], global: ["POST", "/logout?scope=global"]
} as const;
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const jwt = /^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/;
const errorText: Record<string, string> = {
  captcha_failed: "Murage requires CAPTCHA. Fuigo Remote can't complete sign-in while CAPTCHA is enabled.",
  otp_expired: "This code has expired or was already used. Request a new code.",
  over_email_send_rate_limit: "Wait before requesting another code.",
  over_request_rate_limit: "Wait before trying again."
};

// R-408 and R-409: only these names, as a string in `code` or `error_code`, mean "signed out"; every other answer is "retry".
const endedNames = ["session_not_found", "session_expired", "user_not_found", "bad_jwt", "user_banned"];
const renewalNames = [...endedNames, "refresh_token_not_found", "refresh_token_already_used"];
export const signedOut = (error: unknown, renewal = false) => error instanceof Refusal &&
  (renewal ? [400, 401, 403] : [401, 403]).includes(error.status) && (renewal ? renewalNames : endedNames).includes(error.code);

class Unanswered extends Error {}
const asked = <T>(task: Promise<T>) => task.catch(error => { throw signedOut(error, true) ? error : new Unanswered("Murage did not answer."); });

export class Refusal extends Error {
  constructor(public status: number, public code: string, public wait: number) {
    super(errorText[code] ?? (status === 429 ? "Wait before trying again." : "Murage request failed."));
  }
}

function exact(origin: string, protocol: string) {
  const url = new URL(origin);
  requireThat(url.origin === origin && url.protocol === protocol && !url.port);
}

export function relayPins() {
  requireThat(location.origin === pageOrigin);
  const url = new URL(relayURL);
  exact(url.origin, "wss:");
  requireThat(relayURL === url.origin + "/v1/remote/ws");
  return {ws: relayURL, http: "https://" + url.host + "/v1/remote/"};
}

export function configured() {
  return Boolean(authOrigin && issuer && audience && publicClientKey);
}

async function request(url: string, method: string, headers: Headers, data?: unknown) {
  if (data !== undefined) headers.set("Content-Type", "application/json");
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 12000);
  try {
    const response = await fetch(url, {
      method, headers, body: data === undefined ? undefined : JSON.stringify(data), credentials: "omit",
      cache: "no-store", redirect: "error", referrerPolicy: "no-referrer", signal: controller.signal
    });
    let body;
    if (response.status !== 204) {
      const bytes = new Uint8Array(await response.arrayBuffer());
      requireThat(bytes.length <= 131072);
      try { body = json(bytes); }
      catch (error) { if (response.ok) throw error; body = {}; }
    }
    if (!response.ok) {
      const fields = record(body);
      const code = [fields.error_code, fields.code, fields.error].find(name => typeof name === "string");
      const retry = response.headers.get("Retry-After");
      const wait = retry && /^\d+$/.test(retry) ? Number(retry) * 1000 : retry ? Date.parse(retry) - Date.now() : 0;
      throw new Refusal(response.status, typeof code === "string" ? code : "", Math.max(1000, wait || 0));
    }
    return body;
  } finally { clearTimeout(timer); }
}

async function auth(op: keyof typeof authPaths, data?: unknown, bearer?: string) {
  requireThat(location.origin === pageOrigin && configured());
  exact(authOrigin, "https:");
  requireThat(issuer.startsWith("https://"));
  const [method, path] = authPaths[op];
  const headers = new Headers({apikey: publicClientKey});
  if (bearer) {
    requireThat(["user", "local", "global"].includes(op) && jwt.test(bearer));
    headers.set("Authorization", "Bearer " + bearer);
  }
  return request(authOrigin + "/auth/v1" + path, method, headers, data);
}

type Operation = "renew" | "sessions" | "remove" | "unpair-all" | "unpair-all-machines" | "logout" | "logout-all";
export function control(op: Operation, data: unknown, access: Access) {
  const fields = object(data, op === "renew" ? "endpoint" : op === "remove" ? "handle" : "");
  if (op === "renew") requireThat(unb64(fields.endpoint, 8).some(byte => byte !== 0));
  if (op === "remove") unb64(fields.handle, 32);
  requireThat(["renew", "sessions", "remove", "unpair-all", "logout", "logout-all"].includes(op) ||
    op === "unpair-all-machines" && machinePeers);
  requireThat(jwt.test(access.token) && access.expiry > Date.now() / 1000);
  return request(relayPins().http + op, "POST", new Headers({Authorization: "Bearer " + access.token}), data).then(body => {
    requireThat(["sessions", "unpair-all", "unpair-all-machines"].includes(op) === (body !== undefined));
    return body;
  });
}

let keys: JsonWebKey[] = [];
let keysUntil = 0, missAt = 0;
let loading: Promise<void> | undefined;
async function signingKey(kid: string) {
  const find = () => keys.filter(key => (key as JsonWebKey & {kid?: string}).kid === kid);
  if (loading) await loading;
  const now = Date.now();
  if (now >= keysUntil || (!find().length && now >= missAt)) {
    missAt = now + 30000;
    loading = (async () => {
      const body = record(await auth("keys"));
      requireThat(Array.isArray(body.keys));
      keys = body.keys.map(key => record(key) as JsonWebKey);
      keysUntil = Date.now() + 300000;
    })();
    try { await loading; } finally { loading = undefined; }
  }
  const matches = find();
  requireThat(Date.now() < keysUntil && matches.length === 1);
  const [key] = matches;
  requireThat(key.kty === "EC" && key.crv === "P-256" && (!key.use || key.use === "sig") &&
    (!key.alg || key.alg === "ES256") && key.d === undefined);
  return crypto.subtle.importKey("jwk", key, {name: "ECDSA", namedCurve: "P-256"}, false, ["verify"]);
}

export type Access = {sub: string; session: string; expiry: number; token: string};
type Candidate = Access & {email: string; refresh: string; generation: number};
type Login = {generation: number; sub?: string; session?: string; refresh?: string};
export const state = async (): Promise<Login> => await get<Login>("login") ?? {generation: 0};
const current = (saved: Login, access: Access) => saved.sub === access.sub && saved.session === access.session;

async function verified(token: string): Promise<Access & {email: string}> {
  requireThat(jwt.test(token) && token.length <= 16384);
  const [header, payload, signature] = token.split(".");
  const h = record(json(unb64(header)));
  requireThat(h.alg === "ES256" && typeof h.kid === "string" && h.kid.length > 0 && h.kid.length <= 256);
  const key = await asked(signingKey(h.kid));
  requireThat(await crypto.subtle.verify({name: "ECDSA", hash: "SHA-256"}, key, unb64(signature, 64), utf8.encode(header + "." + payload)));
  const c = record(json(unb64(payload)));
  const now = Date.now() / 1000;
  requireThat(c.iss === issuer && c.aud === audience && c.role === "authenticated" && (c.is_anonymous === undefined || c.is_anonymous === false) &&
    record(c.app_metadata).email_verified === true && typeof c.sub === "string" && uuid.test(c.sub) &&
    typeof c.session_id === "string" && uuid.test(c.session_id) && typeof c.exp === "number" && Number.isFinite(c.exp) &&
    c.exp > now && typeof c.iat === "number" && Number.isFinite(c.iat) && c.iat <= now + 30 &&
    (c.nbf === undefined || (typeof c.nbf === "number" && Number.isFinite(c.nbf) && c.nbf <= now + 30)));
  const user = record(await asked(auth("user", undefined, token)));
  requireThat(user.id === c.sub && (user.is_anonymous === undefined || user.is_anonymous === false) && typeof user.email === "string" && user.email.length > 0 && c.exp > Date.now() / 1000);
  return {sub: c.sub, session: c.session_id, expiry: c.exp, token, email: user.email};
}

async function candidate(response: unknown, generation: number) {
  const fields = record(response);
  const token = fields.access_token, refresh = fields.refresh_token;
  requireThat(typeof token === "string" && typeof refresh === "string" && refresh.length > 0);
  try {
    return {...await verified(token), refresh, generation};
  } catch (error) {
    if (!(error instanceof Unanswered) && !signedOut(error, true)) await endCandidate(token);
    throw error;
  }
}

async function endCandidate(token: string) {
  if (jwt.test(token)) await auth("local", {}, token).catch(() => undefined);
}

let resendAt = 0;
export async function sendCode(email: string) {
  requireThat(email.length <= 320 && email.includes("@"));
  if (Date.now() < resendAt) throw Error("Wait before requesting another code.");
  resendAt = Date.now() + 60000;
  try {
    await auth("otp", {email, create_user: false});
  } catch (error) {
    if (error instanceof Refusal && error.status === 429) resendAt = Math.max(resendAt, Date.now() + error.wait);
    if (!(error instanceof Refusal) || !["user_not_found", "otp_disabled", "signup_disabled", "email_not_found"].includes(error.code)) throw error;
  }
}

export async function checkCode(email: string, code: string, generation: number) {
  requireThat(/^[0-9]{6,12}$/.test(code));
  try {
    const next = await candidate(await auth("verify", {email, token: code, type: "email"}), generation);
    if (next.email.toLowerCase() !== email.toLowerCase()) {
      await endCandidate(next.token);
      throw Error("The verified email does not match.");
    }
    return next;
  } catch (error) {
    if (error instanceof Refusal && !errorText[error.code] && error.status < 500) throw Error("The code could not be verified.");
    throw error;
  }
}

const changes = new BroadcastChannel("fuigo-remote-login");
let memory: Access | undefined, memoryGeneration = -1;
export const currentAccess = () => memory;
const remember = (access: Access | undefined, generation: number) => {
  memory = access && {sub: access.sub, session: access.session, expiry: access.expiry, token: access.token};
  memoryGeneration = generation;
};
changes.addEventListener("message", event => {
  if (event.data?.type === "access") {
    const saved = event.data as {access: Access; generation: number};
    if (saved.generation >= memoryGeneration && (!memory || saved.access.expiry >= memory.expiry)) remember(saved.access, saved.generation);
  } else if (event.data?.type === "clear" && event.data.generation >= memoryGeneration) {
    remember(undefined, event.data.generation);
  }
});
export const watch = (callback: () => void) => changes.addEventListener("message", event => {
  if (event.data?.type === "clear" || event.data?.type === "login") callback();
});

// R-409: the saved token stays until a verified new one is saved. Only a named refusal ends the login (undefined);
// anything else throws and is tried again with the same token, because sign-in answers the previous token with the current one.
async function rotate(saved: Login, force = false): Promise<Access | undefined> {
  if (!saved.refresh || !saved.sub || !saved.session) return;
  requireThat(typeof saved.refresh === "string" && typeof saved.sub === "string" && uuid.test(saved.sub) &&
    typeof saved.session === "string" && uuid.test(saved.session) && Number.isSafeInteger(saved.generation) && saved.generation >= 0);
  if (!force && memory && memoryGeneration === saved.generation && current(saved, memory) &&
    memory.expiry > Date.now() / 1000 + 60) return memory;
  let next;
  try {
    next = await candidate(await auth("token", {refresh_token: saved.refresh}), saved.generation);
    if (!current(saved, next)) {
      await endCandidate(next.token);
      throw Error("Invalid Remote data");
    }
    const rotated = {...saved, refresh: next.refresh};
    try { await put("login", rotated); }
    catch { await put("login", rotated); }
  } catch (error) {
    remember(undefined, saved.generation);
    if (signedOut(error, true)) return;
    throw error;
  }
  remember(next, saved.generation);
  changes.postMessage({type: "access", generation: saved.generation, access: memory});
  return memory;
}

// A named refusal found while a login is still stored always takes the denied() path, whoever asked.
let ended: ((identity: Access) => Promise<void>) | undefined;
export const onEnded = (hook: typeof ended) => { ended = hook; };

export async function access(force = false) {
  const prior = await state();
  let saved = prior;
  const result = await lock(async () => {
    saved = await state();
    // A waiting tab can receive the previous lock owner's access broadcast before rotating again.
    if (!force && saved.generation === prior.generation && prior.refresh !== saved.refresh &&
      saved.refresh && (!memory || memoryGeneration !== saved.generation || memory.expiry <= Date.now() / 1000 + 60)) {
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    return rotate(saved, force);
  });
  // The login that was refused, never one saved since: denied() compares it with what is stored.
  if (!result && ended && saved.sub && saved.session && saved.refresh) {
    await ended({sub: saved.sub, session: saved.session, expiry: 0, token: ""});
  }
  return result;
}

export async function confirmLogin(next: Candidate, retire: () => Promise<void>) {
  try {
    return await lock(async () => {
      const saved = await state();
      requireThat(saved.generation === next.generation && next.expiry > Date.now() / 1000);
      if (saved.sub) await retire();
      const generation = saved.generation + 1;
      await put("login", {generation, sub: next.sub, session: next.session, refresh: next.refresh});
      remember(next, generation);
      changes.postMessage({type: "clear", generation});
      changes.postMessage({type: "access", generation, access: memory});
      changes.postMessage({type: "login"});
      return memory!;
    });
  } catch (error) {
    await endCandidate(next.token);
    throw error;
  }
}

export const cancelLogin = (next: Candidate) => endCandidate(next.token);

export function signOut(global: boolean, retire: () => Promise<void>, close: () => void) {
  return lock(async () => {
    const saved = await state();
    let confirmed = false, cleaned = true, relayDown = false;
    try { await retire(); } catch { cleaned = false; }
    close();
    try {
      const token = await rotate(saved);
      if (token) {
        if (relayURL) await (async () => control(global ? "logout-all" : "logout", {}, token))().then(() => { confirmed = true; }, () => { relayDown = true; });
        if (!confirmed) await auth(global ? "global" : "local", {}, token.token).then(() => { confirmed = true; });
      }
    } catch { /* Local erasure also runs on uncertain server outcomes. */ }
    const generation = saved.generation + 1;
    remember(undefined, generation);
    changes.postMessage({type: "clear", generation});
    try { await put("login", {generation}); }
    catch { return "Could not erase the saved sign-in. Close this app and try signing out again."; }
    const message = !confirmed ? "Signed out here. Server sign-out unconfirmed." :
      relayDown ? "Signed out. The relay did not confirm." : "Signed out.";
    return cleaned ? message : message + " Notification cleanup unconfirmed.";
  });
}

export function denied(retire: () => Promise<void>, close: () => void, identity: Access) {
  return lock(async () => {
    const saved = await state();
    if (!current(saved, identity)) return;
    await retire();
    close();
    const generation = saved.generation + 1;
    remember(undefined, generation);
    changes.postMessage({type: "clear", generation});
    await put("login", {generation});
  });
}
