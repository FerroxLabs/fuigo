// Disk side of a reviewed write: the file is pinned by identity when the diff is shown and saved through one fd.
import { constants as C, promises as fsp, realpathSync } from 'fs';
import * as nodePath from 'path';
import { CHANGED_MESSAGE, Expected, Ident, checkReadable, rpcError } from './controller';

// Windows has neither: there the lstat before open and the file id from fstat do the same job.
const NOFOLLOW = C.O_NOFOLLOW ?? 0;
const NONBLOCK = C.O_NONBLOCK ?? 0;

const changed = (p: string) => rpcError(-32603, CHANGED_MESSAGE(p));
const decode = (b: Uint8Array) => new TextDecoder().decode(b);
const BOM = Buffer.from([0xef, 0xbb, 0xbf]);
const hasBom = (b: Uint8Array) => b[0] === 0xef && b[1] === 0xbb && b[2] === 0xbf;

// Explicit positions from 0: after a read the fd offset sits at the old end of file. A write of 0 bytes is a failure, not a retry.
async function writeAll(h: fsp.FileHandle, data: Uint8Array): Promise<void> {
  for (let off = 0; off < data.length; ) {
    const n = (await h.write(data, off, data.length - off, off)).bytesWritten;
    if (!n) throw new Error('write made no progress');
    off += n;
  }
}

/** Read from 0 to end of file, failing once past the cap even if the file grew after its size was checked. */
async function readCapped(h: fsp.FileHandle, p: string): Promise<Buffer> {
  const chunks: Buffer[] = [];
  for (let total = 0; ; ) {
    const { bytesRead, buffer } = await h.read(Buffer.alloc(1 << 20), 0, 1 << 20, total);
    if (!bytesRead) return Buffer.concat(chunks, total);
    chunks.push(buffer.subarray(0, bytesRead));
    total += bytesRead;
    checkReadable(p, true, total);
  }
}

export function sameFile(a: Ident, b: Ident): boolean {
  if (a === 'absent' || b === 'absent') return a === b;
  return a.dev === b.dev && a.ino === b.ino && a.size === b.size && a.mtimeNs === b.mtimeNs;
}

/** Whether the path still names the pinned file; a symlink, FIFO or other refusal counts as changed. */
export async function stillIs(p: string, ident: Ident): Promise<boolean> {
  return identify(p).then(now => sameFile(now, ident), () => false);
}

/** What the final component is now, without following it. A symlink, a FIFO or a file over the cap is refused. */
export async function identify(p: string): Promise<Ident> {
  let s;
  try {
    s = await fsp.lstat(p, { bigint: true });
  } catch (e: any) {
    if (e?.code === 'ENOENT') return 'absent';
    throw e;
  }
  if (s.isSymbolicLink()) throw rpcError(-32603, `${p} is a symbolic link; write to its target path instead`);
  checkReadable(p, s.isFile(), Number(s.size));
  return { dev: s.dev, ino: s.ino, size: s.size, mtimeNs: s.mtimeNs };
}

/**
 * Read a file through one fd. The type is checked before the open (a pipe or device could block it; Windows has no
 * O_NONBLOCK), and again on the fd, where O_NONBLOCK keeps a FIFO swapped in between from blocking the editor.
 * A symlink is followed: reading through one is allowed.
 */
export async function readRegular(p: string): Promise<string | undefined> {
  const pre = await fsp.stat(p).catch(() => undefined);
  if (!pre) return undefined;
  checkReadable(p, pre.isFile(), pre.size);
  let h;
  try {
    h = await fsp.open(p, C.O_RDONLY | NONBLOCK);
  } catch {
    return undefined;
  }
  try {
    const s = await h.stat();
    checkReadable(p, s.isFile(), s.size);
    return decode(await readCapped(h, p));
  } finally {
    await h.close();
  }
}

/**
 * Save `content` only into the file identified as `exp.ident`, holding `exp.text` (when given), through one fd.
 * A new file is created exclusively; anything else that is there by now fails with "file changed since the diff was shown".
 */
export async function writeChecked(p: string, content: string, exp: Expected): Promise<void> {
  const data = new TextEncoder().encode(content);
  if (exp.ident === 'absent') {
    const dir = nodePath.dirname(p);
    await fsp.mkdir(dir, { recursive: true });
    // The parent was resolved when the diff was shown; one swapped for a link since then would redirect the create.
    if (realpathSync.native(dir) !== dir) throw changed(p);
    // Windows has no O_NOFOLLOW and CREATE_NEW follows a dangling link, so refuse anything already at the name, link included.
    if (await fsp.lstat(p).then(() => true, () => false)) throw changed(p);
    const h = await fsp.open(p, C.O_WRONLY | C.O_CREAT | C.O_EXCL | NOFOLLOW).catch((e: any) => {
      throw e?.code === 'EEXIST' ? changed(p) : e;
    });
    try {
      await writeAll(h, data).finally(() => h.close());
    } catch (e) {
      // This call created the file, so a half-written one goes.
      await fsp.unlink(p).catch(() => undefined);
      throw e;
    }
    return;
  }
  if (!NOFOLLOW && !(await stillIs(p, exp.ident))) throw changed(p);
  let h;
  try {
    h = await fsp.open(p, C.O_RDWR | NOFOLLOW | NONBLOCK);
  } catch (e: any) {
    if (['ELOOP', 'EMLINK', 'ENOENT', 'ENXIO'].includes(e?.code)) throw changed(p);
    throw e;
  }
  try {
    const s = await h.stat({ bigint: true });
    if (!s.isFile() || !sameFile({ dev: s.dev, ino: s.ino, size: s.size, mtimeNs: s.mtimeNs }, exp.ident)) throw changed(p);
    checkReadable(p, true, Number(s.size));
    const old = await readCapped(h, p);
    if (exp.text !== undefined && decode(old) !== exp.text) throw changed(p);
    await h.truncate(0);
    try {
      // The decoded text never carries the BOM, so keep the file's own.
      await writeAll(h, hasBom(old) && !hasBom(data) ? Buffer.concat([BOM, data]) : data);
    } catch (e) {
      // Put the old bytes back through the same fd, so a full disk or a short write never leaves the file empty or partial.
      await h.truncate(0);
      await writeAll(h, old);
      throw e;
    }
  } finally {
    await h.close();
  }
}
