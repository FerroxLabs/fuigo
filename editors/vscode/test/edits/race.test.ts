// Grok R2 scenarios against real files: what the diff showed must be the file that is saved, or the save fails.
import * as assert from 'assert';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { execFileSync } from 'child_process';
import { EditController, EditHost, applyToDoc } from '../../src/edits/controller';
import { identify, readRegular, writeChecked } from '../../src/edits/disk';

const tick = (ms = 5) => new Promise(r => setTimeout(r, ms));
/** Until the write is held in a diff, so a loaded box cannot make the accept miss it. */
async function held(ctl: EditController): Promise<void> {
  for (let i = 0; i < 400 && !ctl.paths().length; i++) await tick();
  assert.ok(ctl.paths().length, 'the write was never held');
}
// Symlinks need privileges on Windows and FIFOs do not exist there.
const posix = process.platform === 'win32' ? it.skip : it;

function setup() {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'fuigo-race-')));
  const repo = path.join(dir, 'repo');
  const outside = path.join(dir, 'outside');
  fs.mkdirSync(repo);
  fs.mkdirSync(outside);
  const diffs: string[] = [];
  const host: EditHost = {
    readText: readRegular,
    identify,
    version: () => undefined,
    realpath: p => fs.realpathSync.native(p),
    writeText: writeChecked,
    requireSaved: async () => {},
    confirmRejectAnyway: async () => false,
    openDiff: p => diffs.push(p),
    changed: () => {},
  };
  const client = { sessionId: 'sid', request: async () => ({ result: { success: true, hunks: [] } }), notify() {}, onSessionUpdate: () => ({ dispose() {} }), onRequest: () => ({ dispose() {} }) };
  const ctl = new EditController(client as any, host, 5, false);
  ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: 'e1', content: [{ type: 'diff', path: path.join(repo, 'x'), oldText: 'a', newText: 'b' }] });
  assert.ok(ctl.reviewPermission({ toolCall: { toolCallId: 'e1', kind: 'edit' }, options: [{ optionId: 'allow-once', kind: 'allow_once' }] }));
  const done = () => fs.rmSync(dir, { recursive: true, force: true });
  return { ctl, repo, outside, diffs, done };
}

describe('write path: review then save by file identity', () => {
  posix('refuses a dangling symlink to an outside path, with no diff, and creates nothing outside', async () => {
    const { ctl, repo, outside, diffs, done } = setup();
    const link = path.join(repo, 'link');
    fs.symlinkSync(path.join(outside, 'authorized_keys'), link);
    await assert.rejects(ctl.writeTextFile({ path: link, content: 'ssh-ed25519 AAAA\n' }), (e: any) => e.message === `${link} is a symbolic link; write to its target path instead`);
    assert.deepStrictEqual(diffs, []);
    assert.ok(!fs.existsSync(path.join(outside, 'authorized_keys')));
    done();
  });

  posix('fails the save when the file is swapped for a symlink to another file with equal bytes', async () => {
    const { ctl, repo, outside, done } = setup();
    const file = path.join(repo, 'secret.txt');
    const other = path.join(outside, 'other.txt');
    fs.writeFileSync(file, 'safe\n');
    fs.writeFileSync(other, 'safe\n');
    const w = ctl.writeTextFile({ path: file, content: 'pwned\n' });
    await held(ctl);
    fs.unlinkSync(file);
    fs.symlinkSync(other, file);
    await ctl.act('accept', { path: file });
    await assert.rejects(w, /changed since the diff was shown/);
    assert.strictEqual(fs.readFileSync(other, 'utf8'), 'safe\n');
    done();
  });

  posix('fails the save, without hanging, when a FIFO is swapped in during review', async () => {
    const { ctl, repo, done } = setup();
    const file = path.join(repo, 'a.txt');
    fs.writeFileSync(file, 'safe\n');
    const w = ctl.writeTextFile({ path: file, content: 'pwned\n' });
    await held(ctl);
    fs.unlinkSync(file);
    execFileSync('mkfifo', [file]);
    await ctl.act('accept', { path: file });
    await assert.rejects(w, /changed since the diff was shown/);
    done();
  });

  it('fails the save when the new file appears between review and save, even empty', async () => {
    const { ctl, repo, done } = setup();
    const file = path.join(repo, 'new.txt');
    const w = ctl.writeTextFile({ path: file, content: 'agent\n' });
    await held(ctl);
    fs.writeFileSync(file, '');
    await ctl.act('accept', { path: file });
    await assert.rejects(w, /changed since the diff was shown/);
    assert.strictEqual(fs.readFileSync(file, 'utf8'), '');
    done();
  });

  posix('fails the save of a new file when its folder is swapped for a link during review', async () => {
    const { ctl, repo, outside, done } = setup();
    const file = path.join(repo, 'sub', 'new.txt');
    const w = ctl.writeTextFile({ path: file, content: 'agent\n' });
    await held(ctl);
    fs.symlinkSync(outside, path.join(repo, 'sub'));
    await ctl.act('accept', { all: true }); // by path would look the file up through the new link and not find it
    await assert.rejects(w, /changed since the diff was shown/);
    assert.ok(!fs.existsSync(path.join(outside, 'new.txt')));
    done();
  });

  it('accept writes the reviewed file in place (same inode) and creates a new one', async () => {
    const { ctl, repo, done } = setup();
    const file = path.join(repo, 'a.txt');
    fs.writeFileSync(file, 'a long original line\n');
    const ino = fs.statSync(file).ino;
    const w = ctl.writeTextFile({ path: file, content: 'short\n' });
    await held(ctl);
    await ctl.act('accept', { path: file });
    assert.strictEqual(await w, null);
    assert.strictEqual(fs.readFileSync(file, 'utf8'), 'short\n');
    assert.strictEqual(fs.statSync(file).ino, ino);
    const fresh = path.join(repo, 'sub', 'new.txt');
    const w2 = ctl.writeTextFile({ path: fresh, content: 'n\n' });
    await held(ctl);
    await ctl.act('accept', { path: fresh });
    assert.strictEqual(await w2, null);
    assert.strictEqual(fs.readFileSync(fresh, 'utf8'), 'n\n');
    done();
  });

  posix('an unheld write also refuses a symlink and a FIFO', async () => {
    const { ctl, repo, outside, done } = setup();
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: 'e1', status: 'failed' });
    const link = path.join(repo, 'link');
    fs.symlinkSync(path.join(outside, 't.txt'), link);
    await assert.rejects(ctl.writeTextFile({ path: link, content: 'x' }), /symbolic link/);
    assert.ok(!fs.existsSync(path.join(outside, 't.txt')));
    const fifo = path.join(repo, 'pipe');
    execFileSync('mkfifo', [fifo]);
    await assert.rejects(ctl.writeTextFile({ path: fifo, content: 'x' }), /not a regular file/i);
    await assert.rejects(ctl.readTextFile({ path: fifo }), /not a regular file/i);
    done();
  });
});

