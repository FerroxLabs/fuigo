import * as assert from 'assert';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as vm from 'node:vm';
import { AgentController } from '../../src/acp/agent';
import { AcpConnection, RpcError, Transport } from '../../src/acp/connection';
import { render } from '../../src/panel/markdown';

/** In-memory transport. `reply` answers a client request; returning undefined leaves it unanswered (a live but silent agent). */
class Fake implements Transport {
  sent: any[] = [];
  closed = false;
  private lineCb: (l: string) => void = () => {};
  private closeCb: (r: string) => void = () => {};
  constructor(private reply: (m: any) => any = () => undefined) {}
  send(line: string) {
    const m = JSON.parse(line);
    this.sent.push(m);
    if (m.id === undefined) return;
    const r = this.reply(m);
    if (r === undefined) return;
    queueMicrotask(() => this.lineCb(JSON.stringify(r instanceof RpcError ? { jsonrpc: '2.0', id: m.id, error: { code: r.code, message: r.message } } : { jsonrpc: '2.0', id: m.id, result: r })));
  }
  onLine(cb: (l: string) => void) { this.lineCb = cb; }
  onClose(cb: (r: string) => void) { this.closeCb = cb; }
  close() { this.closed = true; this.closeCb('closed'); }
}

const healthy = (m: any) => (m.method === 'initialize' ? { agentCapabilities: { loadSession: true } } : { sessionId: 'sid-new', modes: { currentModeId: 'm', availableModes: [] } });
/** Fails the test instead of hanging it when the controller never settles. */
const within = <T>(p: Promise<T>, ms = 1500) => Promise.race([p, new Promise<never>((_, rej) => setTimeout(() => rej(new Error('still pending')), ms))]);
const methods = (t: Fake) => t.sent.map((m) => m.method);

describe('V4: a silent agent does not wedge startup', () => {
  it('initialize that never answers: rejects, drops the agent, and the next attempt starts a new one', async () => {
    const c = new AcpConnection(); const ts: Fake[] = [];
    const a = new AgentController(c, async () => { const t = new Fake(ts.length ? healthy : undefined); ts.push(t); return t; }, () => '/w', '0.1.0', [], undefined, 30);
    await assert.rejects(within(a.ensureSession()), /did not answer initialize/);
    assert.ok(ts[0].closed && !c.running);
    assert.strictEqual((await within(a.ensureSession())).sessionId, 'sid-new');
    assert.strictEqual(ts.length, 2);
  });

  it('session/new that never answers is dropped the same way', async () => {
    const c = new AcpConnection(); const t = new Fake((m) => (m.method === 'initialize' ? {} : undefined));
    const a = new AgentController(c, async () => t, () => '/w', '0.1.0', [], undefined, 30);
    await assert.rejects(within(a.ensureSession()), /did not answer session\/new/);
    assert.ok(t.closed);
  });

  it('session/load that never answers is not mistaken for a missing session', async () => {
    const c = new AcpConnection(); const t = new Fake((m) => (m.method === 'initialize' ? { agentCapabilities: { loadSession: true } } : undefined));
    const stored: (string | undefined)[] = [];
    const a = new AgentController(c, async () => t, () => '/w', '0.1.0', [], { get: () => 'old', set: (id) => stored.push(id) }, 30);
    await assert.rejects(within(a.ensureSession()), /did not answer session\/load/);
    assert.deepStrictEqual(stored, []);
  });

  it('Stop while the agent is still starting drops it', async () => {
    const c = new AcpConnection(); const t = new Fake();
    const a = new AgentController(c, async () => t, () => '/w', '0.1.0');
    const p = a.ensureSession();
    await new Promise((r) => setImmediate(r));
    a.cancel();
    await assert.rejects(within(p), /exited/);
    assert.ok(t.closed);
  });
});

