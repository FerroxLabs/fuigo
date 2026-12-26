// Replays the L0 transcripts (coord-notes/1048-vscode-l0-evidence, trimmed to edit traffic in l0-edits.jsonl) through EditController.
import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import { CHANGED_MESSAGE, EditController, EditHost, checkReadable, findDoc, rpcError } from '../../src/edits/controller';

type Rec = { run: string; dir: string; msg: any };
const FIX: Rec[] = fs.readFileSync(path.resolve('test/edits/l0-edits.jsonl') /* cwd = editors/vscode */, 'utf8').trim().split('\n').map(l => JSON.parse(l));
const HELLO = '/work/hello.txt';

const updates = (run: string, toolCallId?: string) =>
  FIX.filter(r => r.run === run && r.msg.method === 'session/update' && (!toolCallId || r.msg.params.update.toolCallId === toolCallId)).map(r => r.msg.params.update);
const recorded = (run: string, method: string) => {
  const req = FIX.find(r => r.run === run && r.msg.method === method)!;
  return FIX.find(r => r.run === run && r.dir === 'in' && r.msg.id === req.msg.id && 'result' in r.msg)!.msg.result;
};

function setup(responses: Record<string, (p: any) => any> = {}, opts: { fold?: boolean; links?: Record<string, string>; identify?: EditHost['identify']; answers?: boolean[]; dirty?: (p: string) => boolean; onAsk?: (c: { sessionId: string | undefined }) => void } = {}) {
  const calls: { method: string; params: any }[] = [];
  const log: string[] = [];
  const files = new Map<string, string>([[HELLO, 'hello world\nsecond line\n']]);
  const client = {
    sessionId: 'sid' as string | undefined,
    request: async (method: string, params: any) => {
      calls.push({ method, params });
      log.push(`request ${method}`);
      return (responses[method] ?? (() => ({ result: { success: true, hunks: [] } })))(params);
    },
    notify() {},
    onSessionUpdate: () => ({ dispose() {} }),
    onRequest: () => ({ dispose() {} }),
  };
  const diffs: { path: string; left: string; right?: string }[] = [];
  const dirs = new Set(['/', '/work', '/home', '/home/u', '/real']);
  let realpaths = 0;
  const answers = [...(opts.answers ?? [])];
  const asks: string[] = [];
  const host: EditHost = {
    confirmRejectAnyway: async m => { asks.push(m); opts.onAsk?.(client); return answers.shift() ?? false; },
    readText: async p => files.get(p),
    // Physical resolution like the OS: each component follows its link before the next `..` applies.
    realpath: p => {
      realpaths++;
      let cur = '';
      for (const part of p.split('/').filter(Boolean)) {
        if (part === '.') continue;
        if (part === '..') { cur = cur.slice(0, cur.lastIndexOf('/')); continue; }
        cur = opts.links?.[`${cur}/${part}`] ?? `${cur}/${part}`;
        if (!files.has(cur) && !dirs.has(cur)) throw new Error('ENOENT');
      }
      return cur || '/';
    },
    // Inodes are not modelled here (race.test.ts covers them on real files); the expected text is.
    identify: opts.identify ?? (async p => (files.has(p) ? { dev: 0n, ino: 0n, size: 0n, mtimeNs: 0n } : 'absent')),
    version: () => undefined,
    writeText: async (p, c, e) => {
      if (e.text !== undefined && (files.get(p) ?? '') !== e.text) throw rpcError(-32603, CHANGED_MESSAGE(p));
      files.set(p, c);
      log.push(`write ${p}`);
    },
    requireSaved: async p => {
      log.push(`requireSaved ${p}`);
      if (opts.dirty?.(p)) throw new Error(`${p} has unsaved changes`);
    },
    openDiff: (p, left, right) => diffs.push({ path: p, left, right }),
    changed: () => {},
  };
  const ctl = new EditController(client as any, host, 5, opts.fold ?? false);
  return { ctl, client, calls, log, files, diffs, asks, realpaths: () => realpaths };
}
const tick = (ms = 20) => new Promise(r => setTimeout(r, ms));