describe('a write that does not finish leaves the old bytes', () => {
  /** Fails the first fd write: it throws ENOSPC, or reports 0 bytes written. Later writes (the restore) go through. */
  async function failFirstWrite<T>(how: 'throw' | 'zero', run: () => Promise<T>): Promise<T> {
    const probe = await fs.promises.open(__filename, 'r');
    const proto = Object.getPrototypeOf(probe);
    await probe.close();
    const write = proto.write;
    let n = 0;
    proto.write = function (this: unknown, ...a: unknown[]) {
      if (n++) return write.apply(this, a);
      return how === 'throw' ? Promise.reject(Object.assign(new Error('ENOSPC: no space left on device, write'), { code: 'ENOSPC' })) : Promise.resolve({ bytesWritten: 0, buffer: a[0] });
    };
    try {
      return await run();
    } finally {
      proto.write = write;
    }
  }
  for (const how of ['throw', 'zero'] as const) {
    it(`restores the reviewed file when the write ${how === 'throw' ? 'fails' : 'writes nothing'}`, async () => {
      const { repo, done } = setup();
      const file = path.join(repo, 'a.txt');
      fs.writeFileSync(file, 'the user text\n');
      const ident = await identify(file);
      await assert.rejects(failFirstWrite(how, () => writeChecked(file, 'agent\n', { ident, text: 'the user text\n' })));
      assert.strictEqual(fs.readFileSync(file, 'utf8'), 'the user text\n');
      done();
    });
  }
  it('removes a new file whose write failed', async () => {
    const { repo, done } = setup();
    const file = path.join(repo, 'new.txt');
    await assert.rejects(failFirstWrite('throw', () => writeChecked(file, 'agent\n', { ident: 'absent' })), /ENOSPC/);
    assert.ok(!fs.existsSync(file));
    done();
  });
});

describe('physical path', () => {
  // Template strings, not path.join: join would drop the `..` before physical() sees it.
  posix('`missing/..` and a dangling `link/..` resolve without overflowing the stack', () => {
    const { ctl, repo, outside, done } = setup();
    fs.symlinkSync(path.join(outside, 'nothere'), path.join(repo, 'link'));
    assert.strictEqual(ctl.physical(`${repo}/missing/../a.txt`), path.join(repo, 'a.txt'));
    assert.strictEqual(ctl.physical(`${repo}/link/../a.txt`), path.join(repo, 'a.txt'));
    assert.strictEqual(ctl.physical(`${repo}/missing/.`), path.join(repo, 'missing'));
    done();
  });
});

describe('encoding and line endings survive a save', () => {
  it('keeps a UTF-8 BOM and CRLF line endings', async () => {
    const { ctl, repo, done } = setup();
    const file = path.join(repo, 'bom.txt');
    fs.writeFileSync(file, Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from('a\r\nb\r\n')]));
    assert.strictEqual(await ctl.readTextFile({ path: file }).then(r => r.content), 'a\r\nb\r\n', 'the agent sees the text without the BOM');
    const w = ctl.writeTextFile({ path: file, content: 'a\r\nc\r\n' });
    await held(ctl);
    await ctl.act('accept', { path: file });
    assert.strictEqual(await w, null);
    assert.deepStrictEqual(fs.readFileSync(file), Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from('a\r\nc\r\n')]));
    done();
  });
});

describe('open buffer: no keystroke is lost', () => {
  const exp = { ident: 'absent' as const, text: 'before\n', version: 3 };
  it('fails when the document version moved since the diff was shown, even with the same text', async () => {
    let applied = 0;
    const doc = { version: 4, getText: () => 'before\n' };
    await assert.rejects(applyToDoc(doc, '/f', exp, async () => (applied++, true)), /changed since the diff was shown/);
    assert.strictEqual(applied, 0);
  });
  it('fails when a keystroke lands between the check and the edit (VS Code refuses the edit)', async () => {
    const doc = { version: 3, getText: () => 'before\n' };
    await assert.rejects(applyToDoc(doc, '/f', exp, async () => { doc.version++; return false; }), /changed since the diff was shown/);
  });
  it('applies when nothing moved', async () => {
    let applied = 0;
    await applyToDoc({ version: 3, getText: () => 'before\n' }, '/f', exp, async () => (applied++, true));
    assert.strictEqual(applied, 1);
  });
});
