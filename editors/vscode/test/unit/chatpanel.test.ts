import * as assert from 'assert';
import * as nodeModule from 'node:module';

// ChatPanel needs the vscode module only to build its HTML; a stub lets the turn logic run under mocha.
const M = (nodeModule as any).Module;
const load = M._load;
M._load = function (request: string, ...rest: unknown[]) {
  return request === 'vscode' ? {} : load.call(this, request, ...rest);
};
// eslint-disable-next-line @typescript-eslint/no-require-imports -- loaded after the stub above
const { ChatPanel } = require('../../src/panel/ChatPanel') as typeof import('../../src/panel/ChatPanel');
M._load = load;

describe('ChatPanel', () => {
  it('New Session mid-turn: the old turn\'s end and errors stay out of the new chat', async () => {
    let finish!: (r: { stopReason: string }) => void;
    let fail!: (e: Error) => void;
    const agent: any = {
      conn: { onSessionUpdate() {}, onClose() {} },
      info: { sessionId: 's1', modes: [] },
      isCurrent: () => true,
      ensureSession: async () => agent.info,
      newSession: async () => (agent.info = { sessionId: 's2', modes: [] }),
      prompt: () => new Promise((res, rej) => { finish = res; fail = rej; }),
      cancel() {},
    };
    const panel: any = new ChatPanel({} as any, agent, () => {});
    const sent = panel.send('first');
    await new Promise((r) => setImmediate(r));
    await panel.startSession(true);
    const cleared = panel.queue.length;
    finish({ stopReason: 'cancelled' });
    await sent;
    assert.deepStrictEqual(panel.queue.slice(cleared).map((m: any) => m.type), ['busy'], 'no turnEnd after the clear');

    const again = panel.send('second');
    await new Promise((r) => setImmediate(r));
    await panel.startSession(true);
    const mark = panel.queue.length;
    fail(new Error('boom'));
    await again;
    assert.deepStrictEqual(panel.queue.slice(mark).map((m: any) => m.type), ['busy'], 'no error from the old turn');

    const third = panel.send('third');
    await new Promise((r) => setImmediate(r));
    finish({ stopReason: 'end_turn' });
    await third;
    assert.ok(panel.queue.some((m: any) => m.type === 'turnEnd' && m.stopReason === 'end_turn'), 'a current turn still reports its end');
  });
});