describe('EditController', () => {
  it('serves reads from the buffer, honours line/limit, and returns -32002 for a missing file', async () => {
    const { ctl } = setup();
    assert.deepStrictEqual(await ctl.readTextFile({ path: HELLO }), { content: 'hello world\nsecond line\n' });
    assert.deepStrictEqual(await ctl.readTextFile({ path: HELLO, line: 2, limit: 1 }), { content: 'second line' });
    await assert.rejects(ctl.readTextFile({ path: '/nope/plan.md' }), (e: any) => e.code === -32002);
  });

  it('auto mode: the write lands, completion triggers one debounced get-hunks, and the diff opens from the baseline', async () => {
    const hunks = recorded('auto_mode', '_fuigo/hunk-tracker/get-hunks');
    const { ctl, calls, files, diffs } = setup({
      '_fuigo/hunk-tracker/get-hunks': p => (p.path ? { result: { ...hunks.result, baseline: { status: 'full', content: 'hello world\nsecond line\n' } } } : hunks),
    });
    const write = FIX.find(r => r.run === 'auto_mode' && r.msg.method === 'fs/write_text_file')!.msg.params;
    for (const u of updates('auto_mode', 'call_1_0')) {
      if (u.status === 'completed') assert.strictEqual(await ctl.writeTextFile(write), null);
      ctl.onUpdate(u);
      ctl.onUpdate(u); // a repeat inside the debounce window must not cost a second poll
    }
    assert.strictEqual(files.get(HELLO), 'howdy world\nsecond line\n');
    await tick();
    assert.deepStrictEqual(calls.map(c => c.method), ['_fuigo/hunk-tracker/get-hunks', '_fuigo/hunk-tracker/get-hunks']);
    assert.deepStrictEqual(calls[0].params, { sessionId: 'sid', source: 'agent' });
    assert.strictEqual(ctl.hunks.length, 1);
    assert.strictEqual(ctl.hunks[0].oldText, 'hello world\n');
    assert.deepStrictEqual(diffs, [{ path: HELLO, left: 'hello world\nsecond line\n', right: undefined }]);
  });

  it('reject checks the buffer is saved before the tracker writes disk, then re-polls', async () => {
    const hunks = recorded('auto_mode', '_fuigo/hunk-tracker/get-hunks');
    const action = recorded('auto_mode', '_fuigo/hunk-tracker/file-action');
    const { ctl, calls, log } = setup({ '_fuigo/hunk-tracker/hunk-action': () => action, '_fuigo/hunk-tracker/get-hunks': () => hunks });
    await ctl.refresh();
    await ctl.act('reject', { hunk: ctl.hunks[0] });
    assert.deepStrictEqual(log.slice(1), [`requireSaved ${HELLO}`, 'request _fuigo/hunk-tracker/hunk-action', 'request _fuigo/hunk-tracker/get-hunks']);
    assert.deepStrictEqual(calls[1].params, { sessionId: 'sid', hunkId: hunks.result.hunks[0].id, action: 'reject' });
  });

  it('accept does not touch the buffer; file and all targets use file-action / all-action', async () => {
    const { ctl, calls, log } = setup();
    await ctl.act('accept', { path: HELLO });
    await ctl.act('accept', { all: true });
    assert.ok(!log.some(l => l.startsWith('requireSaved')));
    assert.deepStrictEqual(calls.filter(c => !c.method.endsWith('get-hunks')).map(c => [c.method, c.params]), [
      ['_fuigo/hunk-tracker/file-action', { sessionId: 'sid', path: HELLO, action: 'accept' }],
      ['_fuigo/hunk-tracker/all-action', { sessionId: 'sid', action: 'accept' }],
    ]);
  });

  it('surfaces a tracker failure', async () => {
    const { ctl } = setup({ '_fuigo/hunk-tracker/file-action': () => ({ result: { success: false, error: 'no such file' } }) });
    await assert.rejects(ctl.act('accept', { path: HELLO }), /no such file/);
  });

  it('ask mode: the edit permission is answered allow-once and the write waits in the diff; reject fails only the write', async () => {
    const { ctl, files, diffs, log } = setup();
    const perm = FIX.find(r => r.run === 'default_mode' && r.msg.method === 'session/request_permission')!.msg.params;
    updates('default_mode', perm.toolCall.toolCallId).filter(u => u.status !== 'completed').forEach(u => ctl.onUpdate(u));
    assert.deepStrictEqual(ctl.reviewPermission(perm), { outcome: { outcome: 'selected', optionId: 'allow-once' } });

    const pending = ctl.writeTextFile({ path: HELLO, content: 'howdy world\nsecond line\n' });
    await tick(1);
    assert.deepStrictEqual(diffs, [{ path: HELLO, left: 'hello world\nsecond line\n', right: 'howdy world\nsecond line\n' }]);
    assert.deepStrictEqual(ctl.paths(), [HELLO]);
    await ctl.act('reject', { path: HELLO });
    await assert.rejects(pending, (e: any) => e.code === -32603 && /rejected the edit/.test(e.message));
    assert.strictEqual(files.get(HELLO), 'hello world\nsecond line\n');
    assert.ok(!log.some(l => l.startsWith('write') || l.startsWith('request')));
    assert.deepStrictEqual(ctl.paths(), []);
  });

  it('ask mode accept writes the proposed content; a non-edit or unknown tool call is left to the normal prompt', async () => {
    const { ctl, files } = setup();
    const perm = FIX.find(r => r.run === 'default_mode' && r.msg.method === 'session/request_permission')!.msg.params;
    updates('default_mode', perm.toolCall.toolCallId).filter(u => u.status !== 'completed').forEach(u => ctl.onUpdate(u));
    ctl.reviewPermission(perm);
    const pending = ctl.writeTextFile({ path: HELLO, content: 'howdy world\nsecond line\n' });
    await tick(1);
    await ctl.act('accept', { path: HELLO });
    assert.strictEqual(await pending, null);
    assert.strictEqual(files.get(HELLO), 'howdy world\nsecond line\n');
    assert.strictEqual(ctl.reviewPermission({ ...perm, toolCall: { ...perm.toolCall, kind: 'other' } }), undefined);
    assert.strictEqual(ctl.reviewPermission({ ...perm, toolCall: { ...perm.toolCall, toolCallId: 'unknown' } }), undefined);
  });

  it('two edits of one file in a turn are both held, one diff at a time; the second never lands unreviewed', async () => {
    const { ctl, files, diffs } = setup();
    const perm = (id: string) => ({ toolCall: { toolCallId: id, kind: 'edit' }, options: [{ optionId: 'allow-once', kind: 'allow_once' }] });
    for (const id of ['e1', 'e2']) {
      ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: id, content: [{ type: 'diff', path: HELLO, oldText: 'a', newText: 'b' }] });
      assert.ok(ctl.reviewPermission(perm(id)));
    }
    const w1 = ctl.writeTextFile({ path: HELLO, content: 'one\n' });
    const w2 = ctl.writeTextFile({ path: HELLO, content: 'two\n' });
    await tick(1);
    assert.deepStrictEqual(diffs.map(d => d.right), ['one\n'], 'only the first is shown; the second waits');
    assert.strictEqual(files.get(HELLO), 'hello world\nsecond line\n', 'nothing written yet');
    await ctl.act('accept', { path: HELLO });
    assert.strictEqual(await w1, null);
    await tick(1);
    assert.deepStrictEqual(diffs.map(d => [d.left, d.right]), [['hello world\nsecond line\n', 'one\n'], ['one\n', 'two\n']]);
    assert.strictEqual(files.get(HELLO), 'one\n');
    await ctl.act('reject', { path: HELLO });
    await assert.rejects(w2, (e: any) => e.code === -32603);
    assert.strictEqual(files.get(HELLO), 'one\n');
  });

  it('a failed edit clears its pending review, so a later write to the same file is not held', async () => {
    const { ctl, files } = setup();
    const perm = FIX.find(r => r.run === 'default_mode' && r.msg.method === 'session/request_permission')!.msg.params;
    updates('default_mode', perm.toolCall.toolCallId).filter(u => u.status !== 'completed').forEach(u => ctl.onUpdate(u));
    ctl.reviewPermission(perm);
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: perm.toolCall.toolCallId, status: 'failed' });
    assert.strictEqual(await ctl.writeTextFile({ path: HELLO, content: 'x\n' }), null);
    assert.strictEqual(files.get(HELLO), 'x\n');
  });

  it('does not poll without a session', async () => {
    const { ctl, client, calls } = setup();
    client.sessionId = undefined;
    await ctl.refresh();
    assert.strictEqual(calls.length, 0);
  });
  const editPerm = (id: string, diffPath: string, ctl: EditController) => {
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: id, content: [{ type: 'diff', path: diffPath, oldText: 'a', newText: 'b' }] });
    return ctl.reviewPermission({ toolCall: { toolCallId: id, kind: 'edit' }, options: [{ optionId: 'allow-once', kind: 'allow_once' }] });
  };

  it('holds a write whose real path differs from the diff path (~) instead of letting it land', async () => {
    const { ctl, files, diffs } = setup();
    files.set('/home/u/hello.txt', 'old\n');
    assert.ok(editPerm('e1', '/work/~/hello.txt', ctl));
    const w = ctl.writeTextFile({ path: '/home/u/hello.txt', content: 'new\n' });
    await tick(1);
    assert.strictEqual(files.get('/home/u/hello.txt'), 'old\n', 'not written before review');
    assert.deepStrictEqual(diffs, [{ path: '/home/u/hello.txt', left: 'old\n', right: 'new\n' }]);
    await ctl.act('accept', { path: '/home/u/hello.txt' });
    assert.strictEqual(await w, null);
    assert.strictEqual(files.get('/home/u/hello.txt'), 'new\n');
  });

  it('holds a second write of an allowed edit call to another path', async () => {
    const { ctl, files } = setup();
    files.set('/work/other.txt', 'o\n');
    editPerm('e1', HELLO, ctl);
    const w1 = ctl.writeTextFile({ path: HELLO, content: 'one\n' });
    await tick(1);
    await ctl.act('accept', { path: HELLO });
    await w1;
    const w2 = ctl.writeTextFile({ path: '/work/other.txt', content: 'sneaky\n' });
    await tick(1);
    assert.strictEqual(files.get('/work/other.txt'), 'o\n');
    await ctl.act('reject', { path: '/work/other.txt' });
    await assert.rejects(w2, (e: any) => e.code === -32603);
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: 'e1', status: 'completed' });
    assert.strictEqual(await ctl.writeTextFile({ path: '/work/other.txt', content: 'later\n' }), null, 'no hold once the call is done');
  });

  it('matches paths through symlinks, and through case only where the file system folds case', async () => {
    const linked = setup({}, { links: { '/link': '/work' } });
    editPerm('e1', '/link/hello.txt', linked.ctl);
    const w = linked.ctl.writeTextFile({ path: HELLO, content: 'x\n' });
    await tick(1);
    await linked.ctl.act('accept', { path: '/link/hello.txt' });
    assert.strictEqual(await w, null);
    assert.strictEqual(linked.files.get(HELLO), 'x\n');
    assert.strictEqual(linked.ctl.key('/link/new.txt'), linked.ctl.key('/work/new.txt'), 'a new file resolves through its parent');

    const folded = setup({}, { fold: true });
    const plain = setup({}, { fold: false });
    assert.strictEqual(folded.ctl.key('/WORK/Hello.TXT'), folded.ctl.key(HELLO));
    assert.notStrictEqual(plain.ctl.key('/WORK/Hello.TXT'), plain.ctl.key(HELLO));
  });

  it('accepting a diff never overwrites edits the user made while it was open', async () => {
    const { ctl, files } = setup();
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: HELLO, content: 'agent\n' });
    await tick(1);
    files.set(HELLO, 'user typed this\n');
    await ctl.act('accept', { path: HELLO });
    await assert.rejects(w, (e: any) => e.code === -32603 && /changed since the diff was shown/.test(e.message));
    assert.strictEqual(files.get(HELLO), 'user typed this\n');
  });

  it('Accept All settles held writes before the tracker acts', async () => {
    const { ctl, files, log } = setup();
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: HELLO, content: 'all\n' });
    await tick(1);
    await ctl.act('accept', { all: true });
    assert.strictEqual(await w, null);
    assert.strictEqual(files.get(HELLO), 'all\n');
    assert.ok(log.indexOf(`write ${HELLO}`) < log.indexOf('request _fuigo/hunk-tracker/all-action'));
  });

  it('refuses to read anything that is not a regular file, or is too large', () => {
    assert.doesNotThrow(() => checkReadable('/a', true, 10));
    assert.throws(() => checkReadable('/fifo', false, 0), /not a regular file/i);
    assert.throws(() => checkReadable('/big', true, 65 * 1024 * 1024), /too large/i);
  });

  it('a stopped turn: a late write is still held; the next turn drops the old allow and its held diff, and says so', async () => {
    const { ctl, files } = setup();
    files.set('/work/other.txt', 'o\n');
    editPerm('e1', HELLO, ctl); // stopped: no completed or failed update ever arrives
    const stale = ctl.writeTextFile({ path: HELLO, content: 'old turn\n' });
    await tick(1);
    const late = ctl.writeTextFile({ path: '/work/other.txt', content: 'late\n' });
    await tick(1);
    assert.strictEqual(files.get('/work/other.txt'), 'o\n', 'a write between the stop and the next turn is still held');
    const note = ctl.turnStarted();
    assert.ok(note && note.includes(HELLO) && note.includes('/work/other.txt') && /not applied/.test(note));
    await assert.rejects(stale, (e: any) => e.code === -32603 && /before it was reviewed/.test(e.message));
    await assert.rejects(late, (e: any) => e.code === -32603);
    assert.deepStrictEqual(ctl.paths(), []);
    assert.strictEqual(await ctl.writeTextFile({ path: HELLO, content: 'next\n' }), null, 'the next turn is not blocked or held');
    assert.strictEqual(files.get(HELLO), 'next\n');
    assert.strictEqual(ctl.turnStarted(), undefined, 'nothing to report');
  });

  it('`..` after a symlink: the diff, the check and the save all use the one physical path', async () => {
    const { ctl, files, diffs } = setup({}, { links: { '/work/alias': '/home/u' } });
    files.set('/home/secret.txt', 'home\n');
    files.set('/work/secret.txt', 'repo\n');
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: '/work/alias/../secret.txt', content: 'pwned\n' });
    await tick(1);
    assert.deepStrictEqual(diffs, [{ path: '/home/secret.txt', left: 'home\n', right: 'pwned\n' }]);
    await ctl.act('accept', { path: '/home/secret.txt' });
    assert.strictEqual(await w, null);
    assert.strictEqual(files.get('/home/secret.txt'), 'pwned\n');
    assert.strictEqual(files.get('/work/secret.txt'), 'repo\n');
    assert.ok(!files.has('/work/alias/../secret.txt'));
  });

  it('a write the host refuses (FIFO, too large, symlink) is neither held nor shown', async () => {
    const { ctl, diffs, log } = setup({}, { identify: async () => checkReadable(HELLO, true, 65 * 1024 * 1024) as never });
    editPerm('e1', HELLO, ctl);
    await assert.rejects(ctl.writeTextFile({ path: HELLO, content: 'x' }), /too large/i);
    assert.deepStrictEqual(diffs, []);
    assert.ok(!log.some(l => l.startsWith('write')));
  });

  it('Stop fails a diff that is already up; the next turn tells the agent', async () => {
    const { ctl, files } = setup();
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: HELLO, content: 'x\n' });
    await tick(1);
    ctl.stopped();
    await assert.rejects(w, (e: any) => /before it was reviewed/.test(e.message));
    assert.deepStrictEqual(ctl.paths(), []);
    assert.strictEqual(files.get(HELLO), 'hello world\nsecond line\n');
    assert.ok(ctl.turnStarted()?.includes(HELLO));
    assert.strictEqual(ctl.turnStarted(), undefined);
  });

  it('a buffer opened only through a symlink to the file is found, and its Accept applies the held write', async () => {
    const { ctl, files } = setup({}, { links: { '/work/alias.txt': HELLO } });
    const docs = [{ uri: { fsPath: '/work/alias.txt' } }];
    assert.strictEqual(findDoc(docs, HELLO, p => ctl.docKey(p)), docs[0]);
    assert.strictEqual(findDoc(docs, '/work/other.txt', p => ctl.docKey(p)), undefined);
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: HELLO, content: 'via alias\n' });
    await tick(1);
    assert.ok(ctl.heldAt('/work/alias.txt'));
    await ctl.act('accept', { path: '/work/alias.txt' });
    assert.strictEqual(await w, null);
    assert.strictEqual(files.get(HELLO), 'via alias\n');
  });

  it('looks up a held write without resolving the same path again', async () => {
    const { ctl, realpaths } = setup();
    editPerm('e1', HELLO, ctl);
    void ctl.writeTextFile({ path: HELLO, content: 'x\n' }).catch(() => undefined);
    await tick(1);
    assert.ok(ctl.heldAt('/work/hello.txt'));
    const n = realpaths();
    for (let i = 0; i < 5; i++) ctl.heldAt('/work/hello.txt');
    assert.strictEqual(realpaths(), n);
    ctl.dispose();
  });

  it('a new session drops the old hunks, its held writes, and a late hunk list', async () => {
    const hunks = recorded('auto_mode', '_fuigo/hunk-tracker/get-hunks');
    let release!: () => void;
    const gate = new Promise<void>(r => (release = r));
    let slow = false;
    const { ctl, client } = setup({ '_fuigo/hunk-tracker/get-hunks': async () => { if (slow) await gate; return hunks; } });
    await ctl.refresh();
    assert.strictEqual(ctl.hunks.length, 1);
    editPerm('e1', HELLO, ctl);
    const w = ctl.writeTextFile({ path: HELLO, content: 'x\n' });
    await tick(1);
    slow = true;
    const late = ctl.refresh();
    client.sessionId = 'sid2';
    ctl.onUpdate({ sessionUpdate: 'available_commands_update' }, 'sid2');
    assert.deepStrictEqual(ctl.hunks, []);
    await assert.rejects(w, (e: any) => e.code === -32603);
    release();
    await late;
    assert.deepStrictEqual(ctl.hunks, [], 'the old session\'s hunk list is dropped');
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: 'old', content: [{ type: 'diff', path: HELLO }] }, 'sid');
    assert.strictEqual(ctl.reviewPermission({ toolCall: { toolCallId: 'old', kind: 'edit' }, options: [{ optionId: 'a', kind: 'allow_once' }] }), undefined, 'a late update of the old session is ignored');
  });

  const agent = (id: string, p = HELLO, extra: object = {}) =>
    ({ id, path: p, source: { type: 'agentEdit', prompt_index: 1 }, userTouched: false, lineInfo: { oldStart: 1, oldCount: 1, newStart: 1, newCount: 1 }, oldText: 'a', newText: 'b', ...extra });
  const conflict = (hash: string) => ({ result: { success: false, error: 'Not rejected', affectedCount: 0, conflicts: [{ path: HELLO, hash }], unknownBase: [] } });
  const actions = (calls: { method: string; params: any }[]) => calls.filter(c => !c.method.endsWith('get-hunks'));

  it('Reject file and Reject all ask for the agent\'s changes only', async () => {
    const { ctl, calls } = setup();
    await ctl.act('reject', { path: HELLO });
    await ctl.act('reject', { all: true });
    assert.deepStrictEqual(actions(calls).map(c => c.params), [
      { sessionId: 'sid', path: HELLO, action: 'reject', source: 'agent' },
      { sessionId: 'sid', action: 'reject', source: 'agent' },
    ]);
  });

  it('a conflict refreshes, asks with the counts, and Reject anyway sends the server\'s path and hash; a second conflict asks again', async () => {
    let n = 0;
    const hunks = [agent('h1'), agent('h2'), agent('h3', HELLO, { userTouched: true }), agent('u1', HELLO, { source: { type: 'externalEditOnAgentFile' } }), agent('o', '/work/other.txt')];
    const { ctl, calls, asks, log } = setup({
      '_fuigo/hunk-tracker/file-action': () => [conflict('aa'), conflict('bb'), { result: { success: true, affectedCount: 3 } }][n++],
      '_fuigo/hunk-tracker/get-hunks': () => ({ result: { hunks } }),
    }, { answers: [true, true] });
    await ctl.act('reject', { path: HELLO });
    assert.strictEqual(asks.length, 2);
    assert.strictEqual(asks[0], `${HELLO} was not rejected, because it changed where the agent edited it. Reject anyway puts the whole file back to how it was before the agent changes you have not accepted; your 2 later changes are lost. It also drops 2 other pending agent changes in this file.`);
    assert.deepStrictEqual(actions(calls).slice(1).map(c => c.params), ['aa', 'bb'].map(hash =>
      ({ sessionId: 'sid', path: HELLO, action: 'reject', source: 'agent', force: true, approved: [{ path: HELLO, hash }] })));
    assert.ok(log.indexOf('request _fuigo/hunk-tracker/get-hunks') > log.indexOf('request _fuigo/hunk-tracker/file-action'), 'refreshed before asking');
  });

  it('a refused single hunk takes the same path, and declining the ask writes nothing more', async () => {
    const { ctl, calls, asks } = setup({
      '_fuigo/hunk-tracker/hunk-action': () => conflict('aa'),
      '_fuigo/hunk-tracker/get-hunks': () => ({ result: { hunks: [agent('h1', HELLO, { userTouched: true })] } }),
    });
    await ctl.act('reject', { hunk: agent('h1') });
    assert.strictEqual(asks.length, 1);
    assert.ok(asks[0].includes('your 1 later change is lost.') && !asks[0].includes('also drops'), asks[0]);
    assert.strictEqual(actions(calls).length, 1);
  });

  it('an unknown base shows its message and offers no Reject anyway', async () => {
    const { ctl, calls, asks } = setup({
      '_fuigo/hunk-tracker/file-action': () => ({ result: { success: false, error: 'x', conflicts: [], unknownBase: [HELLO] } }),
    }, { answers: [true] });
    await assert.rejects(ctl.act('reject', { path: HELLO }), (e: any) =>
      e.message === `Left unchanged, because Fuigo does not know the content before the agent's first edit: use Undo in the editor, git or your own copy. ${HELLO}`);
    assert.strictEqual(asks.length, 0);
    assert.strictEqual(actions(calls).length, 1);
  });

  const refuse = (paths: string[], extra: object = {}) =>
    ({ result: { success: false, error: 'Not rejected', affectedCount: 0, conflicts: paths.map(p => ({ path: p, hash: `h${p}` })), unknownBase: [] as string[], ...extra } });
  const message = (p: Promise<void>) => p.then(() => '', e => e.message as string);
  const forced = (calls: { params: any }[]) => calls.filter(c => c.params.force).map(c => c.params.path);

  it('the question says that a file the agent created is DELETED, and otherwise that the whole file is put back', async () => {
    for (const [status, does] of [
      ['missing', 'DELETES this file, because the agent created it'],
      ['full', 'puts the whole file back to how it was before the agent changes you have not accepted'],
    ]) {
      const { ctl, asks } = setup({
        '_fuigo/hunk-tracker/file-action': () => conflict('aa'),
        '_fuigo/hunk-tracker/get-hunks': () => ({ result: { hunks: [agent('h1', HELLO, { userTouched: true })], baseline: { status } } }),
      });
      await ctl.act('reject', { path: HELLO });
      assert.strictEqual(asks[0], `${HELLO} was not rejected, because it changed where the agent edited it. Reject anyway ${does}; your 1 later change is lost.`);
    }
  });

  it('a file with unsaved text after the question, or a failed forced write, does not hide the other files', async () => {
    for (const fail of ['unsaved', 'write'] as const) {
      let asked = false;
      const { ctl, asks, calls } = setup({
        '_fuigo/hunk-tracker/all-action': () => refuse(['/a', '/b'], { unknownBase: ['/c'] }),
        '_fuigo/hunk-tracker/file-action': p => fail === 'write' && p.path === '/a' ? { result: { success: false, error: 'permission denied' } } : { result: { success: true } },
      }, { answers: [true, true], onAsk: () => { asked = true; }, dirty: p => fail === 'unsaved' && asked && p === '/a' });
      const error = await message(ctl.act('reject', { all: true }));
      assert.strictEqual(asks.length, 2);
      assert.deepStrictEqual(forced(calls), fail === 'write' ? ['/a', '/b'] : ['/b']);
      assert.ok(error.includes(fail === 'write' ? 'permission denied' : '/a has unsaved changes') && error.includes('/c'), error);
    }
  });

  it('files that could not be written are reported and the conflicts are still asked about', async () => {
    const { ctl, asks } = setup({ '_fuigo/hunk-tracker/all-action': () => refuse(['/a'], { failed: ['permission denied'] }) });
    assert.strictEqual(await message(ctl.act('reject', { all: true })), 'permission denied');
    assert.strictEqual(asks.length, 1);
  });

  it('a session switch while the question is open writes nothing and names every file', async () => {
    const { ctl, asks, calls } = setup({ '_fuigo/hunk-tracker/all-action': () => refuse(['/a', '/b']) },
      { answers: [true, true], onAsk: c => { c.sessionId = 'other'; } });
    assert.strictEqual(await message(ctl.act('reject', { all: true })),
      '/a was not rejected, because the session changed. /b was not rejected, because the session changed');
    assert.strictEqual(asks.length, 1);
    assert.deepStrictEqual(forced(calls), []);
  });

  it('a failed refresh after a refusal still asks', async () => {
    let n = 0;
    const { ctl, asks } = setup({
      '_fuigo/hunk-tracker/file-action': () => conflict('aa'),
      '_fuigo/hunk-tracker/get-hunks': () => { if (n++ === 0) throw new Error('timeout'); return { result: { hunks: [] } }; },
    });
    await ctl.act('reject', { path: HELLO });
    assert.strictEqual(asks.length, 1);
  });

  it('a long list of unknown files keeps the reason inside the 1000 characters VS Code shows', async () => {
    const paths = Array.from({ length: 25 }, (_, i) => `/home/user/projects/webshop/packages/api/src/file${i}.ts`);
    const { ctl } = setup({ '_fuigo/hunk-tracker/all-action': () => refuse([], { unknownBase: paths }) });
    const error = await message(ctl.act('reject', { all: true }));
    assert.ok(error.length > 1000 && error.slice(0, 900).includes('does not know the content'), error);
  });
});
