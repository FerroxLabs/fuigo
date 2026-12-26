// Edit state and protocol logic, kept free of the vscode runtime so it unit-tests with a fake client and host.
import * as nodePath from 'path';
import type { FuigoClient } from '../acp/types';

export interface Hunk {
  id: string;
  path: string;
  lineInfo: { oldStart: number; oldCount: number; newStart: number; newCount: number };
  oldText: string | null;
  newText: string;
  source?: { type: string };
  userTouched?: boolean;
}

/** A file a reject left unchanged, as the server reported it; echoed back verbatim to force it. */
interface Conflict {
  path: string;
  hash: string;
}

export interface HeldWrite {
  /** The path the agent writes, for reading, writing and display; the held map's key is its canonical form. */
  path: string;
  before: string;
  content: string;
  /** true accepts, false rejects, 'stale' drops a write left from a turn that has ended. */
  resolve: (accepted: boolean | 'stale') => void;
  /** Settles once the write has landed or failed. */
  settled: Promise<void>;
}

/** A file pinned when its diff is shown (lstat, never following the final component), or 'absent' for a new file. */
export type Ident = { dev: bigint; ino: bigint; size: bigint; mtimeNs: bigint } | 'absent';

/** What a save must still find: this file, and (when given) this text and this editor buffer version. */
export interface Expected {
  ident: Ident;
  text?: string;
  version?: number;
}

/** What the controller needs from the editor. index.ts implements it with the VS Code API. */
export interface EditHost {
  /** The open buffer's text when it has unsaved changes, else disk; undefined when the file does not exist. */
  readText(path: string): Promise<string | undefined>;
  /**
   * Write only into the file `expected` pins, through one fd; the extension never saves a buffer. A clean open buffer
   * reloads from disk. A dirty one gets the edit in the buffer, unsaved, and the call fails with UNSAVED_MESSAGE.
   * Fails with CHANGED_MESSAGE when the file, its text or the buffer version moved.
   */
  writeText(path: string, content: string, expected: Expected): Promise<void>;
  /** Before a tracker reject (it writes disk itself): fail on a buffer with unsaved changes, which the extension never saves. */
  requireSaved(path: string): Promise<void>;
  /** Modal ask; true only when the user picks "Reject anyway". */
  confirmRejectAnyway(message: string): Promise<boolean>;
  /** Real path with symlinks resolved; throws when the path does not exist. */
  realpath(path: string): string;
  /** Identity of the final component without following it; throws on a symlink, a non-regular file or one over the cap. */
  identify(path: string): Promise<Ident>;
  /** Version of the open editor buffer, undefined when the file is not open. */
  version(path: string): number | undefined;
  /** Native diff: left text against `right`, or against the real file when `right` is undefined. */
  openDiff(path: string, left: string, right?: string): void;
  changed(): void;
}

export type Action = 'accept' | 'reject';
export type Target = { hunk: Hunk } | { path: string } | { all: true };

const HT = '_fuigo/hunk-tracker/';

/** Case-insensitive by default on these platforms. */
const FOLD_CASE = process.platform === 'win32' || process.platform === 'darwin';

export const MAX_READ_BYTES = 64 * 1024 * 1024;

export const CHANGED_MESSAGE = (path: string) =>
  `The file changed since the diff was shown, so the edit was not applied; read ${path} again`;

export const UNSAVED_MESSAGE = (path: string) =>
  `The edit is in the editor but not saved, because ${path} has unsaved changes; the file on disk is unchanged until the user saves it`;

const UNKNOWN_BASE_MESSAGE = (paths: string[]) =>
  `Left unchanged, because Fuigo does not know the content before the agent's first edit: use Undo in the editor, git or your own copy. ${paths.join(', ')}`;

export function checkReadable(path: string, isFile: boolean, size: number): void {
  if (!isFile) throw rpcError(-32603, `Not a regular file: ${path}`);
  if (size > MAX_READ_BYTES) throw rpcError(-32603, `File too large to read (${size} bytes): ${path}`);
}

