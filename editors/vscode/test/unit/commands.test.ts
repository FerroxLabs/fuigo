import * as assert from 'assert';
import { registerFuigoCommands, FIX_COMMAND, RESOLVE_CONFLICTS_COMMAND, REVIEW_COMMAND, MAX_CONFLICT_FILES } from '../../src/commands';
import type { VsLike } from '../../src/context/types';

const uri = (p: string) => ({ fsPath: p, scheme: 'file', toString: () => p });
const P = (line: number, character: number) => ({ line, character });

function setup(over: { sel?: any; diags?: any[]; files?: string[]; noEditor?: boolean } = {}) {
  const cmds = new Map<string, (...a: any[]) => unknown>();
  const sent: string[] = [];
  const msgs: string[] = [];
  let opened = 0;
  const sel = over.sel ?? { start: P(4, 2), end: P(4, 2), isEmpty: true };
  const vs = {
    window: {
      activeTextEditor: over.noEditor ? undefined : { selection: sel, document: { uri: uri('/w/a.ts'), languageId: 'typescript', isDirty: false, getText: () => 'let x = 1;' } },
      tabGroups: { all: [] }, showInformationMessage: (m: string) => { msgs.push(m); },
    },
    workspace: { workspaceFolders: [], asRelativePath: (p: any) => String(p.fsPath).replace('/w/', '') },
    languages: { getDiagnostics: () => over.diags ?? [] },
    commands: { registerCommand: (id: string, cb: any) => { cmds.set(id, cb); return { dispose() {} }; } },
    Uri: { file: uri },
  } as unknown as VsLike;
  const ctx = { subscriptions: [] as any[] };
  registerFuigoCommands(ctx, { send: async (t) => { sent.push(t); }, conflictedFiles: async () => over.files ?? [], openEdits: async () => { opened++; } }, vs);
  return { cmds, sent, msgs, ctx, opened: () => opened };
}
const d = (line: number, message: string, severity = 0) => ({ range: { start: P(line, 0), end: P(line, 5) }, message, severity, source: 'ts' });

describe('T8 VS Code commands', () => {
  it('registers three commands', () => {
    const f = setup();
    assert.deepStrictEqual([...f.cmds.keys()], [FIX_COMMAND, RESOLVE_CONFLICTS_COMMAND, REVIEW_COMMAND]);
    assert.strictEqual(f.ctx.subscriptions.length, 3);
  });

  it('Fix with Fuigo sends only diagnostics under the cursor, plus the selection', async () => {
    const f = setup({ diags: [[uri('/w/a.ts'), [d(4, 'bad type'), d(20, 'far away')]], [uri('/w/b.ts'), [d(4, 'other file')]]],
      sel: { start: P(3, 0), end: P(5, 2), isEmpty: false } });
    await f.cmds.get(FIX_COMMAND)!();
    assert.strictEqual(f.sent.length, 1);
    assert.match(f.sent[0], /a\.ts/);
    assert.match(f.sent[0], /bad type/);
    assert.match(f.sent[0], /let x = 1;/);
    assert.doesNotMatch(f.sent[0], /far away|other file/);
  });

  it('Fix with Fuigo says so and sends nothing when there is no problem or no editor', async () => {
    const a = setup();
    await a.cmds.get(FIX_COMMAND)!();
    const b = setup({ noEditor: true });
    await b.cmds.get(FIX_COMMAND)!();
    assert.deepStrictEqual([a.sent, b.sent], [[], []]);
    assert.strictEqual(a.msgs.length + b.msgs.length, 2);
  });

  it('Resolve merge conflicts sends the file list, capped', async () => {
    const files = Array.from({ length: MAX_CONFLICT_FILES + 3 }, (_, i) => `f${i}.rs`);
    const f = setup({ files });
    await f.cmds.get(RESOLVE_CONFLICTS_COMMAND)!();
    assert.match(f.sent[0], /- f0\.rs/);
    assert.match(f.sent[0], /3 more not listed/);
    const none = setup();
    await none.cmds.get(RESOLVE_CONFLICTS_COMMAND)!();
    assert.deepStrictEqual(none.sent, []);
  });

  it('Review session changes opens the edits view and sends nothing', async () => {
    const f = setup();
    await f.cmds.get(REVIEW_COMMAND)!();
    assert.strictEqual(f.opened(), 1);
    assert.deepStrictEqual(f.sent, []);
  });
});