describe('V5: session/load errors', () => {
  const loadFails = (err: RpcError) => new Fake((m) => (m.method === 'initialize' ? { agentCapabilities: { loadSession: true } } : m.method === 'session/load' ? err : healthy(m)));

  it('not-found (-32002) starts a fresh session', async () => {
    const t = loadFails(new RpcError(-32002, 'session not found')); const ids: (string | undefined)[] = [];
    const a = new AgentController(new AcpConnection(), async () => t, () => '/w', '0.1.0', [], { get: () => 'old', set: (id) => ids.push(id) });
    assert.strictEqual((await a.ensureSession()).sessionId, 'sid-new');
    assert.deepStrictEqual([methods(t), ids], [['initialize', 'session/load', 'session/new'], ['sid-new']]);
  });

  it('any other error is shown, keeps the stored id, and New still works', async () => {
    const t = loadFails(new RpcError(-32603, 'internal error')); const ids: (string | undefined)[] = [];
    const a = new AgentController(new AcpConnection(), async () => t, () => '/w', '0.1.0', [], { get: () => 'old', set: (id) => ids.push(id) });
    await assert.rejects(a.ensureSession(), (e: any) => e instanceof RpcError && e.code === -32603);
    assert.deepStrictEqual([methods(t), ids], [['initialize', 'session/load'], []]);
    assert.strictEqual((await a.newSession()).sessionId, 'sid-new');
    assert.deepStrictEqual(ids, ['sid-new']);
  });
});

describe('V6: the webview repaints once per frame, not once per chunk', () => {
  function boot() {
    const mk = (): any => ({
      children: [] as any[], dataset: {}, hidden: false, textContent: '', innerHTML: '', value: '', disabled: false, scrollTop: 0, scrollHeight: 0, className: '',
      appendChild(c: any) { this.children.push(c); return c; }, append(...c: any[]) { this.children.push(...c); },
      replaceChildren(...c: any[]) { this.children = c; }, addEventListener() {}, requestSubmit() {},
    });
    const els = new Map<string, any>(); const frames: (() => void)[] = []; let onMessage: (ev: any) => void = () => {};
    const stats = { renders: 0, chars: 0 };
    const sandbox: any = {
      document: { getElementById: (id: string) => els.get(id) ?? (els.set(id, mk()), els.get(id)), createElement: mk },
      window: { addEventListener: (_: string, cb: (ev: any) => void) => { onMessage = cb; }, requestAnimationFrame: (cb: () => void) => frames.push(cb) },
      acquireVsCodeApi: () => ({ postMessage() {} }),
      fuigoMarkdown: { render: (s: string) => { stats.renders++; stats.chars += s.length; return render(s); } },
    };
    vm.runInNewContext(fs.readFileSync(path.resolve(__dirname, '../../../media/panel.js'), 'utf8'), sandbox);
    const runFrames = () => frames.splice(0).forEach((f) => f());
    return { post: (m: any) => onMessage({ data: m }), log: els.get('log'), frames, runFrames, stats };
  }
  const chunk = (text: string) => ({ type: 'update', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } } });

  it('3000 chunks: bounded renders, and the turn end shows the whole text', () => {
    const w = boot(); const N = 3000; const piece = 'word **bold** `code` and more text.\n';
    const t0 = process.hrtime.bigint();
    for (let i = 0; i < N; i++) w.post(chunk(piece));
    w.post({ type: 'turnEnd', stopReason: 'end_turn' });
    const ms = Number(process.hrtime.bigint() - t0) / 1e6;
    console.log(`      ${N} chunks: ${w.stats.renders} renders, ${w.stats.chars} chars rendered, ${ms.toFixed(0)} ms`);
    assert.ok(w.stats.renders <= 3, `renders: ${w.stats.renders}`);
    assert.strictEqual(w.log.children[0].innerHTML, render(piece.repeat(N)));
    w.runFrames(); // a frame firing after the flush changes nothing
    assert.ok(w.stats.renders <= 3);
  });

  it('a frame paints the latest text while the stream is still open; a new kind flushes the previous bubble', () => {
    const w = boot();
    w.post(chunk('a')); w.post(chunk('b'));
    w.runFrames();
    assert.strictEqual(w.log.children[0].innerHTML, render('ab'));
    w.post(chunk('c'));
    w.post({ type: 'update', update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'hm' } } });
    assert.strictEqual(w.log.children[0].innerHTML, render('abc'));
  });
});