/** Open buffer save: a moved version is a keystroke since the diff was shown, even when the text happens to match. */
export async function applyToDoc(doc: { version: number; getText(): string }, path: string, exp: Expected, apply: () => PromiseLike<boolean>): Promise<void> {
  if ((exp.version !== undefined && doc.version !== exp.version) || (exp.text !== undefined && doc.getText() !== exp.text)) {
    throw rpcError(-32603, CHANGED_MESSAGE(path));
  }
  // VS Code refuses the edit when the version moves between this check and the edit landing.
  if (!(await apply())) throw rpcError(-32603, CHANGED_MESSAGE(path));
}

/** The open document for a path, matched exactly or by `key` (the physical path, so a buffer opened through a symlink counts). */
export function findDoc<D extends { uri: { fsPath: string } }>(docs: readonly D[], p: string, key: (p: string) => string): D | undefined {
  const exact = docs.find(d => d.uri.fsPath === p);
  if (exact) return exact;
  const k = key(p);
  return docs.find(d => key(d.uri.fsPath) === k);
}

export function rpcError(code: number, message: string): Error {
  return Object.assign(new Error(message), { code });
}

/** Ext methods answer inside an `{result}` envelope; accept a bare value too in case the client unwraps it. */
function unwrap(r: any): any {
  if (r && typeof r === 'object' && 'result' in r) return r.result;
  if (r && typeof r === 'object' && 'error' in r) throw new Error(String(r.error));
  return r;
}

export class EditController {
  hunks: Hunk[] = [];
  readonly held = new Map<string, HeldWrite>();
  /**
   * path -> toolCallIds whose permission we answered on the promise of a held diff, oldest first. Each one holds one
   * write. A list, not one id: two edits of one file in a turn must both be reviewed (one id let the second write land unseen).
   */
  private readonly review = new Map<string, string[]>();
  /** Edit calls answered allow-once and not yet finished: while any is open, every write is held, matched or not. */
  private readonly open = new Set<string>();
  private session: string | undefined;
  /** path -> the previous held write (decision and write), so a file shows one held diff at a time. */
  private readonly holdChain = new Map<string, Promise<unknown>>();
  /** toolCallId -> diff paths, from tool_call_update content (the permission request carries none). */
  private readonly toolPaths = new Map<string, string[]>();
  private readonly toShow = new Set<string>();
  /** path -> key, for lookups while writes are held; emptied whenever the held set changes. */
  private readonly keys = new Map<string, string>();
  /** Paths of held writes dropped by Stop, for the note at the next turn's start. */
  private dropped: string[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    private readonly client: FuigoClient,
    private readonly host: EditHost,
    private readonly debounceMs = 250,
    private readonly foldCase = FOLD_CASE,
  ) {}

  /**
   * The file the OS would write, final component not followed (a symlink there is refused at write). The OS applies `..`
   * after following symlinks, so never normalise the text first: resolve the parent physically and append the name.
   * A parent that does not exist yet resolves through its nearest existing ancestor.
   */
  physical(p: string): string {
    const dir = nodePath.dirname(p);
    const name = nodePath.basename(p);
    if (dir === p) return p;
    if (name === '.' || name === '..') {
      try {
        return this.host.realpath(p);
      } catch {
        // `missing/..` or a dangling `link/..`: step from the parent's physical path, never back into this same path.
        const parent = this.physical(dir);
        return name === '..' ? nodePath.dirname(parent) : parent;
      }
    }
    return `${this.resolved(dir).replace(/[\\/]+$/, '')}${nodePath.sep}${name}`;
  }

  private resolved(dir: string): string {
    try {
      return this.host.realpath(dir);
    } catch {
      return this.physical(dir);
    }
  }

  private fold(p: string): string {
    return this.foldCase ? p.toLowerCase() : p;
  }

  /** One key per file: the diff path, the write path and the editor's fsPath may differ by a directory symlink, `..` or case. */
  key(p: string): string {
    return this.fold(this.physical(p));
  }

  /** Like key, but also follows a final symlink, to find an editor buffer opened through an alias of the file. */
  docKey(p: string): string {
    try {
      return this.fold(this.host.realpath(p));
    } catch {
      return this.key(p);
    }
  }

