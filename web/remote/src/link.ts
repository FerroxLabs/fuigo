import {access, control, currentAccess, Refusal, relayPins, signedOut, state} from "./auth.js";
import type {Access} from "./auth.js";
import {relayURL} from "./config.js";
import {b64, concat, equal, object, requireThat, sha} from "./bytes.js";
import {deviceKey, pairing, publicKey, tunnel} from "./noise.js";
import type {Handshake} from "./noise.js";
import {get, lock, put} from "./store.js";
import {frame, hosts, label, lease, offer, phoneFrame, Transport, version, zero} from "./wire.js";
import type {Host, Message} from "./wire.js";

type Offer = ReturnType<typeof offer>;
export type Pairing = {id: string; key: Uint8Array<ArrayBuffer>; label: string; blocked?: boolean};
type Peer = {
  host: Host; handshake?: Handshake; channel?: Transport; ready?: boolean; timer?: ReturnType<typeof setTimeout>;
  output: Promise<void>;
};
type Hooks = {
  message: (peer: Host, message: Message) => void; loss: (peer: Host) => void; status: (text: string) => void;
  code: (code: string) => void; ready: (peer: Host) => void; revoke: (session: Access) => void;
  paired: () => void;
  unpaired: () => void;
};
const phoneName = /iPad|iPhone|iPod/.test(navigator.userAgent) || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1)
  ? "iPhone · Safari" : "Phone";
export const paired = async (sub: string) => await get<Pairing[]>("machines:" + sub) ?? [];

export class Link {
  private socket?: WebSocket;
  private endpoint?: Uint8Array<ArrayBuffer>;
  private lease?: ReturnType<typeof lease>;
  private session: Access;
  private generation: number;
  private retry?: ReturnType<typeof setTimeout>;
  private ping?: ReturnType<typeof setInterval>;
  private tick?: ReturnType<typeof setInterval>;
  private waiting = false;
  private stopped = false;
  private backoff = 1000;
  private renewAt = 0;
  private renewed = -1n;
  private renewing = false;
  private renewedToken?: Access;
  private peers = new Map<string, Peer>();
  private announced: Host[] = [];
  private local?: CryptoKeyPair;
  private device?: Uint8Array<ArrayBuffer>;
  private pending?: {offer: Offer; started: boolean; peer?: Peer; timer: ReturnType<typeof setTimeout>};
  private pace = 0;

  constructor(session: Access, generation: number, private ui: Hooks) {
    this.session = session;
    this.generation = generation;
  }

  private async ownsSession() {
    const saved = await state();
    return saved.generation === this.generation && saved.sub === this.session.sub && saved.session === this.session.session && !this.stopped;
  }

  async connect() {
    if (this.socket || this.stopped) return;
    try {
      const pin = relayPins();
      const session = await access();
      if (!session) { this.ui.revoke(this.session); return; }
      if (!await this.ownsSession() || session.session !== this.session.session) return;
      this.session = session;
      this.local ??= await get<CryptoKeyPair>("key:" + session.sub);
      if (!this.local?.privateKey || this.local.privateKey.extractable || !this.local.publicKey) this.local = undefined;
      this.device = this.local && (await sha(await publicKey(this.local))).slice(0, 16);
      if (this.socket || !await this.ownsSession()) return;
      const socket = new WebSocket(pin.ws, ["fuigo-remote.v1", "bearer." + session.token]);
      this.socket = socket;
      socket.binaryType = "arraybuffer";
      this.ui.status("Connecting…");
      let incoming = Promise.resolve();
      const admission = setTimeout(() => socket.close(4000), 12000);
      socket.onmessage = event => {
        if (socket !== this.socket) return;
        if (event.data === "pong") {
          this.waiting = false;
          return;
        }
        incoming = incoming.then(async () => {
          if (socket !== this.socket || this.stopped) return;
          requireThat(socket.protocol === "fuigo-remote.v1" && event.data instanceof ArrayBuffer &&
            event.data.byteLength <= 65552 && await this.ownsSession());
          await this.receive(new Uint8Array(event.data));
          if (this.endpoint) clearTimeout(admission);
        }).catch(() => {
          if (socket === this.socket) socket.close(1002);
        });
      };
      socket.onopen = () => {
        this.ping = setInterval(() => {
          if (this.waiting) socket.close(4000);
          else if (socket.readyState === WebSocket.OPEN) {
            socket.send("ping");
            this.waiting = true;
          }
        }, 15000);
        this.tick = setInterval(() => { void this.maintain(socket); }, 1000);
      };
      socket.onclose = event => {
        clearTimeout(admission);
        if (socket !== this.socket) return;
        this.clearSocket();
        if (this.stopped) return;
        if (event.code === 4001) this.ui.revoke(this.session);
        else if (event.code === 4002) {
          this.ui.status("Pair again at the terminal");
          this.ui.unpaired();
          void this.blockAll().then(() => this.schedule(), () => this.close());
        } else {
          this.ui.status("Connection lost. Reconnecting…");
          this.schedule();
        }
      };
    } catch {
      this.ui.status(relayURL ? "Reconnecting…" : "Remote connection unavailable.");
      if (relayURL) this.schedule();
    }
  }

