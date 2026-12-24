// The slow path of the launcher, loaded by fuigo-bootstrap.js only when the
// installed binary is missing or stale. It does everything the old npm
// `postinstall` script did, so that no install script is needed (npm 11 warns
// about every package with one):
//   - extract the platform binary into $FUIGO_HOME/bin as fuigo-<version>[.exe]
//     (replacing a same-version file whose content differs, see fuigo-replace.js)
//   - point fuigo[.exe] at it: an atomic symlink on Unix, a copy on Windows
//   - prune old versioned binaries
//   - record `cli.installer = "npm"` and the npm registry in config.toml
//   - on Unix, replace the package's bin/fuigo with a symlink to a sibling
//     native binary so later launches are a single exec, with no node
//   - optionally generate shell completions (FUIGO_INSTALL_COMPLETIONS=1)
// Only a global install gets here (see fuigo-bootstrap.js). Fuigo's own updater runs it
// with FUIGO_INSTALL_ONLY=1 after `npm i -g`, since npm runs no install script.
// Nothing here writes to stdout: the launcher's stdout belongs to the user's command.
const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const { spawnSync } = require('child_process');
const os = require('os');
const crypto = require('crypto');
const { installVendorBinary, ensureFuigoHome, installStamp, STAMP_NAME, globalInstallKind, parseVersion, compareVersions, userCacheDirs, secureEntry } = require('./fuigo-replace.js');

const IS_WINDOWS = process.platform === 'win32';
const EXE = IS_WINDOWS ? '.exe' : '';

function debug(msg) {
    if (process.env.FUIGO_BOOTSTRAP_DEBUG) console.error(`fuigo-bootstrap: ${msg}`);
}

// Extract a vendored binary (brotli, else plain) to destPath via temp + rename.
function writeVendorBinary(brotliPath, binaryPath, destPath) {
    const tmp = destPath + `.tmp.${process.pid}`;
    try {
        if (fs.existsSync(brotliPath)) {
            fs.writeFileSync(tmp, zlib.brotliDecompressSync(fs.readFileSync(brotliPath)));
        } else if (fs.existsSync(binaryPath)) {
            fs.copyFileSync(binaryPath, tmp);
        } else {
            return false;
        }
        // An empty vendored file is a broken package: never put it in place of a binary.
        if (fs.statSync(tmp).size === 0) return false;
        if (!IS_WINDOWS) fs.chmodSync(tmp, 0o755);
        fs.renameSync(tmp, destPath);
        return true;
    } catch {
        return false;
    } finally {
        try { fs.unlinkSync(tmp); } catch {}
    }
}

// Unix: atomic symlink swap. Windows: symlinks need elevation, so copy; if the
// exe is locked by a running process, rename it aside and retry.
function swapCanonical(canonicalPath, versionedName, versionedPath) {
    if (!IS_WINDOWS) {
        const tmpLink = canonicalPath + `.link.${process.pid}`;
        try { fs.unlinkSync(tmpLink); } catch {}
        fs.symlinkSync(versionedName, tmpLink);
        fs.renameSync(tmpLink, canonicalPath);
        return;
    }
    const oldPath = canonicalPath + '.old';
    // Sweep leftovers: `<exe>.old` and the `<exe>.old.<pid>-<n>.old` names the Rust updater also uses.
    // One still running cannot be deleted and stays until a later install.
    const dir = path.dirname(canonicalPath);
    const oldPrefix = path.basename(oldPath) + '.';
    try { fs.unlinkSync(oldPath); } catch {}
    try {
        for (const e of fs.readdirSync(dir)) {
            if (e.startsWith(oldPrefix) && e.endsWith('.old')) try { fs.unlinkSync(path.join(dir, e)); } catch {}
        }
    } catch {}
    // The copy goes to a sibling first, so a failed copy (a full disk) leaves the current exe untouched.
    const fresh = `${canonicalPath}.new.${process.pid}`;
    try {
        fs.copyFileSync(versionedPath, fresh);
        try {
            fs.renameSync(fresh, canonicalPath);
        } catch {
            // A running exe cannot be replaced, but it can be renamed: move it aside to a free name (a `.old`
            // that survived the sweep is a running image too), then put the copy in its place.
            const aside = fs.existsSync(oldPath) ? `${oldPath}.${process.pid}-${Date.now()}.old` : oldPath;
            fs.renameSync(canonicalPath, aside);
            try {
                fs.renameSync(fresh, canonicalPath);
            } catch {
                try { fs.renameSync(aside, canonicalPath); } catch {}
                throw new Error('locked');
            }
        }
    } finally {
        try { fs.unlinkSync(fresh); } catch {}
    }
}