  heldAt(path: string): HeldWrite | undefined {
    if (!this.held.size) return undefined;
    let k = this.keys.get(path);
    if (k === undefined) {
      k = this.key(path);
      // A buffer opened through a symlink to the file: its Accept must find the held write too.
      if (!this.held.has(k)) k = this.docKey(path);
      this.keys.set(path, k);
    }
    return this.held.get(k);
  }

  /** Stop: a diff still up belongs to a turn the agent has abandoned, so fail it now. */
  stopped(): void {
    for (const h of this.held.values()) {
      this.dropped.push(h.path);
      h.resolve('stale');
    }
  }

  /**
   * A new turn starts, so the previous one is over. Its unfinished allowed edits stop holding writes, and a diff still
   * waiting from it is dropped so it cannot block this turn. Cleared now, not at the previous turn's end, so a write that
   * arrives just after a stop is still held. Returns a note for the agent when something it wrote was not applied.
   */
  turnStarted(): string | undefined {
    this.review.clear();
    this.open.clear();
    this.toolPaths.clear();
    this.stopped();
    const files = [...new Set(this.dropped.splice(0))].join(', ');
    if (!files) return undefined;
    return `Note: the previous turn was stopped before its edits were reviewed, so these writes were not applied: ${files}. Read the files again before editing them.`;
  }

  /** A new session drops the old one's review state; its held writes fail, as its turn was cancelled. */
  private syncSession(): void {
    const sid = this.client.sessionId;
    if (sid === this.session) return;
    const had = this.session !== undefined;
    this.session = sid;
    if (!had) return;
    this.hunks = [];
    this.toShow.clear();
    this.review.clear();
    this.open.clear();
    this.toolPaths.clear();
    this.dropped = [];
    for (const h of this.held.values()) h.resolve(false);
    this.host.changed();
  }

  // ── fs/* reverse requests ──────────────────────────────────────────────

  async readTextFile(p: { path: string; line?: number; limit?: number }): Promise<{ content: string }> {
    // The host refuses a FIFO or an oversized file on the fd it reads through.
    const text = await this.host.readText(p.path);
    // The agent handles -32002 for a missing file (L0: plan file outside the workspace).
    if (text === undefined) throw rpcError(-32002, `Resource not found: ${p.path}`);
    if (p.line == null && p.limit == null) return { content: text };
    const lines = text.split('\n');
    const from = Math.max((p.line ?? 1) - 1, 0);
    return { content: lines.slice(from, p.limit == null ? undefined : from + p.limit).join('\n') };
  }

  async writeTextFile(p: { path: string; content: string }): Promise<null> {
    // One physical path for the diff, the change check and the save, so the file reviewed is the file written.
    const path = this.physical(p.path);
    // A symlink, FIFO or oversized file is refused before anything is held or shown.
    const ident = await this.host.identify(path);
    const key = this.fold(path);
    const queue = this.review.get(key);
    if (queue?.length) {
      queue.shift();
      if (!queue.length) this.review.delete(key);
    } else if (!this.open.size) {
      await this.host.writeText(path, p.content, { ident });
      return null;
    }
    // Held even when no diff path matches: the allowed call may write somewhere other than the diff it showed.
    // Chained per file, write included, so the next held diff starts from what this one wrote.
    // An error here fails only this tool call and the turn goes on; rejecting the permission would cancel the turn.
    const mine = (this.holdChain.get(key) ?? Promise.resolve()).then(() => this.hold(key, path, p.content));
    this.holdChain.set(key, mine.catch(() => undefined));
    await mine;
    return null;
  }

