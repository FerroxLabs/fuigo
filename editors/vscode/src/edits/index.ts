// Lane L2: FsBridge + native diff review of agent edits (Accept/Reject via CodeLens, editor title and the "Fuigo edits" view).
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import type { FuigoClient } from '../acp/types';
import { CHANGED_MESSAGE, EditController, EditHost, Hunk, Target, UNSAVED_MESSAGE, applyToDoc, findDoc, rpcError } from './controller';
import { identify, readRegular, stillIs, writeChecked } from './disk';

const SCHEME = 'fuigo-edit';
type Node = { path: string } | { hunk: Hunk };

/** The open document for a path; `key` also matches a document opened through a symlink or with other casing. */
function openDoc(p: string, key: (p: string) => string): vscode.TextDocument | undefined {
  return findDoc(vscode.workspace.textDocuments.filter(d => d.uri.scheme === 'file'), p, key);
}

export function registerEdits(context: vscode.ExtensionContext, client: FuigoClient): EditController {
  const virtual = new Map<string, string>();
  let seq = 0;
  const treeChanged = new vscode.EventEmitter<Node | undefined>();
  const lensChanged = new vscode.EventEmitter<void>();

  const host: EditHost = {
    async readText(p) {
      // Unsaved edits win. A clean buffer equals disk, and may not have reloaded yet after a write.
      const doc = openDoc(p, k => ctl.docKey(k));
      return doc?.isDirty ? doc.getText() : readRegular(p);
    },
    realpath: p => fs.realpathSync.native(p),
    identify,
    version: p => openDoc(p, k => ctl.docKey(k))?.version,
    async writeText(p, content, expected) {
      // One writer: the checked fd. A clean buffer reloads from disk; a save would write by path, after the check.
      const doc = openDoc(p, k => ctl.docKey(k));
      if (!doc?.isDirty) return writeChecked(p, content, expected);
      // Unsaved changes: put the edit in the buffer (undoable) and leave saving to the user.
      if (!(await stillIs(p, expected.ident))) throw rpcError(-32603, CHANGED_MESSAGE(p));
      const edit = new vscode.WorkspaceEdit();
      edit.replace(doc.uri, new vscode.Range(0, 0, doc.lineCount, 0), content);
      await applyToDoc(doc, p, expected, () => vscode.workspace.applyEdit(edit));
      void vscode.window.showInformationMessage(`Fuigo: the edit to ${vscode.workspace.asRelativePath(p)} is in the editor, unsaved.`);
      // The hunk tracker reads disk, so this is not a completed write.
      throw rpcError(-32603, UNSAVED_MESSAGE(p));
    },
    async requireSaved(p) {
      if (openDoc(p, k => ctl.docKey(k))?.isDirty) throw new Error(`${vscode.workspace.asRelativePath(p)} has unsaved changes; save it, then reject`);
    },
    async confirmRejectAnyway(message) {
      return (await vscode.window.showWarningMessage(`Fuigo: ${message}`, { modal: true }, 'Reject anyway')) === 'Reject anyway';
    },
    openDiff(p, left, right) {
      const mk = (text: string) => {
        const uri = vscode.Uri.file(p).with({ scheme: SCHEME, query: String(++seq) });
        virtual.set(uri.toString(), text);
        return uri;
      };
      const rightUri = right === undefined ? vscode.Uri.file(p) : mk(right);
      // A proposed edit names the full path, so a write outside the expected file is visible before it is accepted.
      const title = right === undefined ? `${path.basename(p)} (Fuigo edit)` : `${vscode.workspace.asRelativePath(p)} (Fuigo proposed edit)`;
      void vscode.commands.executeCommand('vscode.diff', mk(left), rightUri, title, { preview: true, preserveFocus: right === undefined });
    },
    changed() {
      treeChanged.fire(undefined);
      lensChanged.fire();
      void vscode.commands.executeCommand('setContext', 'fuigo.edits.pendingPaths', ctl.paths());
      void vscode.commands.executeCommand('setContext', 'fuigo.edits.pending', ctl.paths().length > 0);
    },
  };
  const ctl = new EditController(client, host);

  const tree: vscode.TreeDataProvider<Node> = {
    onDidChangeTreeData: treeChanged.event,
    getChildren(node) {
      if (!node) return ctl.paths().map(p => ({ path: p }));
      return 'path' in node ? ctl.hunks.filter(h => h.path === node.path).map(h => ({ hunk: h })) : [];
    },
    getTreeItem(node) {
      if ('hunk' in node) {
        const { newStart, newCount, oldCount } = node.hunk.lineInfo;
        const item = new vscode.TreeItem(newCount ? `Lines ${newStart}-${newStart + newCount - 1}` : `Deleted at line ${newStart}`);
        item.description = `+${newCount} -${oldCount}`;
        item.contextValue = 'fuigoEditHunk';
        item.command = { command: 'fuigo.edits.open', title: 'Open diff', arguments: [node.hunk.path] };
        return item;
      }
      const held = !!ctl.heldAt(node.path);
      const item = new vscode.TreeItem(vscode.Uri.file(node.path), held ? vscode.TreeItemCollapsibleState.None : vscode.TreeItemCollapsibleState.Expanded);
      item.description = `${held ? 'waiting for review · ' : ''}${vscode.workspace.asRelativePath(node.path)}`;
      item.contextValue = held ? 'fuigoEditHeld' : 'fuigoEditFile';
      item.command = { command: 'fuigo.edits.open', title: 'Open diff', arguments: [node.path] };
      return item;
    },
  };

  const lenses: vscode.CodeLensProvider = {
    onDidChangeCodeLenses: lensChanged.event,
    provideCodeLenses(doc) {
      const p = doc.uri.fsPath;
      const at = (line: number, target: Target) => {
        const r = new vscode.Range(Math.max(line, 0), 0, Math.max(line, 0), 0);
        return [
          new vscode.CodeLens(r, { title: 'Accept', command: 'fuigo.edits.accept', arguments: [target] }),
          new vscode.CodeLens(r, { title: 'Reject', command: 'fuigo.edits.reject', arguments: [target] }),
        ];
      };
      if (ctl.heldAt(p)) return at(0, { path: p });
      if (doc.uri.scheme !== 'file') return [];
      return ctl.hunks.filter(h => h.path === p).flatMap(h => at(h.lineInfo.newStart - 1, { hunk: h }));
    },
  };

  // Tree nodes, CodeLens targets, editor-title Uris, or nothing (the active editor).
  const target = (arg: any): Target | undefined => {
    if (arg?.hunk || typeof arg?.path === 'string' && !(arg instanceof vscode.Uri)) return arg;
    const uri: vscode.Uri | undefined = arg instanceof vscode.Uri ? arg : vscode.window.activeTextEditor?.document.uri;
    return uri && { path: uri.fsPath };
  };
  const run = (action: 'accept' | 'reject', t: Target | undefined) =>
    t && ctl.act(action, t).catch(e => vscode.window.showWarningMessage(`Fuigo: ${action} failed: ${String(e?.message ?? e).replace(/\]\(/g, '] (')}`));

  context.subscriptions.push(
    treeChanged,
    lensChanged,
    { dispose: () => ctl.dispose() },
    client.onRequest('fs/read_text_file', p => ctl.readTextFile(p)),
    client.onRequest('fs/write_text_file', p => ctl.writeTextFile(p)),
    client.onSessionUpdate((sid, update) => ctl.onUpdate(update, sid)),
    vscode.workspace.onDidCloseTextDocument(d => d.uri.scheme === SCHEME && virtual.delete(d.uri.toString())),
    vscode.workspace.registerTextDocumentContentProvider(SCHEME, { provideTextDocumentContent: uri => virtual.get(uri.toString()) ?? '' }),
    vscode.window.registerTreeDataProvider('fuigo.edits', tree),
    vscode.languages.registerCodeLensProvider([{ scheme: 'file' }, { scheme: SCHEME }], lenses),
    vscode.commands.registerCommand('fuigo.edits.accept', arg => run('accept', target(arg))),
    vscode.commands.registerCommand('fuigo.edits.reject', arg => run('reject', target(arg))),
    vscode.commands.registerCommand('fuigo.edits.acceptAll', () => run('accept', { all: true })),
    vscode.commands.registerCommand('fuigo.edits.rejectAll', () => run('reject', { all: true })),
    vscode.commands.registerCommand('fuigo.edits.open', (p: string) => ctl.showDiff(p)),
    vscode.commands.registerCommand('fuigo.edits.refresh', () => ctl.refresh()),
    // For L1's PermissionUI on kind:"edit" requests: returns the permission response, or undefined to prompt as usual.
    vscode.commands.registerCommand('fuigo.edits.reviewPermission', params => ctl.reviewPermission(params)),
  );
  return ctl;
}