// Comparator: sort "<prefix>X.Y.Z" filenames by version, newest first.
function byVersionDescending(prefix) {
    return (a, b) => {
        const pa = a.slice(prefix.length).split('.').map(Number);
        const pb = b.slice(prefix.length).split('.').map(Number);
        for (let i = 0; i < 3; i++) {
            if ((pa[i] || 0) !== (pb[i] || 0)) return (pb[i] || 0) - (pa[i] || 0);
        }
        return 0;
    };
}

// A leftover younger than this is never pruned: it may be a concurrent install's fresh file
// (same bound as STALE_TMP_AGE in the Rust updater).
const CLEANUP_FRESH_MS = 60 * 60 * 1000;

// Is a live process executing this file? Deleting a running binary kills it on macOS (the kernel
// can no longer verify the code signature). Linux scans /proc; macOS asks lsof, and an lsof that
// cannot run counts as "in use". Windows refuses to unlink a running executable, so it answers no.
function binaryIsInUse(file) {
    try {
        if (process.platform === 'linux') {
            const real = fs.realpathSync(file);
            const st = fs.statSync(file);
            for (const pid of fs.readdirSync('/proc')) {
                if (!/^\d+$/.test(pid)) continue;
                let exe;
                try { exe = fs.readlinkSync(`/proc/${pid}/exe`); } catch { continue; }
                if (exe === real) return true;
                try {
                    const other = fs.statSync(`/proc/${pid}/exe`);
                    if (other.ino === st.ino && other.dev === st.dev) return true;
                } catch {}
            }
            return false;
        }
        if (process.platform === 'darwin') return binariesInUse([file]).has(file);
    } catch {
        return process.platform === 'darwin';
    }
    return false;
}

// macOS: ONE lsof call for every candidate (it used to be one call, up to 5 s, per old binary).
// `-Fn` prints the name of each matching open file, so the answer is per path. An lsof that
// cannot run or times out counts every file as in use. Returns the Set of files in use.
function binariesInUse(files) {
    const inUse = new Set();
    if (files.length === 0) return inUse;
    if (process.platform !== 'darwin') {
        for (const f of files) if (binaryIsInUse(f)) inUse.add(f);
        return inUse;
    }
    const res = spawnSync('lsof', ['-Fn', '--', ...files], { encoding: 'utf8', timeout: 2000 });
    if (res.error) return new Set(files);
    const named = new Set(String(res.stdout).split('\n').filter((l) => l[0] === 'n').map((l) => l.slice(1)));
    for (const f of files) {
        let real = f;
        try { real = fs.realpathSync(f); } catch {}
        if (named.has(f) || named.has(real)) inUse.add(f);
    }
    return inUse;
}