  private async hold(key: string, path: string, content: string): Promise<void> {
    // Pinned here, not at the write: a chained write must see what the one before it saved.
    const ident = await this.host.identify(path);
    const version = this.host.version(path);
    const before = (await this.host.readText(path)) ?? '';
    let done!: () => void;
    const settled = new Promise<void>(r => (done = r));
    const accepted = await new Promise<boolean | 'stale'>(resolve => {
      this.held.set(key, { path, before, content, resolve, settled });
      this.keys.clear();
      this.host.openDiff(path, before, content);
      this.host.changed();
    });
    try {
      if (accepted === 'stale') throw rpcError(-32603, 'The turn was stopped before it was reviewed; the edit was not applied');
      if (!accepted) throw rpcError(-32603, 'User rejected the edit in the editor');
      // Saved only into the file the diff showed, still holding what it showed, so nothing typed or swapped in is overwritten.
      await this.host.writeText(path, content, { ident, text: before, version });
    } finally {
      this.held.delete(key);
      this.keys.clear();
      this.host.changed();
      done();
    }
  }

  // ── session updates ───────────────────────────────────────────────────

  onUpdate(update: any, sessionId?: string): void {
    this.syncSession();
    if (sessionId !== undefined && sessionId !== this.client.sessionId) return;
    if (update?.sessionUpdate !== 'tool_call_update') return;
    const id: string = update.toolCallId;
    const paths = (update.content ?? []).filter((c: any) => c?.type === 'diff' && c.path).map((c: any) => c.path as string);
    if (paths.length) this.toolPaths.set(id, paths);
    if (update.status === 'completed' || update.status === 'failed') {
      for (const [path, ids] of this.review) {
        const left = ids.filter(t => t !== id);
        if (left.length) this.review.set(path, left);
        else this.review.delete(path);
      }
      this.toolPaths.delete(id);
      this.open.delete(id);
      if (update.status === 'completed' && paths.length) {
        paths.forEach((p: string) => this.toShow.add(p));
        this.scheduleRefresh();
      }
    }
  }

  /**
   * For PermissionUI: an edit permission is answered allow-once and the write is held in the diff instead, so the user
   * decides once, sees the whole file, and a reject keeps the turn going. Returns undefined when this is not an edit we can hold.
   */
  reviewPermission(params: any): { outcome: { outcome: 'selected'; optionId: string } } | undefined {
    const call = params?.toolCall;
    const paths = call && this.toolPaths.get(call.toolCallId);
    const allow = (params?.options ?? []).find((o: any) => o.kind === 'allow_once');
    if (call?.kind !== 'edit' || !paths?.length || !allow) return undefined;
    for (const p of paths) this.review.set(this.key(p), [...(this.review.get(this.key(p)) ?? []), call.toolCallId]);
    this.open.add(call.toolCallId);
    return { outcome: { outcome: 'selected', optionId: allow.optionId } };
  }

  // ── hunk state (pull only: the tracker pushes no events) ────────────────

