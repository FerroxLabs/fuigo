import * as assert from 'assert';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { childQueryArgs, killTree, spawnAgent, treeKillArgs } from '../../src/acp/process';

describe('spawnAgent close (Windows .cmd launch)', () => {
  it('kills the whole process tree, not just the shell', () => {
    assert.deepStrictEqual(treeKillArgs(42), ['/pid', '42', '/T', '/F']);
  });

  it('retries taskkill once, then kills the agent under the shell and the shell itself', () => {
    const run = (results: (string | Error)[]) => {
      const calls: string[] = [];
      const killed: number[] = [];
      killTree(42, (file, args, cb) => {
        calls.push(`${file} ${args.join(' ')}`);
        const r = results.shift();
        if (r instanceof Error) cb(r);
        else cb(null, r);
      }, (pid) => killed.push(pid));
      return { calls, killed };
    };
    const denied = new Error('access denied');
    assert.deepStrictEqual(run(['']).killed, [], 'taskkill worked');
    const retried = run([denied, '']);
    assert.strictEqual(retried.calls.length, 2);
    assert.deepStrictEqual(retried.killed, [], 'the retry worked');
    const fallback = run([denied, denied, '\r\n4242\r\n4343\r\n']);
    assert.deepStrictEqual(fallback.calls[2], `powershell ${childQueryArgs(42).join(' ')}`);
    assert.ok(childQueryArgs(42)[3].includes("ParentProcessId=42"));
    assert.deepStrictEqual(fallback.killed, [4242, 4343, 42], 'children first, then the shell');
    assert.deepStrictEqual(run([denied, denied, denied]).killed, [42], 'no child list: still the shell');
  });

  // UNPROVEN on the Linux build box: only the Windows CI leg runs this.
  (process.platform === 'win32' ? it : it.skip)('close() of a .cmd launch leaves no agent process behind', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fuigo-cmd-'));
    const pidFile = path.join(dir, 'pid');
    const js = path.join(dir, 'agent.js');
    fs.writeFileSync(js, `require('fs').writeFileSync(${JSON.stringify(pidFile)}, String(process.pid)); setInterval(() => {}, 1000);`);
    const cmd = path.join(dir, 'fuigo.cmd');
    fs.writeFileSync(cmd, `@echo off\r\n"${process.execPath}" "${js}"\r\n`);
    const t = spawnAgent(cmd, dir, () => {});
    for (let i = 0; i < 100 && !fs.existsSync(pidFile); i++) await new Promise((r) => setTimeout(r, 100));
    const pid = Number(fs.readFileSync(pidFile, 'utf8'));
    const alive = () => { try { process.kill(pid, 0); return true; } catch { return false; } };
    assert.ok(alive());
    t.close();
    for (let i = 0; i < 50 && alive(); i++) await new Promise((r) => setTimeout(r, 100));
    assert.ok(!alive(), 'agent survived close()');
  });
});