  private schedule() {
    if (this.stopped) return;
    clearTimeout(this.retry);
    this.retry = setTimeout(() => { void this.connect(); }, this.backoff * (0.75 + Math.random() / 4));
    this.backoff = Math.min(60000, this.backoff * 2);
  }

  private clearSocket() {
    this.socket = this.endpoint = this.lease = this.renewedToken = undefined;
    this.renewed = -1n;
    this.renewAt = this.pace = 0;
    this.waiting = false;
    this.announced = [];
    clearInterval(this.ping);
    clearInterval(this.tick);
    for (const id of this.peers.keys()) this.drop(id);
    this.burn();
  }

  close() {
    this.stopped = true;
    clearTimeout(this.retry);
    const socket = this.socket;
    this.clearSocket();
    socket?.close(1000);
  }

  private async maintain(socket: WebSocket) {
    if (this.renewing || !this.lease || !this.endpoint) return;
    const now = Date.now(), currentLease = this.lease;
    if (BigInt(now) >= currentLease.deadline) {
      socket.close(4000);
      return;
    }
    const due = currentLease.renew !== 0n && BigInt(now) >= currentLease.renew && this.renewed !== currentLease.checked;
    const replacement = currentAccess();
    const rotated = replacement?.session === this.session.session && replacement.token !== this.session.token;
    if (now < this.renewAt || (!due && !rotated && this.session.expiry * 1000 > now + 60000)) return;
    const endpoint = this.endpoint;
    this.renewing = true;
    try {
      const current = await access();
      if (socket !== this.socket) return;
      if (!current || !await this.ownsSession()) {
        if (!current) this.ui.revoke(this.session);
        this.close();
        return;
      }
      if (!due && current.token === this.session.token) return;
      this.renewedToken = current;
      await control("renew", {endpoint: b64(endpoint)}, current);
      if (socket !== this.socket) return;
      this.session = current;
      if (due) this.renewed = currentLease.checked;
    } catch (error) {
      if (socket !== this.socket) return;
      if (signedOut(error)) {
        this.ui.revoke(this.session);
        this.close();
      } else if (error instanceof Refusal && error.code === "endpoint_gone") socket.close(4000);
      else this.renewAt = Date.now() + (error instanceof Refusal ? error.wait : 2000);
    } finally {
      this.renewing = false;
      this.renewedToken = undefined;
    }
  }

  async pair(next: Offer) {
    requireThat(!this.pending && this.socket && this.endpoint && await this.ownsSession());
    this.local = await lock(async () => {
      requireThat(await this.ownsSession());
      const slot = "key:" + this.session.sub, saved = await get<CryptoKeyPair>(slot);
      if (saved?.privateKey && !saved.privateKey.extractable && saved.publicKey) return saved;
      const {privateKey, publicKey} = await deviceKey();
      await put(slot, {privateKey, publicKey});
      return get<CryptoKeyPair>(slot);
    }).catch(() => undefined);
    if (!this.local?.privateKey || this.local.privateKey.extractable || !this.local.publicKey) {
      this.local = undefined;
      this.ui.status("This browser cannot retain a non-extractable device key.");
      return;
    }
    this.device = (await sha(await publicKey(this.local))).slice(0, 16);
    const remaining = next.expiry * 1000n - BigInt(Date.now());
    requireThat(remaining > 0n && this.endpoint);
    const delay = remaining > 120000n ? 120000 : Number(remaining);
    this.pending = {offer: next, started: false, timer: setTimeout(() => this.burn("Pairing offer expired"), delay)};
    await this.startPair();
  }

