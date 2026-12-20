import {get, lock, put, remove} from "./store.js";
import {b64, random, requireThat} from "./bytes.js";
import {state} from "./auth.js";
import type {Host} from "./wire.js";
import type {Link} from "./link.js";

export type Push = {sub: string; session: string; generation: number; registration_id: string;
  body: {endpoint: string; p256dh: string; auth: string; vapid_private: string}; machines: string[]};
export const pushRecord = () => get<Push>("push");
const supported = () => "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;

async function cleanup(registration?: ServiceWorkerRegistration) {
  registration ??= await navigator.serviceWorker?.getRegistration();
  const subscription = await registration?.pushManager?.getSubscription();
  if (subscription && !await subscription.unsubscribe() && await registration?.pushManager.getSubscription()) return false;
  await remove("push");
  await remove("push-cleanup");
  return true;
}

export async function retirePush(link?: Link) {
  const active = await pushRecord();
  await put("push-cleanup", true);
  await remove("push");
  try {
    const registration = await navigator.serviceWorker?.getRegistration();
    for (const notification of await registration?.getNotifications() ?? []) notification.close();
    if (active && link) await unregister(link, link.active(), active.registration_id);
    await cleanup(registration);
  } catch { /* Retry cleanup before another opt-in. */ }
}

function unregister(link: Link, hosts: Host[], registration_id: string) {
  return Promise.race([
    Promise.all(hosts.map(host => link.send(host, {op: "push_unregister", registration_id}))),
    new Promise(resolve => setTimeout(resolve, 750))
  ]);
}

export async function forgetPush(link: Link | undefined, machine: string) {
  const active = await pushRecord();
  if (!active) return;
  if (link) await unregister(link, link.active().filter(host => host.machine === machine), active.registration_id);
  await put("push", {...active, machines: active.machines.filter(id => id !== machine)});
}

// The computer no longer sends to this registration (a new login there, W-REMOTE 3.5): retire it everywhere, so push
// shows off and Enable makes a fresh opt-in. Acks of the page's own unregisters find no record, or not this machine.
export function pushRetired(link: Link | undefined, host: Host, registration: string) {
  return lock(async () => {
    const active = await pushRecord();
    if (active?.registration_id !== registration || !active.machines.includes(host.machine)) return false;
    await retirePush(link);
    return true;
  });
}

export function retryPushCleanup() {
  return lock(async () => { if (await get("push-cleanup")) await cleanup(); });
}

export async function enablePush(expectedGeneration: number) {
  requireThat(supported() && (matchMedia("(display-mode: standalone)").matches ||
    !/iPad|iPhone|iPod/.test(navigator.userAgent) || (navigator as Navigator & {standalone?: boolean}).standalone));
  if (await Notification.requestPermission() !== "granted") throw Error("Notification permission was declined.");
  const registration = await navigator.serviceWorker.ready;
  await lock(async () => {
    const saved = await state();
    requireThat(saved.sub && saved.session && saved.generation === expectedGeneration);
    if (await pushRecord()) return;
    if (!await cleanup(registration)) throw Error("The previous subscription is still being removed. Try again on return.");
    const keys = await crypto.subtle.generateKey({name: "ECDSA", namedCurve: "P-256"}, true, ["sign", "verify"]);
    const publicKey = new Uint8Array(await crypto.subtle.exportKey("raw", keys.publicKey));
    const privateKey = (await crypto.subtle.exportKey("jwk", keys.privateKey)).d!;
    await put("push-cleanup", true);
    const subscription = await registration.pushManager.subscribe({userVisibleOnly: true, applicationServerKey: publicKey});
    const p256dh = subscription.getKey("p256dh"), auth = subscription.getKey("auth"), endpoint = new URL(subscription.endpoint);
    requireThat(p256dh?.byteLength === 65 && auth?.byteLength === 16 && endpoint.protocol === "https:" &&
      !endpoint.port && !endpoint.username && !endpoint.password && !endpoint.hash &&
      (["web.push.apple.com", "fcm.googleapis.com", "updates.push.services.mozilla.com"].includes(endpoint.hostname) ||
      endpoint.hostname.endsWith(".notify.windows.com")));
    const active: Push = {
      sub: saved.sub, session: saved.session, generation: saved.generation, registration_id: b64(random(16)), machines: [],
      body: {endpoint: subscription.endpoint, p256dh: b64(new Uint8Array(p256dh)), auth: b64(new Uint8Array(auth)), vapid_private: privateKey}
    };
    await put("push", active);
    await remove("push-cleanup");
  }).catch(async error => { await retryPushCleanup().catch(() => undefined); throw error; });
}

export async function registerPush(link: Link, host: Host) {
  const saved = await state(), active = await pushRecord();
  if (active && active.generation === saved.generation && !active.machines.includes(host.machine)) {
    await link.send(host, {op: "push_register", registration_id: active.registration_id, ...active.body});
  }
}

export function pushAck(host: Host, registration: string) {
  return lock(async () => {
    const active = await pushRecord();
    if (active && active.registration_id === registration && !active.machines.includes(host.machine)) {
      await put("push", {...active, machines: [...active.machines, host.machine]});
    }
  });
}