// Best-effort cleanup of old versioned binaries for a given binary name. Keeps
// the current version and the previous one (a process may still be running it), and
// follows the Rust updater's rules (cleanup_downloads.rs): symlinks, files younger than
// CLEANUP_FRESH_MS and binaries a live process executes are left alone.
// Only regular files named exactly <binName>-<version>[.exe], where the version is X.Y.Z or a release
// prerelease (X.Y.Z-alpha.N, -beta.N, -rc.N): fuigo-* never matches fuigo-pager-*, and a user's own
// file such as fuigo-1.0.51.patch or fuigo-1.0.51-backup is never deleted. Neither is the file
// <binName>[.exe] links to.
// `opts` is for tests: { isInUse(file), now }.
function cleanupOldVersions(canonicalDir, binName, version, opts = {}) {
    try {
        const isInUse = opts.isInUse || binaryIsInUse;
        const now = opts.now === undefined ? Date.now() : opts.now;
        const prefix = `${binName}-`;
        const currentVersioned = `${binName}-${version}${EXE}`;
        // Whatever the canonical link points at stays, even when another install switched it meanwhile.
        let linked = null;
        try { linked = path.basename(fs.readlinkSync(path.join(canonicalDir, `${binName}${EXE}`))); } catch {}
        const versionOf = (e) => {
            if (!e.startsWith(prefix) || !e.endsWith(EXE) || e === currentVersioned || e === linked) return null;
            const v = e.slice(prefix.length, e.length - EXE.length);
            const parsed = parseVersion(v);
            if (!parsed || /\+/.test(v)) return null;
            return parsed.pre === null || /^(alpha|beta|rc)(\.\d+)*$/.test(parsed.pre) ? v : null;
        };
        const old = fs.readdirSync(canonicalDir)
            .filter((e) => {
                if (versionOf(e) === null) return false;
                try { return fs.lstatSync(path.join(canonicalDir, e)).isFile(); } catch { return false; }
            })
            .sort((a, b) => compareVersions(versionOf(b), versionOf(a)));
        const stale = [];
        for (const name of old.slice(1)) {
            const full = path.join(canonicalDir, name);
            try {
                if (now - fs.lstatSync(full).mtimeMs <= CLEANUP_FRESH_MS) continue;
                stale.push(full);
            } catch {}
        }
        const busy = opts.isInUse ? new Set(stale.filter((f) => isInUse(f))) : binariesInUse(stale);
        for (const full of stale) {
            try {
                if (busy.has(full)) continue;
                fs.unlinkSync(full);
            } catch {}
        }
    } catch {}
}

// Record that npm installed this, and which registry `fuigo update` should use.
// The user's file is edited as text, never re-serialized: only the `installer` and `npm_registry` lines
// under [cli] change (added when missing), so comments, layout and every other setting stay as written.
// The slow registry lookup runs before the file is read, and the file is read again just before the
// temp file is renamed over it, so a setting another Fuigo session saves meanwhile is not lost.
// Owner-only (0600) when created; an existing file keeps its mode. A config.toml that does not parse,
// or whose [cli] cannot be edited line by line (an inline or dotted `cli`), is left untouched.
function writeInstallerConfig(fuigoHome) {
    let TOML;
    try { TOML = require('@iarna/toml'); } catch { debug('@iarna/toml unavailable, config.toml not written'); return; }
    const configPath = path.join(fuigoHome, 'config.toml');
    const registry = process.env.FUIGO_NPM_REGISTRY || (() => {
        try {
            // cwd is the user's home, never the launch directory: a project .npmrc there must not
            // decide the registry recorded in the user's global config.
            // No shell on Unix (audit S8-F11): the name is looked up on PATH by exec, never interpreted by sh.
            // Windows needs one, because npm there is npm.cmd.
            // With a shell, Node 24+ deprecates passing an args array (DEP0190): hand it one fixed command string.
            const spawnOpts = { encoding: 'utf8', timeout: 5000, stdio: ['ignore', 'pipe', 'ignore'], cwd: os.homedir() };
            const res = IS_WINDOWS
                ? spawnSync('npm config get registry', { ...spawnOpts, shell: true })
                : spawnSync('npm', ['config', 'get', 'registry'], spawnOpts);
            const resolved = res.status === 0 ? String(res.stdout).trim() : '';
            if (resolved && resolved !== 'undefined') return resolved;
        } catch {}
        return null;
    })();
    const want = { installer: 'npm' };
    if (registry) want.npm_registry = registry;
    const read = () => { try { return fs.readFileSync(configPath, 'utf8'); } catch (e) { if (e.code === 'ENOENT') return null; throw e; } };
    for (let attempt = 0; attempt < 3; attempt++) {
        let text;
        let obj;
        try {
            text = read();
            obj = text === null ? {} : TOML.parse(text);
        } catch (e) {
            debug(`config.toml unreadable or not valid TOML, left untouched: ${e.message}`);
            return;
        }
        const cli = obj.cli;
        if (cli && Object.keys(want).every((k) => cli[k] === want[k])) return;
        const patched = patchCliKeys(text ?? '', want);
        // The edit must parse to exactly the old settings plus ours; anything else is left alone.
        let ok = false;
        try {
            const expected = JSON.parse(JSON.stringify(obj));
            expected.cli = { ...(expected.cli ?? {}), ...want };
            ok = canonicalJson(TOML.parse(patched)) === canonicalJson(expected);
        } catch {}
        if (!ok) { debug('config.toml [cli] is not editable line by line, left untouched'); return; }
        if (text === null) {
            // Written in full to a sibling, then linked into place: an interrupted write never leaves a truncated
            // config.toml, and a link never replaces a file another writer created meanwhile.
            const fresh = `${configPath}.new.${process.pid}`;
            try {
                fs.writeFileSync(fresh, patched, { encoding: 'utf8', mode: 0o600, flag: 'w' });
                try {
                    fs.linkSync(fresh, configPath);
                } catch (e) {
                    if (e.code === 'EEXIST') throw e;
                    // A filesystem without hard links: an exclusive create, as before.
                    fs.writeFileSync(configPath, patched, { encoding: 'utf8', mode: 0o600, flag: 'wx' });
                }
                return;
            } catch (e) {
                if (e.code === 'EEXIST') continue; // created meanwhile: edit that file instead
                throw e;
            } finally {
                try { fs.unlinkSync(fresh); } catch {}
            }
        }
        let mode = 0o600;
        try { mode = fs.statSync(configPath).mode & 0o777; } catch {}
        const tmp = `${configPath}.tmp.${process.pid}`;
        try {
            fs.writeFileSync(tmp, patched, { encoding: 'utf8', mode, flag: 'w' });
            if (!IS_WINDOWS) fs.chmodSync(tmp, mode);
            if (read() !== text) continue; // changed since it was read: start over from the new text
            fs.renameSync(tmp, configPath);
            return;
        } finally {
            try { fs.unlinkSync(tmp); } catch {}
        }
    }
    debug('config.toml kept changing, left untouched');
}

