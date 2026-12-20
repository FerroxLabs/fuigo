import type { Diag, VsLike } from '../context/types';

export const FIX_COMMAND = 'fuigo.fixWithFuigo';
export const RESOLVE_CONFLICTS_COMMAND = 'fuigo.resolveMergeConflicts';
export const REVIEW_COMMAND = 'fuigo.reviewSessionChanges';

export const MAX_FIX_DIAGNOSTICS = 20;
export const MAX_CONFLICT_FILES = 100;
const MAX_TEXT = 16 * 1024;
const SEVERITY = ['error', 'warning', 'information', 'hint'];

export interface CommandDeps {
  /** Send a user prompt over the existing chat session (ChatPanel.send). */
  send(text: string): Promise<unknown>;
  /** Workspace-relative paths with unmerged entries; empty when none or not a git repo. */
  conflictedFiles(): Promise<string[]>;
  /** Reveal the existing Edits view. */
  openEdits(): Promise<unknown>;
}

/** Prompt template for "Fix with Fuigo": diagnostics touching the selection (or the cursor line) plus the selection. */
export function fixPrompt(rel: string, startLine: number, endLine: number, selected: string, diags: readonly Diag[]): string {
  const shown = diags.slice(0, MAX_FIX_DIAGNOSTICS).map((d) =>
    `- ${SEVERITY[d.severity] ?? 'problem'} at line ${d.range.start.line + 1}: ${d.message.slice(0, 500)}${d.source ? ` (${d.source})` : ''}`);
  const more = diags.length > shown.length ? `\n(${diags.length - shown.length} more not listed)` : '';
  const code = selected ? `\n\nSelected code (lines ${startLine}-${endLine}):\n\`\`\`\n${selected.slice(0, MAX_TEXT)}\n\`\`\`` : '';
  return `Fix the following problems in ${rel}:\n${shown.join('\n')}${more}${code}`;
}

export function conflictsPrompt(files: readonly string[]): string {
  const shown = files.slice(0, MAX_CONFLICT_FILES).map((f) => `- ${f}`).join('\n');
  const more = files.length > MAX_CONFLICT_FILES ? `\n(${files.length - MAX_CONFLICT_FILES} more not listed)` : '';
  return `Resolve the merge conflicts in these files. Keep the intent of both sides, remove every conflict marker, and do not commit:\n${shown}${more}`;
}

// eslint-disable-next-line @typescript-eslint/no-require-imports -- lazy, so unit tests can pass a fake `vs` without vscode
export function registerFuigoCommands(context: { subscriptions: { dispose(): unknown }[] }, deps: CommandDeps, vs: VsLike = require('vscode')): void {
  const info = (m: string) => { void vs.window.showInformationMessage(m); };
  context.subscriptions.push(
    vs.commands.registerCommand(FIX_COMMAND, async () => {
      const ed = vs.window.activeTextEditor;
      if (!ed) return info('Fuigo: open a file first.');
      const sel = ed.selection;
      const [from, to] = [sel.start.line, sel.end.line];
      const hit = vs.languages.getDiagnostics().find(([u]) => u.fsPath === ed.document.uri.fsPath)?.[1]
        .filter((d) => d.range.start.line <= to && d.range.end.line >= from) ?? [];
      if (!hit.length) return info('Fuigo: no problems at the cursor or selection.');
      const endLine = sel.end.character === 0 && to > from ? to : to + 1;
      await deps.send(fixPrompt(vs.workspace.asRelativePath(ed.document.uri, false), from + 1, endLine, sel.isEmpty ? '' : ed.document.getText(sel), hit));
    }),
    vs.commands.registerCommand(RESOLVE_CONFLICTS_COMMAND, async () => {
      const files = await deps.conflictedFiles();
      if (!files.length) return info('Fuigo: no merge conflicts found.');
      await deps.send(conflictsPrompt(files));
    }),
    vs.commands.registerCommand(REVIEW_COMMAND, () => deps.openEdits()),
  );
}