  private async startPair() {
    const pending = this.pending;
    if (!pending || pending.started || !this.announced.some(host => equal(host.endpoint, pending.offer.endpoint))) return;
    const offered = pending.offer;
    const machine = b64((await sha(offered.key)).slice(0, 16));
    const host = this.announced.find(host => equal(host.endpoint, offered.endpoint) && host.machine === machine);
    if (!host) return;
    pending.started = true;
    this.drop(b64(host.endpoint), false);
    const peer = {host, handshake: await pairing(this.local!, offered.key, offered), output: Promise.resolve()};
    if (pending !== this.pending) return;
    pending.peer = peer;
    this.write(10, host.endpoint, concat(offered.id, peer.handshake.message));
  }

  private burn(message?: string) {
    if (!this.pending) return;
    clearTimeout(this.pending.timer);
    this.pending.peer?.channel?.close();
    this.pending.offer.psk.fill(0);
    this.pending = undefined;
    this.ui.code("");
    if (message) this.ui.status(message);
  }

  private async savePairing(pending: NonNullable<Link["pending"]>, host: Host) {
    await lock(async () => {
      requireThat(this.pending === pending && await this.ownsSession() && BigInt(Math.floor(Date.now() / 1000)) < pending.offer.expiry);
      const machines = await paired(this.session.sub);
      const existing = machines.find(entry => entry.id === host.machine);
      requireThat(!existing || equal(existing.key, pending.offer.key));
      await put("machines:" + this.session.sub, [
        ...machines.filter(entry => entry.id !== host.machine),
        {id: host.machine, key: pending.offer.key, label: pending.offer.name}
      ]);
    });
  }

  private async blockAll() {
    await lock(async () => {
      if (this.stopped || !await this.ownsSession()) return;
      await put("machines:" + this.session.sub, (await paired(this.session.sub)).map(entry => ({...entry, blocked: true})));
    });
    this.ui.paired();
  }

  private drop(id: string, burn = true) {
    const peer = this.peers.get(id);
    if (peer) {
      clearTimeout(peer.timer);
      peer.channel?.close();
      this.peers.delete(id);
      this.ui.loss(peer.host);
    }
    if (burn && this.pending && b64(this.pending.offer.endpoint) === id) this.burn("Pair again at the terminal");
  }

  // A failed or timed-out tunnel to a computer that is still announced is tried again, with the connection backoff.
  private again(id: string) {
    this.drop(id);
    const socket = this.socket;
    if (!this.announced.some(host => b64(host.endpoint) === id)) return;
    setTimeout(() => { if (socket === this.socket) void this.connectPeers().catch(() => undefined); }, this.backoff * (0.75 + Math.random() / 4));
    this.backoff = Math.min(60000, this.backoff * 2);
  }

  private async connectPeers() {
    const local = this.local, device = this.device, socket = this.socket;
    if (!local || !device) return;
    const machines = await paired(this.session.sub);
    for (const host of this.announced) {
      const id = b64(host.endpoint);
      const machine = machines.find(entry => entry.id === host.machine && !entry.blocked);
      if (!machine || this.peers.has(id) || this.pending && equal(this.pending.offer.endpoint, host.endpoint)) continue;
      const peer: Peer = {host: {...host, label: machine.label}, handshake: await tunnel(local, machine.key), output: Promise.resolve()};
      if (socket !== this.socket || this.peers.has(id)) continue;
      this.peers.set(id, peer);
      peer.timer = setTimeout(() => this.again(id), 12000);
      this.write(13, host.endpoint, concat(device, peer.handshake!.message));
    }
  }

  private write(kind: number, to: Uint8Array<ArrayBuffer>, data: Uint8Array<ArrayBuffer>) {
    requireThat(this.socket?.readyState === WebSocket.OPEN && this.lease && BigInt(Date.now()) < this.lease.deadline);
    if (this.socket.bufferedAmount > 1048576) {
      this.socket.close(4000);
      throw Error("Remote socket backpressure");
    }
    this.socket.send(frame(kind, to, data));
  }

  private makeChannel(peer: Peer, keys: Awaited<ReturnType<Handshake["finish"]>>, kind: number) {
    const socket = this.socket;
    return new Transport(keys, async bytes => {
      const now = Date.now();
      this.pace = Math.max(this.pace, now);
      const delay = this.pace - now;
      this.pace += Math.ceil((bytes.length + 17) / 512);
      if (delay > 0) await new Promise(resolve => setTimeout(resolve, delay));
      if (socket === this.socket && (kind === 12 ? this.pending?.peer === peer : this.peers.get(b64(peer.host.endpoint)) === peer)) {
        this.write(kind, peer.host.endpoint, bytes);
      }
    }, code => {
      if (kind === 12) {
        this.burn("Pair again at the terminal");
      } else if (peer.ready) {
        void this.send(peer.host, {op: "err", code});
      }
    });
  }