  scheduleRefresh(): void {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => void this.refresh().catch(() => undefined), this.debounceMs);
  }

  async refresh(): Promise<void> {
    clearTimeout(this.timer);
    this.syncSession();
    const sessionId = this.client.sessionId;
    if (!sessionId) return;
    const r = unwrap(await this.client.request(HT + 'get-hunks', { sessionId, source: 'agent' }));
    if (this.client.sessionId !== sessionId) return; // a new session started while this was in flight
    this.hunks = r?.hunks ?? [];
    this.host.changed();
    const show = [...this.toShow];
    this.toShow.clear();
    for (const p of show) if (this.hunks.some(h => h.path === p)) await this.showDiff(p);
  }

  paths(): string[] {
    this.syncSession();
    return [...new Set([...[...this.held.values()].map(h => h.path), ...this.hunks.map(h => h.path)])];
  }

  async showDiff(path: string): Promise<void> {
    const held = this.heldAt(path);
    if (held) return this.host.openDiff(held.path, held.before, held.content);
    const sessionId = this.client.sessionId;
    const r = unwrap(await this.client.request(HT + 'get-hunks', { sessionId, path, source: 'agent' }));
    this.host.openDiff(path, r?.baseline?.content ?? r?.baselineContent ?? '');
  }

  async act(action: Action, target: Target): Promise<void> {
    this.syncSession();
    if ('path' in target) {
      const held = this.heldAt(target.path);
      if (held) return held.resolve(action === 'accept');
    }
    if ('all' in target) {
      // Settle every held write first, so the tracker acts on what actually landed.
      const held = [...this.held.values()];
      held.forEach(h => h.resolve(action === 'accept'));
      await Promise.all(held.map(h => h.settled));
    }
    const sessionId = this.client.sessionId;
    if (action === 'reject') {
      // The tracker's reject writes disk itself, so a buffer with unsaved changes must be saved by the user
      // first; the tracker then patches what is on disk, keeping the user's other edits, or leaves it alone when the hunk moved.
      // Reverting in the buffer first instead would make the tracker re-insert a pure-deletion hunk (newCount 0 still "matches").
      const paths = 'hunk' in target ? [target.hunk.path] : 'path' in target ? [target.path] : this.paths();
      for (const p of paths) await this.host.requireSaved(p);
    }
    const source = action === 'reject' ? { source: 'agent' } : {};
    const [method, params] =
      'hunk' in target ? ['hunk-action', { sessionId, hunkId: target.hunk.id, action }]
      : 'path' in target ? ['file-action', { sessionId, path: target.path, action, ...source }]
      : ['all-action', { sessionId, action, ...source }];
    await this.send(method as string, params as object, sessionId, 'hunk' in target ? target.hunk.id : undefined);
  }

  /** One tracker action. A conflict asks per file, and each "Reject anyway" comes back through here, so it can ask again. */
  private async send(method: string, params: object, sessionId: string | undefined, hunkId?: string): Promise<void> {
    const r = unwrap(await this.client.request(HT + method, params));
    const conflicts: Conflict[] = r?.conflicts ?? [];
    const unknown: string[] = r?.unknownBase ?? [];
    const problems: string[] = r?.failed ?? [];
    if (r?.success === false && !conflicts.length && !unknown.length && !problems.length) problems.push(r.error ?? `${method} failed`);
    // The server has re-read a refused file, so the counts below are current. A failed refresh must not hide the answer.
    await this.refresh().catch(() => undefined);
    for (const c of conflicts) {
      // One file's failure must not hide the others.
      try {
        if (this.client.sessionId !== sessionId) throw new Error(`${c.path} was not rejected, because the session changed`);
        if (!(await this.host.confirmRejectAnyway(await this.rejectAnywayMessage(c.path, hunkId)))) continue;
        if (this.client.sessionId !== sessionId) throw new Error(`${c.path} was not rejected, because the session changed`);
        await this.host.requireSaved(c.path);
        // The server's path and hash, never the extension's own: it replaces only the content the user was asked about.
        await this.send('file-action', { sessionId, path: c.path, action: 'reject', source: 'agent', force: true, approved: [c] }, sessionId, hunkId);
      } catch (e: any) {
        problems.push(e?.message ?? String(e));
      }
    }
    if (unknown.length) problems.push(UNKNOWN_BASE_MESSAGE(unknown));
    if (problems.length) throw new Error(problems.join('. '));
  }

  private async rejectAnywayMessage(path: string, hunkId?: string): Promise<string> {
    // Every source: `this.hunks` holds only the agent's.
    const r = unwrap(await this.client.request(HT + 'get-hunks', { sessionId: this.client.sessionId, path }));
    const here: Hunk[] = (r?.hunks ?? []).filter((h: Hunk) => h.path === path);
    const agent = here.filter(h => h.source?.type === 'agentEdit' && !h.userTouched);
    const mine = here.length - agent.length;
    const others = agent.filter(h => h.id !== hunkId).length;
    const lost = mine === 1 ? 'your 1 later change is lost' : `your ${mine || ''}${mine ? ' ' : ''}later changes are lost`;
    const drops = others ? ` It also drops ${others} other pending agent change${others === 1 ? '' : 's'} in this file.` : '';
    const does = here.length && r?.baseline?.status === 'missing' ? 'DELETES this file, because the agent created it' : 'puts the whole file back to how it was before the agent changes you have not accepted';
    return `${path} was not rejected, because it changed where the agent edited it. Reject anyway ${does}; ${lost}.${drops}`;
  }

  dispose(): void {
    clearTimeout(this.timer);
    for (const h of this.held.values()) h.resolve(false);
  }
}