// Set `key = value` lines in the [cli] table of TOML text: replace an existing line, else insert right
// after the [cli] header, else append a [cli] table. Keeps the file's line endings and final newline.
function patchCliKeys(text, values) {
    const eol = text.includes('\r\n') ? '\r\n' : '\n';
    const trailing = text === '' || text.endsWith('\n');
    const lines = text === '' ? [] : text.split(/\r?\n/);
    if (trailing && lines.length) lines.pop();
    const header = lines.findIndex((l) => /^\s*\[\s*cli\s*\]\s*(#.*)?$/.test(l));
    const set = Object.entries(values).map(([k, v]) => [k, `${k} = ${JSON.stringify(v)}`]);
    if (header === -1) {
        return [...lines, ...(lines.length ? [''] : []), '[cli]', ...set.map(([, l]) => l), ''].join(eol);
    }
    let end = lines.findIndex((l, i) => i > header && /^\s*\[/.test(l));
    if (end === -1) end = lines.length;
    const insert = [];
    for (const [k, line] of set) {
        const at = lines.findIndex((l, i) => i > header && i < end && new RegExp(`^\\s*${k}\\s*=`).test(l));
        // Keep a trailing `# comment` after the old value (the value itself may hold a quoted `#`).
        const comment = at === -1 ? ''
            : lines[at].match(/^[^=]*=\s*(?:"(?:[^"\\]|\\.)*"|'[^']*'|(?!["'])[^\s#]*)(\s*#.*)$/)?.[1] ?? '';
        if (at === -1) insert.push(line); else lines[at] = line + comment;
    }
    lines.splice(header + 1, 0, ...insert);
    return lines.join(eol) + (trailing ? eol : '');
}

// JSON with object keys sorted, so two parses compare equal whatever the key order.
function canonicalJson(v) {
    return JSON.stringify(v, (_, x) => (x && typeof x === 'object' && !Array.isArray(x)
        ? Object.fromEntries(Object.keys(x).sort().map((k) => [k, x[k]])) : x));
}

// Unix, launched through a symlink (npm's bin link): swap the package's bin/fuigo
// for a symlink to a sibling native binary, so every later launch is one exec.
// Windows keeps the node launcher (npm builds its cmd shims from it). A wrapper
// that is not a plain symlink (pnpm's shell shim) would run `node <binary>`, so
// it is left alone, as is any non-npm package manager. The launch environment has
// usually no npm_config_user_agent, so npm-only is decided by where the package
// lives (npm's global prefix, not a pnpm/yarn/bun store or a project) and by argv[1]
// being a symlink to the package's own bin/fuigo, which is what npm's bin link is.
// The native binary is a hard link to $FUIGO_HOME/bin/fuigo-<version> (a copy across filesystems), never a
// second decompression: `npm i -g` then removes only a link while a session still runs that file, and
// removing $FUIGO_HOME cannot leave the entry dangling.
function installBinLink(pkgBinDir, versionedPath, argv1) {
    if (IS_WINDOWS) return;
    if (globalInstallKind(pkgBinDir) !== 'npm') return;
    const agent = process.env.npm_config_user_agent;
    if (agent && !agent.startsWith('npm/')) return;
    const entryPath = path.join(pkgBinDir, 'fuigo');
    const nativePath = path.join(pkgBinDir, 'fuigo-native');
    const tmp = entryPath + `.link.${process.pid}`;
    try {
        if (fs.lstatSync(entryPath).isSymbolicLink()) return;
        if (!argv1 || !fs.lstatSync(argv1).isSymbolicLink()
            || fs.realpathSync(argv1) !== fs.realpathSync(entryPath)) return;
        if (!linkOrCopy(versionedPath, nativePath)) return;
        try { fs.unlinkSync(tmp); } catch {}
        fs.symlinkSync('./fuigo-native', tmp);
        fs.renameSync(tmp, entryPath);
    } catch (e) {
        // Losing the link only costs latency; the node launcher still works.
        debug(`bin link not installed: ${e.message}`);
        try { fs.unlinkSync(tmp); } catch {}
    }
}

// Put `src` at `dest` via a temp name and a rename: a hard link, else a copy (another filesystem).
function linkOrCopy(src, dest) {
    const tmp = `${dest}.tmp.${process.pid}`;
    try {
        try { fs.unlinkSync(tmp); } catch {}
        try {
            fs.linkSync(src, tmp);
        } catch {
            fs.copyFileSync(src, tmp);
            if (!IS_WINDOWS) fs.chmodSync(tmp, 0o755);
        }
        if (fs.statSync(tmp).size === 0) return false;
        fs.renameSync(tmp, dest);
        return true;
    } catch {
        return false;
    } finally {
        try { fs.unlinkSync(tmp); } catch {}
    }
}

// A project-local copy whose node_modules is read-only cannot decompress beside itself: put the binary in
// a per-user cache instead, keyed by version and payload, written to a temp name and renamed into place.
function userCacheBinary(version, brotliPath, binaryPath, pkgBinDir) {
    const key = crypto.createHash('sha256').update(installStamp(version, pkgBinDir, brotliPath, binaryPath)).digest('hex').slice(0, 16);
    for (const dir of userCacheDirs()) {
        try {
            fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
            if (!secureEntry(dir, true)) continue;
            const dest = path.join(dir, `fuigo-${version}-${key}${EXE}`);
            if (secureEntry(dest, false) && fs.statSync(dest).size > 0) {
                const now = new Date();
                try { fs.utimesSync(dest, now, now); } catch {}
                pruneUserCache(dir, dest);
                return dest;
            }
            if (writeVendorBinary(brotliPath, binaryPath, dest)) { pruneUserCache(dir, dest); return dest; }
        } catch {}
    }
    return null;
}

// Keep the binary in use and the most recently used other one; remove older cached binaries.
function pruneUserCache(dir, keep) {
    try {
        const others = fs.readdirSync(dir)
            .filter((e) => /^fuigo-.+-[0-9a-f]{16}(\.exe)?$/.test(e) && path.join(dir, e) !== keep)
            .map((e) => path.join(dir, e))
            .filter((f) => secureEntry(f, false))
            .sort((a, b) => fs.statSync(b).mtimeMs - fs.statSync(a).mtimeMs);
        for (const f of others.slice(1)) { try { fs.unlinkSync(f); } catch {} } // a running Windows exe stays
    } catch {}
}

function generateCompletions(fuigoHome, fuigoPath) {
    if (process.env.FUIGO_INSTALL_COMPLETIONS !== '1' || IS_WINDOWS) return;
    try {
        const dir = path.join(fuigoHome, 'completions');
        const targets = [['bash', path.join(dir, 'bash', 'fuigo.bash')], ['zsh', path.join(dir, 'zsh', '_fuigo')]];
        for (const [shell, out] of targets) {
            fs.mkdirSync(path.dirname(out), { recursive: true });
            const res = spawnSync(fuigoPath, ['completions', shell], { encoding: 'utf8' });
            if (res.status === 0) fs.writeFileSync(out, res.stdout);
        }
    } catch {}
}

// The setup step runs `node fuigo-bootstrap.js`, so argv[1] is not npm's bin link; the link
// the user's PATH holds is <prefix>/bin/fuigo for <prefix>/lib/node_modules/fuigo.
function npmBinLinkFor(pkgBinDir) {
    try {
        const pkgDir = path.dirname(fs.realpathSync(pkgBinDir));
        return path.join(path.dirname(path.dirname(path.dirname(pkgDir))), 'bin', 'fuigo');
    } catch {
        return null;
    }
}

// Install for `version` from the platform package; returns the canonical path,
// or null when the caller should launch in place instead.
// `globalKind` is the package's globalInstallKind: a pnpm/yarn/bun/Volta global ('other') does not record
// npm as the installer in config.toml.
function installCanonical({ fuigoHome, version, brotliPath, binaryPath, stamp, pkgBinDir, argv1, installOnly, globalKind }) {
    try {
        const canonicalDir = path.join(fuigoHome, 'bin');
        ensureFuigoHome(fuigoHome);
        fs.mkdirSync(canonicalDir, { recursive: true });
        const versionedName = `fuigo-${version}${EXE}`;
        const versionedPath = path.join(canonicalDir, versionedName);
        const canonicalPath = path.join(canonicalDir, `fuigo${EXE}`);
        // 'kept': this version's file could not be replaced with the payload, so no stamp may claim it.
        const placed = installVendorBinary(brotliPath, binaryPath, versionedPath);
        if (!placed) return null;
        swapCanonical(canonicalPath, versionedName, versionedPath);
        if (!fs.existsSync(canonicalPath)) return null; // a broken wire-up is not success
        if (installOnly && !IS_WINDOWS && fs.readlinkSync(canonicalPath) !== versionedName) return null;
        cleanupOldVersions(canonicalDir, 'fuigo', version);
        cleanupOldVersions(canonicalDir, 'fuigo-pager', version);
        if (globalKind !== 'other') {
            try { writeInstallerConfig(fuigoHome); } catch (e) { debug(`config.toml not written: ${e.message}`); }
        }
        // Only a binary from this package may become the npm entry: a kept one would end the retries.
        if (placed === true) installBinLink(pkgBinDir, versionedPath, installOnly ? npmBinLinkFor(pkgBinDir) : argv1);
        generateCompletions(fuigoHome, canonicalPath);
        // Last: a stamp only ever describes a completed install. A kept one is stamped as kept, with its time,
        // so launches retry it now and then (see isKeptRecently) instead of on every launch.
        const written = placed === true ? stamp : `${stamp}\nkept ${Date.now()}`;
        try { fs.writeFileSync(path.join(canonicalDir, STAMP_NAME), written); } catch {}
        return canonicalPath;
    } catch (e) {
        debug(`install failed: ${e.message}`);
        return null;
    }
}

module.exports = { installCanonical, writeVendorBinary, userCacheBinary, cleanupOldVersions, byVersionDescending, writeInstallerConfig, patchCliKeys, swapCanonical };