  private async receive(bytes: Uint8Array<ArrayBuffer>) {
    const {kind, from, to, payload} = phoneFrame(bytes, this.endpoint);
    if (kind === 7) {
      const first = !this.endpoint;
      const next = lease(payload, Math.max(this.session.expiry, this.renewedToken?.expiry ?? 0));
      requireThat(!this.lease || next.checked >= this.lease.checked);
      this.lease = next;
      this.endpoint = to;
      if (first) this.write(5, zero, label(phoneName));
      if (this.socket) void this.maintain(this.socket);
      return;
    }
    requireThat(this.lease && BigInt(Date.now()) < this.lease.deadline);
    if (kind === 6) {
      this.announced = hosts(payload);
      for (const id of this.peers.keys()) if (!this.announced.some(host => b64(host.endpoint) === id)) this.drop(id);
      if (this.pending?.started && !this.announced.some(host => equal(host.endpoint, this.pending!.offer.endpoint))) this.burn("Pair again at the terminal");
      this.backoff = 1000;
      this.ui.status("Connected");
      await this.startPair();
      await this.connectPeers();
      return;
    }
    if (kind === 9) {
      this.announced = this.announced.filter(host => !equal(host.endpoint, payload));
      this.drop(b64(payload));
      return;
    }
    const pending = this.pending, ik = pending?.peer;
    if (pending && ik && equal(ik.host.endpoint, from) && (kind === 11 || kind === 12)) {
      try {
        if (kind === 11 && ik.handshake && equal(payload.subarray(0, 16), pending.offer.id)) {
          const handshake = ik.handshake;
          ik.handshake = undefined;
          const keys = await handshake.finish(payload.subarray(16));
          if (pending !== this.pending) return;
          ik.channel = this.makeChannel(ik, keys, 12);
          await ik.channel.send({op: "hello", device_name: phoneName});
          this.ui.code(keys.code!);
        }
        if (kind === 12 && ik.channel) {
          const message = await ik.channel.receive(payload);
          if (!message) return;
          requireThat(object(message, "op").op === "paired");
          await this.savePairing(pending, ik.host);
          this.burn("Paired");
          this.ui.paired();
          await this.connectPeers();
        }
      } catch {
        this.burn("Pair again at the terminal");
      }
      return;
    }
    const peer = this.peers.get(b64(from));
    if (!peer) return;
    if (kind === 16) {
      this.drop(b64(from));
      await lock(async () => {
        if (!await this.ownsSession()) return;
        await put("machines:" + this.session.sub, (await paired(this.session.sub)).map(entry =>
          entry.id === peer.host.machine ? {...entry, blocked: true} : entry));
      });
      for (const [id, other] of this.peers) if (other.host.machine === peer.host.machine) this.drop(id);
      this.ui.status("Pair again at the terminal");
      this.ui.paired();
    }
    if (kind === 14 && peer.handshake) {
      const handshake = peer.handshake;
      peer.handshake = undefined;
      try {
        const keys = await handshake.finish(payload);
        if (this.peers.get(b64(from)) !== peer) return;
        peer.channel = this.makeChannel(peer, keys, 15);
        await peer.channel.send({op: "version", v: 1});
      } catch { this.again(b64(from)); }
    }
    if (kind === 15 && peer.channel) {
      const message = await peer.channel.receive(payload);
      if (!message) return;
      if (!peer.ready) {
        if (!version(message)) {
          this.ui.status("Update Fuigo on " + peer.host.label + " or reload this page");
          this.drop(b64(from));
          return;
        }
        peer.ready = true;
        clearTimeout(peer.timer);
        this.ui.ready(peer.host);
      } else this.ui.message(peer.host, message);
    }
  }

  // Resolves true only when the peer accepted the message.
  send(host: Host, message: Message): Promise<boolean> {
    const peer = this.peers.get(b64(host.endpoint));
    if (!peer?.ready) return Promise.resolve(false);
    let sent = false;
    peer.output = peer.output.then(async () => {
      if (await this.ownsSession()) {
        await peer.channel!.send(message);
        sent = true;
      }
    }).catch(() => {
      this.socket?.close(4000);
    });
    return peer.output.then(() => sent);
  }

  forget(machine: string) {
    for (const [id, peer] of this.peers) if (peer.host.machine === machine) this.drop(id);
  }

  active() {
    return [...this.peers.values()].filter(peer => peer.ready).map(peer => peer.host);
  }
}
