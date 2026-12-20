import {display, json, object, requireThat, unb64} from "./bytes.js";
import {deepLink} from "./deep-link.js";
import {get, lock} from "./store.js";
import type {Push} from "./push.js";
import type {Pairing} from "./link.js";

declare const self: ServiceWorkerGlobalScope;

async function owned(id: unknown, machine: string) {
  unb64(id, 16);
  const saved = await get<{sub: string; session: string; generation: number}>("login");
  const push = await get<Push>("push");
  requireThat(!await get("push-cleanup") && saved && push && push.registration_id === id &&
    push.sub === saved.sub && push.session === saved.session && push.generation === saved.generation);
  const machines = await get<Pairing[]>("machines:" + saved.sub);
  requireThat(machines?.some(entry => entry.id === machine && !entry.blocked));
  return push;
}

// Some platforms withdraw a subscription after a push that shows nothing: a signed-in phone shows this silent line, without content,
// but only when no notification for that request was on screen to replace or close.
const neutral = () => self.registration.showNotification("Nothing needs your attention", {tag: "handled", silent: true});
async function quiet(tag?: string) {
  if (!(await get<{sub?: string}>("login"))?.sub || await get("push-cleanup")) return;
  if (!(await self.registration.getNotifications(tag ? {tag} : undefined)).length) await neutral();
}

const kinds: Record<string, string> = {
  ApprovalRequired: "Approval required", Question: "Question waiting", TurnComplete: "Turn complete",
  TaskComplete: "Task complete", AgentError: "Fuigo needs attention", resolved: ""
};
self.addEventListener("install", event => event.waitUntil(self.skipWaiting()));
self.addEventListener("activate", event => event.waitUntil(self.clients.claim()));
self.addEventListener("push", event => {
  let request: string | undefined;
  event.waitUntil(lock(async () => {
    requireThat(event.data);
    const body = object(json(new Uint8Array(event.data.arrayBuffer())), "registration_id kind link", "machine title");
    requireThat(typeof body.kind === "string" && Object.hasOwn(kinds, body.kind) && typeof body.link === "string");
    requireThat(body.machine === undefined || display(body.machine));
    requireThat(body.title === undefined || typeof body.title === "string" && Array.from(body.title).length <= 60 &&
      !/[\p{Cc}]/u.test(body.title));
    request = String(body.registration_id) + body.link;
    const {url, machine} = deepLink(body.link);
    const push = await owned(body.registration_id, machine);
    requireThat(new URL(url).origin === self.location.origin);
    const tag = push.registration_id + body.link;
    if (body.kind === "resolved") {
      const shown = await self.registration.getNotifications({tag});
      for (const notice of shown) notice.close();
      if (!shown.length) await neutral();
      return;
    }
    await self.registration.showNotification(kinds[body.kind], {
      body: [body.machine, body.title].filter(Boolean).join(" · "), tag,
      data: {id: push.registration_id, path: body.link},
    });
  }).catch(() => quiet(request)).catch(() => undefined));
});

self.addEventListener("notificationclick", event => {
  event.notification.close();
  event.waitUntil(lock(async () => {
    const {id, path} = object(event.notification.data, "id path");
    requireThat(typeof path === "string");
    const {url, machine} = deepLink(path);
    await owned(id, machine);
    requireThat(new URL(url).origin === self.location.origin);
    const clients = await self.clients.matchAll({type: "window", includeUncontrolled: true});
    const existing = clients.find(client => new URL(client.url).origin === self.location.origin);
    // navigate() is refused for a page this worker does not control yet.
    const client = await existing?.navigate(url).catch(() => undefined);
    if (client) await client.focus();
    else {
      await existing?.focus().catch(() => undefined);
      await self.clients.openWindow(url);
    }
  }).catch(() => undefined));
});
