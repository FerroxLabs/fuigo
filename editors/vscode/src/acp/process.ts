import { execFile, spawn } from 'node:child_process';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as readline from 'node:readline';
import type { Transport } from './connection';

export const INSTALL_COMMAND = 'npm install -g fuigo';

function isExecutable(p: string): boolean {
  try {
    const st = fs.statSync(p);
    if (!st.isFile()) return false;
    if (process.platform === 'win32') return true;
    fs.accessSync(p, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/** PATH lookup for `fuigo` (with PATHEXT on Windows). */
export function findOnPath(env: NodeJS.ProcessEnv = process.env, platform = process.platform): string | undefined {
  const dirs = (env.PATH ?? env.Path ?? '').split(path.delimiter).filter(Boolean);
  const exts = platform === 'win32' ? (env.PATHEXT ?? '.EXE;.CMD;.BAT').split(';').filter(Boolean) : [''];
  for (const d of dirs) for (const e of exts) {
    const p = path.join(d, 'fuigo' + e);
    if (isExecutable(p)) return p;
  }
  return undefined;
}

function npmGlobalPrefix(): Promise<string | undefined> {
  return new Promise((resolve) => {
    execFile(process.platform === 'win32' ? 'npm.cmd' : 'npm', ['prefix', '-g'], { timeout: 5000, shell: process.platform === 'win32' },
      (err, stdout) => resolve(err ? undefined : stdout.trim() || undefined));
  });
}

/**
 * `fuigo.path` from user (or remote machine) settings only. A workspace or folder value is ignored: it comes from the
 * repository (`.vscode/settings.json`), and honouring it would let a cloned repo pick the binary this extension runs.
 * package.json scopes the setting `machine` for the same reason; this also covers forks that do not enforce scopes.
 */
export function userSetting(i: { globalValue?: string } | undefined): string | undefined {
  return i?.globalValue;
}

/** Setting `fuigo.path`, then PATH, then the npm global install of the `fuigo` package. */
export async function resolveBinary(configured: string | undefined): Promise<string | undefined> {
  const c = configured?.trim();
  if (c) return isExecutable(c) ? c : undefined;
  const onPath = findOnPath();
  if (onPath) return onPath;
  const prefix = await npmGlobalPrefix();
  if (!prefix) return undefined;
  const candidates = process.platform === 'win32' ? [path.join(prefix, 'fuigo.cmd')] : [path.join(prefix, 'bin', 'fuigo')];
  return candidates.find(isExecutable);
}

/** taskkill arguments that end a process and every process it started. */
export const treeKillArgs = (pid: number) => ['/pid', String(pid), '/T', '/F'];

/** PowerShell arguments that print the pids a process started, one per line (the agent under cmd.exe). */
export const childQueryArgs = (pid: number) =>
  ['-NoProfile', '-NonInteractive', '-Command', `(Get-CimInstance Win32_Process -Filter 'ParentProcessId=${pid}').ProcessId`];

export const parsePids = (out: string) => out.split(/\s+/).filter((s) => /^\d+$/.test(s)).map(Number);

type ExecFile = (file: string, args: string[], cb: (err: Error | null, stdout?: string) => void) => unknown;

/**
 * End a process tree with taskkill, retried once. If both fail, end the shell's children (the agent) and then the shell;
 * the children are listed first, while their parent link still names the shell.
 */
export function killTree(pid: number, exec: ExecFile, kill: (pid: number) => void): void {
  exec('taskkill', treeKillArgs(pid), (err) => {
    if (!err) return;
    exec('taskkill', treeKillArgs(pid), (again) => {
      if (!again) return;
      exec('powershell', childQueryArgs(pid), (qerr, out) => {
        for (const c of qerr ? [] : parsePids(String(out ?? ''))) kill(c);
        kill(pid);
      });
    });
  });
}

/** Spawn `<bin> agent stdio` and expose its stdio as a line transport. */
export function spawnAgent(bin: string, cwd: string, log: (s: string) => void): Transport {
  // npm's Windows shim is a .cmd, which needs cmd.exe; quote the path so spaces or & in it stay one argument.
  const shell = process.platform === 'win32' && /\.(cmd|bat)$/i.test(bin);
  const child = spawn(shell ? `"${bin}"` : bin, ['agent', 'stdio'], { cwd, stdio: ['pipe', 'pipe', 'pipe'], shell });
  const lineCbs: ((l: string) => void)[] = [];
  const closeCbs: ((r: string) => void)[] = [];
  let closed = false;
  const fire = (r: string) => {
    if (closed) return;
    closed = true;
    closeCbs.forEach((cb) => cb(r));
  };
  readline.createInterface({ input: child.stdout }).on('line', (l) => lineCbs.forEach((cb) => cb(l)));
  child.stderr.on('data', (d) => log(String(d)));
  child.on('error', (e) => fire(e.message));
  child.on('exit', (code, sig) => fire(sig ? `signal ${sig}` : `code ${code}`));
  child.stdin.on('error', () => {}); // EPIPE after exit is reported through 'exit'
  return {
    send: (line) => {
      if (!closed) child.stdin.write(line + '\n');
    },
    onLine: (cb) => void lineCbs.push(cb),
    onClose: (cb) => void closeCbs.push(cb),
    close: () => {
      child.stdin.end();
      // A .cmd launch runs the agent under cmd.exe; SIGTERM would end only the shell and leak the agent.
      if (shell && child.pid) killTree(child.pid, execFile, (pid) => { try { process.kill(pid); } catch { /* already gone */ } });
      else child.kill('SIGTERM');
    },
  };
}
