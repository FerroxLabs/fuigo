// The edit write path inside a real VS Code (no agent): one writer (the checked fd), and no keystroke lost to an edit.
import * as assert from 'assert';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as vscode from 'vscode';
import type { EditController } from '../../../src/edits/controller';

const sleep = (ms: number) => new Promise(r => setTimeout(r, ms));
async function until(what: string, ok: () => boolean, ms = 10000): Promise<void> {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(50)) if (ok()) return;
  throw new Error('timed out waiting for ' + what);
}

describe('edit write path in the extension host', () => {
  const ws = vscode.workspace.workspaceFolders![0].uri.fsPath;
  let ctl: EditController;
  let n = 0;

  before(async () => {
    ctl = (await vscode.extensions.getExtension('ferroxlabs.fuigo')!.activate()).edits;
  });
  afterEach(() => vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor'));

  async function open(text: string, dirty: string | undefined) {
    const f = path.join(ws, `f${++n}.txt`);
    fs.writeFileSync(f, text);
    const doc = await vscode.workspace.openTextDocument(f);
    const ed = await vscode.window.showTextDocument(doc);
    if (dirty) assert.ok(await ed.edit(e => e.insert(new vscode.Position(0, 0), dirty)));
    return { f, doc, ed };
  }

  /** Hold the next write of `f` in a diff, as an allow-once edit call does. */
  function review(f: string) {
    const id = `e${n}`;
    ctl.onUpdate({ sessionUpdate: 'tool_call_update', toolCallId: id, content: [{ type: 'diff', path: f, oldText: '', newText: '' }] });
    assert.ok(ctl.reviewPermission({ toolCall: { toolCallId: id, kind: 'edit' }, options: [{ optionId: 'a', kind: 'allow_once' }] }));
  }

  // Grok R3 #2: does an edit built before a keystroke lands still apply over it? Settled on the real API.
  for (const how of ['extension edit', 'type command'] as const) {
    it(`applyEdit refuses a whole-buffer replace when the buffer moved after its version was read (${how})`, async () => {
      const { doc, ed } = await open('one\ntwo\n', 'D');
      const v = doc.version;
      const typed =
        how === 'extension edit' ? ed.edit(e => e.insert(new vscode.Position(1, 0), 'K')) : vscode.commands.executeCommand('type', { text: 'K' });
      assert.strictEqual(doc.version, v, 'the extension host has not seen the keystroke yet');
      const edit = new vscode.WorkspaceEdit();
      edit.replace(doc.uri, new vscode.Range(0, 0, doc.lineCount, 0), 'AGENT\n');
      const applied = await vscode.workspace.applyEdit(edit);
      await typed;
      assert.strictEqual(applied, false);
      assert.strictEqual(doc.getText(), how === 'extension edit' ? 'Done\nKtwo\n' : 'DKone\ntwo\n', 'the keystroke is kept');
    });
  }

  it('Accept on a dirty buffer: a keystroke during the accept fails it and is kept; nothing is saved', async () => {
    const { f, doc } = await open('one\n', 'D');
    review(f);
    const w = ctl.writeTextFile({ path: f, content: 'AGENT\n' });
    await until('held diff', () => !!ctl.heldAt(f));
    // The diff editor is in front now, so the keystroke is an edit of the document, sent before the accept and not awaited.
    const key = new vscode.WorkspaceEdit();
    key.insert(doc.uri, new vscode.Position(0, 0), 'K');
    const typed = vscode.workspace.applyEdit(key);
    await ctl.act('accept', { path: f });
    await assert.rejects(w, /changed since the diff was shown/);
    assert.ok(await typed);
    assert.strictEqual(doc.getText(), 'KDone\n');
    assert.strictEqual(fs.readFileSync(f, 'utf8'), 'one\n');
  });

  it('Accept on a dirty buffer: the edit goes into the buffer unsaved, disk is unchanged, and the call says so', async () => {
    const { f, doc } = await open('one\n', 'D');
    review(f);
    const w = ctl.writeTextFile({ path: f, content: 'AGENT\n' });
    await until('held diff', () => !!ctl.heldAt(f));
    await ctl.act('accept', { path: f });
    await assert.rejects(w, /in the editor but not saved/);
    assert.strictEqual(doc.getText(), 'AGENT\n');
    assert.ok(doc.isDirty);
    assert.strictEqual(fs.readFileSync(f, 'utf8'), 'one\n');
    assert.strictEqual((await ctl.readTextFile({ path: f })).content, 'AGENT\n', 'the agent reads the buffer');
  });

  it('Accept on a clean buffer writes through the fd in place; the agent reads it at once and the buffer reloads clean', async () => {
    const { f, doc } = await open('one\n', undefined);
    const ino = fs.statSync(f).ino;
    review(f);
    const w = ctl.writeTextFile({ path: f, content: 'AGENT\n' });
    await until('held diff', () => !!ctl.heldAt(f));
    await ctl.act('accept', { path: f });
    assert.strictEqual(await w, null);
    assert.strictEqual(fs.readFileSync(f, 'utf8'), 'AGENT\n');
    assert.strictEqual(fs.statSync(f).ino, ino);
    assert.strictEqual((await ctl.readTextFile({ path: f })).content, 'AGENT\n', 'before the buffer has reloaded');
    await until('buffer reload', () => doc.getText() === 'AGENT\n');
    assert.ok(!doc.isDirty);
  });

  it('Reject of a tracked hunk refuses a dirty buffer instead of saving it', async () => {
    const { f, doc } = await open('one\n', 'D');
    await assert.rejects(ctl.act('reject', { path: f }), /unsaved changes; save it, then reject/);
    assert.ok(doc.isDirty);
    assert.strictEqual(fs.readFileSync(f, 'utf8'), 'one\n');
  });
});
