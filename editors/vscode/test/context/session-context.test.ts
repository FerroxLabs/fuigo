import * as assert from 'assert';
import { addPending, clearPendingContext, getPendingContext } from '../../src/context/pending';
import { TOOLS } from '../../src/context/tools';

const uri = (fsPath: string) => ({ fsPath, scheme: 'file', toString: () => `file://${fsPath}` });
const P = (line: number, character: number) => ({ line, character });
const diag = { severity: 0, range: { start: P(0, 0), end: P(0, 1) }, message: 'boom' };

describe('V8: ide_get_diagnostics path matching on Windows paths', () => {
  const run = (root: string, diagPath: string, arg: string) => {
    const vs: any = { workspace: { workspaceFolders: [{ name: 'w', uri: uri(root) }] }, languages: { getDiagnostics: () => [[uri(diagPath), [diag]]] } };
    return (TOOLS.find((t) => t.name === 'ide_get_diagnostics')!.run(vs, { path: arg }) as any).files.length;
  };
  it('matches across separators and drive-letter case', () => {
    assert.strictEqual(run('c:\\w', 'c:\\w\\src\\a.ts', 'C:/w/src/a.ts'), 1, 'absolute, other case and separators');
    assert.strictEqual(run('c:\\w', 'c:\\w\\src\\a.ts', 'src\\a.ts'), 1, 'relative with backslashes');
    assert.strictEqual(run('C:\\w', 'c:\\w\\src\\a.ts', 'src/a.ts'), 1, 'relative, root with upper-case drive');
    assert.strictEqual(run('c:\\w', 'c:\\w\\src\\a.ts', 'src\\..\\src\\a.ts'), 1, 'dot segments');
  });
  it('still tells files apart', () => {
    assert.strictEqual(run('c:\\w', 'c:\\w\\src\\a.ts', 'src\\b.ts'), 0);
    assert.strictEqual(run('/w', '/w/a.ts', '/w/a.ts'), 1);
    assert.strictEqual(run('/w', '/w/A.ts', '/w/a.ts'), 0, 'POSIX paths stay case-sensitive');
  });
});

describe('V9: the same selection is queued once', () => {
  beforeEach(clearPendingContext);
  const item = { path: '/w/a.ts', relPath: 'a.ts', startLine: 1, endLine: 2, languageId: 'typescript', text: 'x' };
  it('skips an entry with the same path, range and text', () => {
    addPending(item); addPending({ ...item });
    assert.strictEqual(getPendingContext().length, 1);
    addPending({ ...item, text: 'y' }); addPending({ ...item, endLine: 3 }); addPending({ ...item, path: '/w/b.ts' });
    assert.strictEqual(getPendingContext().length, 4);
  });
});

describe('V13: the IDE server name survives a reload', () => {
  const MCP = require.resolve('../../src/context/mcp');
  // eslint-disable-next-line @typescript-eslint/no-require-imports -- a fresh module instance stands in for one activation
  const activate = (): typeof import('../../src/context/mcp') => { delete require.cache[MCP]; return require(MCP); };
  it('two activations draw different names; pinned to the stored name they agree, and the tool names follow', () => {
    const first = activate(); const second = activate();
    assert.notStrictEqual(first.IDE_SERVER_NAME, second.IDE_SERVER_NAME, 'unpinned: a reload renames every tool');
    let saved: string | undefined;
    const store = { get: () => saved, set: (v: string) => { saved = v; } };
    first.pinIdeServerName(store);
    assert.strictEqual(saved, first.IDE_SERVER_NAME, 'first run stores its own name');
    second.pinIdeServerName(store);
    assert.strictEqual(second.IDE_SERVER_NAME, first.IDE_SERVER_NAME);
    assert.ok(second.IDE_TOOL_NAMES.length === 4 && second.IDE_TOOL_NAMES.every((n) => n.startsWith(`${first.IDE_SERVER_NAME}__`)));
  });
  it('ignores a stored value that is not one of our names', () => {
    const m = activate(); const before = m.IDE_SERVER_NAME; let saved: string | undefined = 'ide';
    m.pinIdeServerName({ get: () => saved, set: (v) => { saved = v; } });
    assert.deepStrictEqual([m.IDE_SERVER_NAME, saved], [before, before]);
  });
});
