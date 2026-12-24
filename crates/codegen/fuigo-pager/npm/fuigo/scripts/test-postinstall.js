#!/usr/bin/env node
// Tests for the versioned-binary + symlink installation logic used by
// bin/fuigo-install.js and bin/fuigo-bootstrap.js (there is no npm postinstall script).
//
// Run with:  node scripts/test-fuigo-install.js
//
// Uses only Node.js built-in modules (no test framework needed).

const fs = require('fs');
const path = require('path');
const os = require('os');
const zlib = require('zlib');
const assert = require('assert');

let passed = 0;
let failed = 0;

function test(name, fn) {
    try {
        fn();
        console.log(`  ✓ ${name}`);
        passed++;
    } catch (e) {
        console.error(`  ✗ ${name}`);
        console.error(`    ${e.message}`);
        failed++;
    }
}

function makeTmpDir() {
    return fs.mkdtempSync(path.join(os.tmpdir(), 'fuigo-test-'));
}

function cleanup(dir) {
    fs.rmSync(dir, { recursive: true, force: true });
}

// ─── Extracted logic (mirrors bin/fuigo-install.js and bin/fuigo-bootstrap.js) ─

/** Comparator: sort "<prefix>X.Y.Z" filenames by version, newest first. */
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

/** Install a versioned binary + atomic symlink (same as fuigo-install.js). */
function installVersionedBinary(vendoredBinPath, version, canonicalDir) {
    const canonicalPath = path.join(canonicalDir, 'fuigo');
    fs.mkdirSync(canonicalDir, { recursive: true });

    const versionedName = `fuigo-${version}`;
    const versionedPath = path.join(canonicalDir, versionedName);

    if (!fs.existsSync(versionedPath)) {
        const tmpPath = versionedPath + `.tmp.${process.pid}`;
        try {
            fs.copyFileSync(vendoredBinPath, tmpPath);
            fs.chmodSync(tmpPath, 0o755);
            fs.renameSync(tmpPath, versionedPath);
        } finally {
            try { fs.unlinkSync(tmpPath); } catch {}
        }
    }

    const tmpLink = canonicalPath + `.link.${process.pid}`;
    try { fs.unlinkSync(tmpLink); } catch {}
    fs.symlinkSync(versionedName, tmpLink);
    fs.renameSync(tmpLink, canonicalPath);

    return { canonicalPath, versionedPath, versionedName };
}

// audit S8-F8: these tests run the SHIPPED cleanup (bin/fuigo-install.js), not a copy. The shipped
// function spares fresh files, symlinks and binaries in use, so the helpers below age every file in
// the directory first; the dedicated tests further down cover the sparing rules.
const shippedInstall = require('../bin/fuigo-install.js');
const AN_HOUR_AND_MORE = 3 * 60 * 60 * 1000;
function ageFiles(dir) {
    const old = new Date(Date.now() - AN_HOUR_AND_MORE);
    for (const e of fs.readdirSync(dir)) {
        try { fs.lutimesSync(path.join(dir, e), old, old); } catch {}
    }
}
const notInUse = { isInUse: () => false };

// A stand-in for @iarna/toml (the release job does not `npm install`) covering the TOML these tests write:
// [a.b] tables, `key = <JSON value>` lines and comments. A repeated key or table, or any other line, fails
// to parse as real TOML would. stringify throws: the installer must never re-serialize the user's file.
function miniTomlModule() {
    return {
        parse(text) {
            const root = {};
            const tables = new Set();
            let cur = root;
            for (const raw of text.split(/\r?\n/)) {
                const line = raw.trim();
                if (line === '' || line.startsWith('#')) continue;
                let m = /^\[\s*([A-Za-z0-9_.-]+)\s*\]\s*(#.*)?$/.exec(line);
                if (m) {
                    if (tables.has(m[1])) throw new Error(`table [${m[1]}] defined twice`);
                    tables.add(m[1]);
                    cur = root;
                    for (const k of m[1].split('.')) {
                        if (cur[k] === undefined) cur[k] = {};
                        if (typeof cur[k] !== 'object') throw new Error(`${k} is not a table`);
                        cur = cur[k];
                    }
                    continue;
                }
                m = /^([A-Za-z0-9_-]+)\s*=\s*(.+)$/.exec(line);
                if (!m || m[1] in cur) throw new Error(`invalid line: ${raw}`);
                cur[m[1]] = JSON.parse(m[2].replace(/\s+#[^"]*$/, '')); // drop a trailing comment
            }
            return root;
        },
        stringify() { throw new Error('config.toml must not be re-serialized'); },
    };
}
const MINI_TOML = `module.exports = (${miniTomlModule})();`;

/** Cleanup old versioned binaries through the shipped function. */
function cleanupOldVersions(canonicalDir, currentVersionedName) {
    ageFiles(canonicalDir);
    shippedInstall.cleanupOldVersions(canonicalDir, 'fuigo', currentVersionedName.slice('fuigo-'.length), notInUse);
}

/** Fuigo bin dir resolution (mirrors bin/fuigo-install.js and bin/fuigo-bootstrap.js). */
function resolveFuigoBinDir(env, homedir) {
    const fuigoHome = env.FUIGO_HOME ?? path.join(homedir, '.fuigo');
    return path.join(fuigoHome, 'bin');
}

/** Write the shipped binary to destPath (mirrors writeVendorBinary). */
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
        fs.chmodSync(tmp, 0o755);
        fs.renameSync(tmp, destPath);
        return true;
    } catch {
        return false;
    } finally {
        try { fs.unlinkSync(tmp); } catch {}
    }
}

/** Decompress a compressed binary into the bin dir (mirrors installBinary). */
function installBinaryFromBrotli(brotliPath, version, canonicalDir) {
    fs.mkdirSync(canonicalDir, { recursive: true });
    const versionedName = `fuigo-${version}`;
    const versionedPath = path.join(canonicalDir, versionedName);
    const canonicalPath = path.join(canonicalDir, 'fuigo');

    if (!fs.existsSync(versionedPath)) {
        const tmpPath = versionedPath + `.tmp.${process.pid}`;
        try {
            const decompressed = zlib.brotliDecompressSync(fs.readFileSync(brotliPath));
            fs.writeFileSync(tmpPath, decompressed);
            fs.chmodSync(tmpPath, 0o755);
            fs.renameSync(tmpPath, versionedPath);
        } finally {
            try { fs.unlinkSync(tmpPath); } catch {}
        }
    }

    const tmpLink = canonicalPath + `.link.${process.pid}`;
    try { fs.unlinkSync(tmpLink); } catch {}
    fs.symlinkSync(versionedName, tmpLink);
    fs.renameSync(tmpLink, canonicalPath);

    return { canonicalPath, versionedPath, versionedName };
}

/** Install the shipped binary into the bin dir (same as bin/fuigo-bootstrap.js). */
function bootstrapCanonical(vendoredBinPath, version, canonicalDir) {
    const canonicalPath = path.join(canonicalDir, 'fuigo');
    try {
        fs.mkdirSync(canonicalDir, { recursive: true });
        const versionedName = `fuigo-${version}`;
        const versionedPath = path.join(canonicalDir, versionedName);
        if (!fs.existsSync(versionedPath)) {
            const tmpPath = versionedPath + `.tmp.${process.pid}`;
            fs.copyFileSync(vendoredBinPath, tmpPath);
            fs.chmodSync(tmpPath, 0o755);
            fs.renameSync(tmpPath, versionedPath);
        }
        const tmpLink = canonicalPath + `.link.${process.pid}`;
        try { fs.unlinkSync(tmpLink); } catch {}
        fs.symlinkSync(versionedName, tmpLink);
        fs.renameSync(tmpLink, canonicalPath);
        return canonicalPath;
    } catch {
        return vendoredBinPath;
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Install + Symlink Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('install + symlink tests\n');

test('creates versioned binary and symlink on fresh install', () => {
    const dir = makeTmpDir();
    try {
        const vendored = path.join(dir, 'vendored-fuigo');
        fs.writeFileSync(vendored, 'binary-content-v1');

        const binDir = path.join(dir, 'bin');
        const result = installVersionedBinary(vendored, '0.1.140', binDir);

        // Versioned file should exist
        assert.ok(fs.existsSync(result.versionedPath), 'versioned binary should exist');
        assert.strictEqual(fs.readFileSync(result.versionedPath, 'utf8'), 'binary-content-v1');

        // Canonical path should be a symlink
        const stat = fs.lstatSync(result.canonicalPath);
        assert.ok(stat.isSymbolicLink(), 'canonical path should be a symlink');

        // Symlink should point to the versioned name (relative)
        const target = fs.readlinkSync(result.canonicalPath);
        assert.strictEqual(target, 'fuigo-0.1.140');

        // Reading through the symlink should return the binary content
        assert.strictEqual(fs.readFileSync(result.canonicalPath, 'utf8'), 'binary-content-v1');
    } finally {
        cleanup(dir);
    }
});

test('upgrade swaps symlink and preserves old binary', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');

        // Install v1
        const vendored_v1 = path.join(dir, 'vendored-v1');
        fs.writeFileSync(vendored_v1, 'v1-content');
        installVersionedBinary(vendored_v1, '0.1.140', binDir);

        // Install v2
        const vendored_v2 = path.join(dir, 'vendored-v2');
        fs.writeFileSync(vendored_v2, 'v2-content');
        const result = installVersionedBinary(vendored_v2, '0.1.141', binDir);

        // Symlink now points to v2
        assert.strictEqual(fs.readlinkSync(result.canonicalPath), 'fuigo-0.1.141');
        assert.strictEqual(fs.readFileSync(result.canonicalPath, 'utf8'), 'v2-content');

        // Old v1 binary MUST still exist on disk (this is the key safety property)
        const oldBinary = path.join(binDir, 'fuigo-0.1.140');
        assert.ok(fs.existsSync(oldBinary), 'old versioned binary must not be deleted');
        assert.strictEqual(fs.readFileSync(oldBinary, 'utf8'), 'v1-content');
    } finally {
        cleanup(dir);
    }
});

test('idempotent: reinstalling same version does not re-copy', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');

        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'original');
        installVersionedBinary(vendored, '0.1.140', binDir);

        // Modify vendored source (simulate npm replacing it)
        fs.writeFileSync(vendored, 'replaced-by-npm');

        // Re-run postinstall with same version
        installVersionedBinary(vendored, '0.1.140', binDir);

        // Versioned binary should NOT have been replaced (existsSync guard)
        const versionedPath = path.join(binDir, 'fuigo-0.1.140');
        assert.strictEqual(fs.readFileSync(versionedPath, 'utf8'), 'original');
    } finally {
        cleanup(dir);
    }
});

test('symlink swap is atomic (no intermediate missing state)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const canonicalPath = path.join(binDir, 'fuigo');

        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'v1');
        installVersionedBinary(vendored, '0.1.140', binDir);
        assert.ok(fs.existsSync(canonicalPath), 'should exist after first install');

        // Upgrade
        fs.writeFileSync(vendored, 'v2');
        installVersionedBinary(vendored, '0.1.141', binDir);
        assert.ok(fs.existsSync(canonicalPath), 'should exist after upgrade');

        // No temp files left behind
        const entries = fs.readdirSync(binDir);
        const tempFiles = entries.filter(e => e.includes('.tmp.') || e.includes('.link.'));
        assert.strictEqual(tempFiles.length, 0, `temp files should be cleaned up, found: ${tempFiles}`);
    } finally {
        cleanup(dir);
    }
});

test('handles upgrade from old-style regular file to versioned symlink', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const canonicalPath = path.join(binDir, 'fuigo');
        fs.mkdirSync(binDir, { recursive: true });

        // Simulate old installation: fuigo is a regular file
        fs.writeFileSync(canonicalPath, 'old-style-binary');
        assert.ok(!fs.lstatSync(canonicalPath).isSymbolicLink(), 'should be regular file initially');

        // Run new-style install
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'v2-content');
        installVersionedBinary(vendored, '0.1.141', binDir);

        // Should now be a symlink
        assert.ok(fs.lstatSync(canonicalPath).isSymbolicLink(), 'should be symlink after install');
        assert.strictEqual(fs.readFileSync(canonicalPath, 'utf8'), 'v2-content');
    } finally {
        cleanup(dir);
    }
});

test('handles broken symlink (target deleted externally)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Create a broken symlink (points to a file that doesn't exist)
        const canonicalPath = path.join(binDir, 'fuigo');
        fs.symlinkSync('fuigo-0.1.99', canonicalPath);
        assert.ok(!fs.existsSync(canonicalPath), 'broken symlink should not "exist"');

        // Install should work and fix the broken symlink
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'fixed-content');
        const result = installVersionedBinary(vendored, '0.1.141', binDir);

        assert.ok(fs.existsSync(result.canonicalPath), 'symlink should now resolve');
        assert.strictEqual(fs.readFileSync(result.canonicalPath, 'utf8'), 'fixed-content');
    } finally {
        cleanup(dir);
    }
});

test('three sequential upgrades: v1 -> v2 -> v3 all coexist', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');

        fs.writeFileSync(vendored, 'content-v1');
        installVersionedBinary(vendored, '0.1.1', binDir);

        fs.writeFileSync(vendored, 'content-v2');
        installVersionedBinary(vendored, '0.1.2', binDir);

        fs.writeFileSync(vendored, 'content-v3');
        installVersionedBinary(vendored, '0.1.3', binDir);

        // Symlink points to latest
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.3');

        // All three versioned binaries still exist (no cleanup yet)
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.1')));
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.2')));
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.3')));
    } finally {
        cleanup(dir);
    }
});

test('file permissions are preserved (0o755)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'binary');

        const result = installVersionedBinary(vendored, '0.1.140', binDir);

        const mode = fs.statSync(result.versionedPath).mode & 0o777;
        assert.strictEqual(mode, 0o755, `expected 0755, got ${mode.toString(8)}`);
    } finally {
        cleanup(dir);
    }
});

// ═══════════════════════════════════════════════════════════════════════
// Cleanup / Semver Sort Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('\ncleanup + semver sort tests\n');

test('cleanup keeps N-1 version and removes older ones', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Create three old versioned binaries
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.138'), 'v138');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.139'), 'v139');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.140'), 'v140');
        // fuigo-0.1.141 is the current version (excluded from cleanup)
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'v141');

        cleanupOldVersions(binDir, 'fuigo-0.1.141');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'current should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'N-1 should be kept');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.139')), 'N-2 should be removed');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.138')), 'N-3 should be removed');
    } finally {
        cleanup(dir);
    }
});

test('cleanup with only one old version keeps it', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.140'), 'v140');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'v141');

        cleanupOldVersions(binDir, 'fuigo-0.1.141');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'single old version should be kept');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'current should exist');
    } finally {
        cleanup(dir);
    }
});

test('cleanup with no old versions is a no-op', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Only the current version exists
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'v141');

        cleanupOldVersions(binDir, 'fuigo-0.1.141');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'current should still exist');
        const entries = fs.readdirSync(binDir).filter(e => e.startsWith('fuigo-'));
        assert.strictEqual(entries.length, 1, 'should only have current version');
    } finally {
        cleanup(dir);
    }
});

test('cleanup ignores .tmp. and .link. files', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'current');
        // Leftover temp files from a crashed install
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.140.tmp.12345'), 'crashed-tmp');
        fs.writeFileSync(path.join(binDir, 'fuigo.link.12345'), 'crashed-link');

        cleanupOldVersions(binDir, 'fuigo-0.1.141');

        // Temp files should not be touched by cleanup (they're filtered out)
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140.tmp.12345')), 'tmp file should not be touched');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo.link.12345')), 'link file should not be touched');
    } finally {
        cleanup(dir);
    }
});

test('semver sort: 0.1.9 vs 0.1.10 (digit boundary)', () => {
    // Regression test: lexical sort puts '0.1.9' after '0.1.10' because '9' > '1'
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.8'), 'v8');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.9'), 'v9');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.10'), 'v10');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.11'), 'v11');

        cleanupOldVersions(binDir, 'fuigo-0.1.11');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.11')), 'current should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.10')), '0.1.10 should be kept (N-1)');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.9')), '0.1.9 should be removed');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.8')), '0.1.8 should be removed');
    } finally {
        cleanup(dir);
    }
});

test('semver sort: major version boundary (0.x vs 1.x)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        fs.writeFileSync(path.join(binDir, 'fuigo-0.9.99'), 'old');
        fs.writeFileSync(path.join(binDir, 'fuigo-1.0.0'), 'v1');
        fs.writeFileSync(path.join(binDir, 'fuigo-1.0.1'), 'current');

        cleanupOldVersions(binDir, 'fuigo-1.0.1');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-1.0.0')), '1.0.0 should be kept (N-1)');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.9.99')), '0.9.99 should be removed');
    } finally {
        cleanup(dir);
    }
});

test('semver sort: minor version boundary (0.1.x vs 0.2.x)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.999'), 'old');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.2.0'), 'v2');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.2.1'), 'current');

        cleanupOldVersions(binDir, 'fuigo-0.2.1');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.2.0')), '0.2.0 should be kept (N-1)');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.999')), '0.1.999 should be removed');
    } finally {
        cleanup(dir);
    }
});

test('shipped cleanup spares a just-written older binary, a symlink and a binary in use', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });
        for (const v of ['0.1.137', '0.1.138', '0.1.139', '0.1.140', '0.1.141']) {
            fs.writeFileSync(path.join(binDir, `fuigo-${v}`), `v${v}`);
        }
        // 0.1.140 is N-1 (kept by rank). 0.1.139 is fresh, 0.1.138 is in use, 0.1.137 is a symlink.
        fs.rmSync(path.join(binDir, 'fuigo-0.1.137'));
        fs.symlinkSync('fuigo-0.1.141', path.join(binDir, 'fuigo-0.1.137'));
        const old = new Date(Date.now() - AN_HOUR_AND_MORE);
        fs.utimesSync(path.join(binDir, 'fuigo-0.1.138'), old, old);
        const inUse = (f) => path.basename(f) === 'fuigo-0.1.138';
        shippedInstall.cleanupOldVersions(binDir, 'fuigo', '0.1.141', { isInUse: inUse });
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.139')), 'a fresh older binary must survive');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.138')), 'a binary in use must survive');
        assert.ok(fs.lstatSync(path.join(binDir, 'fuigo-0.1.137')).isSymbolicLink(), 'a symlink must survive');
        // Once old and idle, the same binary is removed.
        fs.utimesSync(path.join(binDir, 'fuigo-0.1.139'), old, old);
        shippedInstall.cleanupOldVersions(binDir, 'fuigo', '0.1.141', { isInUse: () => false });
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.138')), 'an idle old binary is pruned');
    } finally {
        cleanup(dir);
    }
});

test('byVersionDescending: unit test comparator directly', () => {
    const input = ['fuigo-0.1.9', 'fuigo-0.1.10', 'fuigo-0.1.2', 'fuigo-1.0.0', 'fuigo-0.2.0'];
    const sorted = [...input].sort(byVersionDescending('fuigo-'));
    assert.deepStrictEqual(sorted, [
        'fuigo-1.0.0',
        'fuigo-0.2.0',
        'fuigo-0.1.10',
        'fuigo-0.1.9',
        'fuigo-0.1.2',
    ]);
});

// ═══════════════════════════════════════════════════════════════════════
// Bootstrap Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('\nbootstrap tests\n');

test('bootstrapCanonical creates versioned binary from vendored', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored-fuigo');
        fs.writeFileSync(vendored, 'vendored-content');

        const result = bootstrapCanonical(vendored, '0.1.140', binDir);

        assert.strictEqual(result, path.join(binDir, 'fuigo'));
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'versioned binary should exist');
        assert.ok(fs.lstatSync(result).isSymbolicLink(), 'canonical should be symlink');
        assert.strictEqual(fs.readFileSync(result, 'utf8'), 'vendored-content');
    } finally {
        cleanup(dir);
    }
});

test('bootstrapCanonical is idempotent', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored-fuigo');
        fs.writeFileSync(vendored, 'original-content');

        bootstrapCanonical(vendored, '0.1.140', binDir);

        // Change vendored content (simulating npm update)
        fs.writeFileSync(vendored, 'npm-replaced-content');

        // Second bootstrap should not overwrite existing versioned binary
        const result = bootstrapCanonical(vendored, '0.1.140', binDir);

        assert.strictEqual(
            fs.readFileSync(path.join(binDir, 'fuigo-0.1.140'), 'utf8'),
            'original-content',
            'should keep original, not npm-replaced version'
        );
    } finally {
        cleanup(dir);
    }
});

test('bootstrapCanonical returns vendored path on failure', () => {
    // If the canonical dir can't be created (e.g. permission denied),
    // bootstrap should gracefully fall back to the vendored binary.
    const dir = makeTmpDir();
    try {
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'fallback');

        // Create a regular file where the dir should be — mkdirSync will fail.
        const blockerFile = path.join(dir, 'blocked');
        fs.writeFileSync(blockerFile, 'I am a file, not a directory');
        const impossibleDir = path.join(blockerFile, 'subdir');

        const result = bootstrapCanonical(vendored, '0.1.140', impossibleDir);

        assert.strictEqual(result, vendored, 'should fall back to vendored path');
    } finally {
        cleanup(dir);
    }
});

test('bootstrapCanonical works when canonical already exists (different version)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');

        // Install v1 via postinstall
        const vendored1 = path.join(dir, 'vendored-v1');
        fs.writeFileSync(vendored1, 'v1');
        installVersionedBinary(vendored1, '0.1.140', binDir);

        // Bootstrap with v2 (simulates the launcher running a newer vendored binary)
        const vendored2 = path.join(dir, 'vendored-v2');
        fs.writeFileSync(vendored2, 'v2');
        const result = bootstrapCanonical(vendored2, '0.1.141', binDir);

        assert.strictEqual(result, path.join(binDir, 'fuigo'));
        // Symlink should now point to v2
        assert.strictEqual(fs.readlinkSync(result), 'fuigo-0.1.141');
        // v1 should still exist
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'old version should still exist');
    } finally {
        cleanup(dir);
    }
});

// ═══════════════════════════════════════════════════════════════════════
// End-to-end Scenario Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('\nend-to-end scenario tests\n');

test('full lifecycle: install, upgrade, cleanup', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');

        // v1: fresh install
        fs.writeFileSync(vendored, 'v1');
        installVersionedBinary(vendored, '0.1.140', binDir);

        // v2: upgrade
        fs.writeFileSync(vendored, 'v2');
        installVersionedBinary(vendored, '0.1.141', binDir);

        // v3: another upgrade
        fs.writeFileSync(vendored, 'v3');
        installVersionedBinary(vendored, '0.1.142', binDir);
        cleanupOldVersions(binDir, 'fuigo-0.1.142');

        // Current (v3) + N-1 (v2) should exist; v1 removed
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.142')), 'v3 should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'v2 should be kept (N-1)');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'v1 should be removed');

        // Canonical symlink points to v3
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.142');
        assert.strictEqual(fs.readFileSync(path.join(binDir, 'fuigo'), 'utf8'), 'v3');
    } finally {
        cleanup(dir);
    }
});

test('downgrade: installing older version than current', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');

        // Install v2 first
        fs.writeFileSync(vendored, 'v2');
        installVersionedBinary(vendored, '0.1.141', binDir);

        // Downgrade to v1
        fs.writeFileSync(vendored, 'v1');
        installVersionedBinary(vendored, '0.1.140', binDir);

        // Symlink should now point to v1
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.140');
        assert.strictEqual(fs.readFileSync(path.join(binDir, 'fuigo'), 'utf8'), 'v1');

        // v2 should still exist (never delete old binaries during install)
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'v2 should still exist');
    } finally {
        cleanup(dir);
    }
});

test('non-fuigo files in bin dir are not touched by cleanup', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Non-fuigo files
        fs.writeFileSync(path.join(binDir, 'other-tool'), 'should-stay');
        fs.writeFileSync(path.join(binDir, 'README.md'), 'should-stay');

        // Fuigo versions
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.138'), 'old1');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.139'), 'old2');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.140'), 'current');

        cleanupOldVersions(binDir, 'fuigo-0.1.140');

        assert.ok(fs.existsSync(path.join(binDir, 'other-tool')), 'non-fuigo file should not be touched');
        assert.ok(fs.existsSync(path.join(binDir, 'README.md')), 'non-fuigo file should not be touched');
    } finally {
        cleanup(dir);
    }
});

test('cleanup deletes only exact versioned binaries, never a user file or folder that shares the prefix', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });
        for (const f of ['fuigo-1.0.52', 'fuigo-1.0.51', 'fuigo-1.0.50', 'fuigo-1.0.49-alpha.2',
            'fuigo-1.0.48.patch', 'fuigo-1.0.47-backup', 'fuigo-1.0.46.txt', 'fuigo-1.0.44+local']) {
            fs.writeFileSync(path.join(binDir, f), f);
        }
        fs.mkdirSync(path.join(binDir, 'fuigo-1.0.45'));
        ageFiles(binDir);
        shippedInstall.cleanupOldVersions(binDir, 'fuigo', '1.0.52', notInUse);
        assert.deepStrictEqual(fs.readdirSync(binDir).sort(), ['fuigo-1.0.44+local', 'fuigo-1.0.45', 'fuigo-1.0.46.txt',
            'fuigo-1.0.47-backup', 'fuigo-1.0.48.patch', 'fuigo-1.0.51', 'fuigo-1.0.52'],
            'only the old release binaries go; the previous one stays');
    } finally {
        cleanup(dir);
    }
});

test('cleanup never deletes the binary fuigo currently links to, even an old one', () => {
    if (process.platform === 'win32') return; // the canonical binary is a copy there, not a link
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });
        for (const v of ['1.0.53', '1.0.52', '1.0.51', '1.0.50']) fs.writeFileSync(path.join(binDir, `fuigo-${v}`), v);
        // Another install switched the link to an older version after this one swapped it.
        fs.symlinkSync('fuigo-1.0.50', path.join(binDir, 'fuigo'));
        ageFiles(binDir);
        shippedInstall.cleanupOldVersions(binDir, 'fuigo', '1.0.53', notInUse);
        assert.deepStrictEqual(fs.readdirSync(binDir).sort(), ['fuigo', 'fuigo-1.0.50', 'fuigo-1.0.52', 'fuigo-1.0.53'],
            'the linked target, the current and the previous binary stay');
        assert.strictEqual(fs.readFileSync(path.join(binDir, 'fuigo'), 'utf8'), '1.0.50');
    } finally {
        cleanup(dir);
    }
});

// ═══════════════════════════════════════════════════════════════════════
// fuigo vs fuigo-pager Isolation Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('\nfuigo vs fuigo-pager isolation tests\n');

/** Cleanup for a named binary through the shipped function. */
function cleanupOldVersionsNamed(canonicalDir, binName, version) {
    ageFiles(canonicalDir);
    shippedInstall.cleanupOldVersions(canonicalDir, binName, version, notInUse);
}

/** Install a named binary (mirrors fuigo-install.js installBinary). */
function installNamedBinary(vendoredBinPath, binName, version, canonicalDir) {
    fs.mkdirSync(canonicalDir, { recursive: true });
    const versionedName = `${binName}-${version}`;
    const versionedPath = path.join(canonicalDir, versionedName);
    const canonicalPath = path.join(canonicalDir, binName);

    if (!fs.existsSync(versionedPath)) {
        const tmpPath = versionedPath + `.tmp.${process.pid}`;
        try {
            fs.copyFileSync(vendoredBinPath, tmpPath);
            fs.chmodSync(tmpPath, 0o755);
            fs.renameSync(tmpPath, versionedPath);
        } finally {
            try { fs.unlinkSync(tmpPath); } catch {}
        }
    }

    const tmpLink = canonicalPath + `.link.${process.pid}`;
    try { fs.unlinkSync(tmpLink); } catch {}
    fs.symlinkSync(versionedName, tmpLink);
    fs.renameSync(tmpLink, canonicalPath);

    return { canonicalPath, versionedPath, versionedName };
}

test('installing both fuigo and fuigo-pager creates independent symlinks', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'fuigo-binary');
        const vendoredPager = path.join(dir, 'vendored-pager');
        fs.writeFileSync(vendoredPager, 'pager-binary');

        installNamedBinary(vendored, 'fuigo', '0.1.141', binDir);
        installNamedBinary(vendoredPager, 'fuigo-pager', '0.1.141', binDir);

        // Both symlinks exist and point to correct targets
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.141');
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo-pager')), 'fuigo-pager-0.1.141');

        // Both versioned files exist with correct content
        assert.strictEqual(fs.readFileSync(path.join(binDir, 'fuigo-0.1.141'), 'utf8'), 'fuigo-binary');
        assert.strictEqual(fs.readFileSync(path.join(binDir, 'fuigo-pager-0.1.141'), 'utf8'), 'pager-binary');
    } finally {
        cleanup(dir);
    }
});

test('cleanup of fuigo-* does not remove fuigo-pager-*', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Old fuigo versions
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.138'), 'old-grok-1');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.139'), 'old-grok-2');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.140'), 'old-grok-3');
        // Current fuigo
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'current-fuigo');

        // fuigo-pager versions (should not be touched)
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.138'), 'old-pager-1');
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.139'), 'old-pager-2');
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.141'), 'current-pager');

        cleanupOldVersionsNamed(binDir, 'fuigo', '0.1.141');

        // fuigo cleanup: current + N-1 kept, older removed
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'current fuigo should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.140')), 'N-1 fuigo should be kept');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.139')), 'N-2 fuigo should be removed');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.138')), 'N-3 fuigo should be removed');

        // ALL fuigo-pager versions must be untouched
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.138')), 'fuigo-pager-0.1.138 must survive fuigo cleanup');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.139')), 'fuigo-pager-0.1.139 must survive fuigo cleanup');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.141')), 'fuigo-pager-0.1.141 must survive fuigo cleanup');
    } finally {
        cleanup(dir);
    }
});

test('cleanup of fuigo-pager-* does not remove fuigo-*', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // fuigo versions (should not be touched)
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.138'), 'old-grok-1');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.139'), 'old-grok-2');
        fs.writeFileSync(path.join(binDir, 'fuigo-0.1.141'), 'current-fuigo');

        // Old fuigo-pager versions
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.138'), 'old-pager-1');
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.139'), 'old-pager-2');
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.140'), 'old-pager-3');
        // Current pager
        fs.writeFileSync(path.join(binDir, 'fuigo-pager-0.1.141'), 'current-pager');

        cleanupOldVersionsNamed(binDir, 'fuigo-pager', '0.1.141');

        // fuigo-pager cleanup: current + N-1 kept, older removed
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.141')), 'current pager should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.140')), 'N-1 pager should be kept');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.139')), 'N-2 pager should be removed');
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.138')), 'N-3 pager should be removed');

        // ALL fuigo versions must be untouched
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.138')), 'fuigo-0.1.138 must survive pager cleanup');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.139')), 'fuigo-0.1.139 must survive pager cleanup');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')), 'fuigo-0.1.141 must survive pager cleanup');
    } finally {
        cleanup(dir);
    }
});

test('full dual-binary lifecycle: install, upgrade, cleanup both', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');
        const vendoredPager = path.join(dir, 'vendored-pager');

        // v1
        fs.writeFileSync(vendored, 'fuigo-v1');
        fs.writeFileSync(vendoredPager, 'pager-v1');
        installNamedBinary(vendored, 'fuigo', '0.1.140', binDir);
        installNamedBinary(vendoredPager, 'fuigo-pager', '0.1.140', binDir);

        // v2
        fs.writeFileSync(vendored, 'fuigo-v2');
        fs.writeFileSync(vendoredPager, 'pager-v2');
        installNamedBinary(vendored, 'fuigo', '0.1.141', binDir);
        installNamedBinary(vendoredPager, 'fuigo-pager', '0.1.141', binDir);

        // v3
        fs.writeFileSync(vendored, 'fuigo-v3');
        fs.writeFileSync(vendoredPager, 'pager-v3');
        installNamedBinary(vendored, 'fuigo', '0.1.142', binDir);
        installNamedBinary(vendoredPager, 'fuigo-pager', '0.1.142', binDir);

        // Cleanup both independently
        cleanupOldVersionsNamed(binDir, 'fuigo', '0.1.142');
        cleanupOldVersionsNamed(binDir, 'fuigo-pager', '0.1.142');

        // Current + N-1 for each
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.142')));
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.141')));
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-0.1.140')));

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.142')));
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.141')));
        assert.ok(!fs.existsSync(path.join(binDir, 'fuigo-pager-0.1.140')));

        // Symlinks correct
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.142');
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo-pager')), 'fuigo-pager-0.1.142');
    } finally {
        cleanup(dir);
    }
});

// ═══════════════════════════════════════════════════════════════════════
// macOS-only Pager Platform Split Tests
// ═══════════════════════════════════════════════════════════════════════

console.log('\nmacOS-only pager platform split tests\n');

test('fuigo installs normally regardless of platform key', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored-fuigo');
        fs.writeFileSync(vendored, 'fuigo-binary');

        for (const platform of ['darwin-arm64', 'linux-x64', 'linux-arm64']) {
            const result = installNamedBinary(vendored, 'fuigo', '0.1.150', binDir);
            assert.ok(fs.existsSync(result.versionedPath), `fuigo should install for ${platform}`);
            assert.strictEqual(fs.readlinkSync(result.canonicalPath), 'fuigo-0.1.150');
        }
    } finally {
        cleanup(dir);
    }
});

test('fuigo-pager installs when vendored binary exists (darwin-arm64 path)', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendoredPager = path.join(dir, 'vendored-pager');
        fs.writeFileSync(vendoredPager, 'pager-binary');

        const result = installNamedBinary(vendoredPager, 'fuigo-pager', '0.1.150', binDir);
        assert.ok(fs.existsSync(result.versionedPath), 'pager versioned binary should exist');
        assert.strictEqual(fs.readlinkSync(result.canonicalPath), 'fuigo-pager-0.1.150');
        assert.strictEqual(fs.readFileSync(result.canonicalPath, 'utf8'), 'pager-binary');
    } finally {
        cleanup(dir);
    }
});

test('Linux pager vendor files are not required for fuigo install', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendorBase = path.join(dir, 'vendor');

        // Only darwin-arm64 pager exists (mirrors npm tarball)
        fs.mkdirSync(path.join(vendorBase, 'darwin-arm64'), { recursive: true });
        fs.writeFileSync(path.join(vendorBase, 'darwin-arm64', 'fuigo-pager'), 'mac-pager');

        // Linux pager vendor dirs exist but without pager binaries
        fs.mkdirSync(path.join(vendorBase, 'linux-x64'), { recursive: true });
        fs.mkdirSync(path.join(vendorBase, 'linux-arm64'), { recursive: true });

        // Verify no Linux pager binaries
        assert.ok(!fs.existsSync(path.join(vendorBase, 'linux-x64', 'fuigo-pager')));
        assert.ok(!fs.existsSync(path.join(vendorBase, 'linux-arm64', 'fuigo-pager')));

        // fuigo install should succeed independently
        const fuigoVendored = path.join(dir, 'vendored-fuigo');
        fs.writeFileSync(fuigoVendored, 'fuigo-linux');
        const result = installNamedBinary(fuigoVendored, 'fuigo', '0.1.150', binDir);
        assert.ok(fs.existsSync(result.versionedPath), 'fuigo should install without Linux pager');
    } finally {
        cleanup(dir);
    }
});

test('skipping pager install on Linux does not affect fuigo cleanup', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        const vendored = path.join(dir, 'vendored');

        // Install fuigo across two versions
        fs.writeFileSync(vendored, 'fuigo-v1');
        installNamedBinary(vendored, 'fuigo', '0.1.149', binDir);
        fs.writeFileSync(vendored, 'fuigo-v2');
        installNamedBinary(vendored, 'fuigo', '0.1.150', binDir);

        // Simulate Linux: only run fuigo cleanup, skip pager entirely
        cleanupOldVersionsNamed(binDir, 'fuigo', '0.1.150');

        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.150')), 'current fuigo should exist');
        assert.ok(fs.existsSync(path.join(binDir, 'fuigo-0.1.149')), 'N-1 fuigo should be kept');
        assert.strictEqual(fs.readlinkSync(path.join(binDir, 'fuigo')), 'fuigo-0.1.150');

        // No pager files should exist at all
        const entries = fs.readdirSync(binDir);
        const pagerEntries = entries.filter(e => e.includes('pager'));
        assert.strictEqual(pagerEntries.length, 0, 'no pager artifacts on Linux');
    } finally {
        cleanup(dir);
    }
});

test('canonical pager from non-npm install is preserved on Linux', () => {
    const dir = makeTmpDir();
    try {
        const binDir = path.join(dir, 'bin');
        fs.mkdirSync(binDir, { recursive: true });

        // Simulate pager installed by install-fuigo.sh (not npm)
        const pagerVersioned = path.join(binDir, 'fuigo-pager-0.1.150');
        fs.writeFileSync(pagerVersioned, 'installer-pager-binary');
        fs.chmodSync(pagerVersioned, 0o755);
        const pagerCanonical = path.join(binDir, 'fuigo-pager');
        fs.symlinkSync('fuigo-pager-0.1.150', pagerCanonical);

        // Run fuigo-only install + cleanup (simulating Linux postinstall)
        const vendored = path.join(dir, 'vendored');
        fs.writeFileSync(vendored, 'fuigo-binary');
        installNamedBinary(vendored, 'fuigo', '0.1.150', binDir);
        cleanupOldVersionsNamed(binDir, 'fuigo', '0.1.150');

        // Pager installed by other means must be untouched
        assert.ok(fs.existsSync(pagerCanonical), 'canonical pager should survive');
        assert.ok(fs.existsSync(pagerVersioned), 'versioned pager should survive');
        assert.strictEqual(fs.readlinkSync(pagerCanonical), 'fuigo-pager-0.1.150');
    } finally {
        cleanup(dir);
    }
});

console.log('\nfuigo home + brotli install tests\n');

test('resolveFuigoBinDir honors $FUIGO_HOME, else falls back to <home>/.fuigo/bin', () => {
    assert.strictEqual(
        resolveFuigoBinDir({ FUIGO_HOME: '/fast/local/.fuigo' }, '/home/alice'),
        path.join('/fast/local/.fuigo', 'bin'),
    );
    assert.strictEqual(
        resolveFuigoBinDir({}, '/home/alice'),
        path.join('/home/alice', '.fuigo', 'bin'),
    );
    assert.strictEqual(resolveFuigoBinDir({ FUIGO_HOME: '' }, '/home/alice'), path.join('', 'bin'));
});

test('writeVendorBinary returns false (not true) when the destination cannot be written', () => {
    const dir = makeTmpDir();
    try {
        const brotliPath = path.join(dir, 'fuigo.br');
        fs.writeFileSync(brotliPath, zlib.brotliCompressSync(Buffer.from('binary')));

        // A non-empty directory at destPath makes the final rename fail.
        const dest = path.join(dir, 'dest');
        fs.mkdirSync(dest);
        fs.writeFileSync(path.join(dest, 'child'), 'x');

        assert.strictEqual(writeVendorBinary(brotliPath, path.join(dir, 'raw'), dest), false);
        assert.ok(!fs.existsSync(`${dest}.tmp.${process.pid}`), 'temp file is cleaned up on failure');
    } finally {
        cleanup(dir);
    }
});

test('decompresses brotli into the canonical dir without duplicating into node_modules', () => {
    const dir = makeTmpDir();
    try {
        const vendorBin = path.join(dir, 'node_modules', 'bin');
        fs.mkdirSync(vendorBin, { recursive: true });
        const brotliPath = path.join(vendorBin, 'fuigo.br');
        fs.writeFileSync(brotliPath, zlib.brotliCompressSync(Buffer.from('native-binary-bytes')));

        const binDir = path.join(dir, '.fuigo', 'bin');
        const result = installBinaryFromBrotli(brotliPath, '0.1.220', binDir);

        assert.ok(fs.lstatSync(result.canonicalPath).isSymbolicLink());
        assert.strictEqual(fs.readFileSync(result.canonicalPath, 'utf8'), 'native-binary-bytes');
        assert.ok(!fs.existsSync(path.join(vendorBin, 'fuigo')), 'no uncompressed binary in node_modules');
        assert.ok(fs.existsSync(brotliPath), 'compressed .br payload is preserved');
    } finally {
        cleanup(dir);
    }
});

if (process.platform !== 'win32') {
    console.log('\nbin link tests\n');

    const { spawnSync } = require('child_process');

    /** Extract the native binary beside the entry and link to it (mirrors installBinLink). */
    function installBinLink(pkgBinDir, vendorBinary) {
        const nativePath = path.join(pkgBinDir, 'fuigo-native');
        if (!writeVendorBinary(vendorBinary + '.br', vendorBinary, nativePath)) {
            return;
        }
        const entryPath = path.join(pkgBinDir, 'fuigo');
        const tmp = entryPath + `.link.${process.pid}`;
        try { fs.unlinkSync(tmp); } catch {}
        fs.symlinkSync('./fuigo-native', tmp);
        fs.renameSync(tmp, entryPath);
    }

    test('bin entry links to the sibling native binary and launches with args', () => {
        const dir = makeTmpDir();
        try {
            const vendorBinary = path.join(dir, 'platform', 'bin', 'fuigo');
            fs.mkdirSync(path.dirname(vendorBinary), { recursive: true });
            fs.writeFileSync(vendorBinary, '#!/bin/sh\necho "REAL|$@"\n');

            // npm-style layout: the PATH entry is a symlink to the package entry.
            const pkgBinDir = path.join(dir, 'pkg-bin');
            const entryPath = path.join(pkgBinDir, 'fuigo');
            fs.mkdirSync(pkgBinDir, { recursive: true });
            fs.writeFileSync(entryPath, '#!/usr/bin/env node\n');
            const pathEntry = path.join(dir, 'npm-bin', 'fuigo');
            fs.mkdirSync(path.dirname(pathEntry), { recursive: true });
            fs.symlinkSync(entryPath, pathEntry);

            installBinLink(pkgBinDir, vendorBinary);

            assert.ok(fs.lstatSync(entryPath).isSymbolicLink(), 'entry should be a symlink');
            assert.strictEqual(fs.readlinkSync(entryPath), './fuigo-native');
            const res = spawnSync(pathEntry, ['hello', 'a b'], { encoding: 'utf8' });
            assert.strictEqual(res.status, 0, `launch failed: ${res.stderr}`);
            assert.strictEqual(res.stdout.trim(), 'REAL|hello a b');

            // Entry and binary share one lifetime: deleting unrelated state
            // (the fuigo home) cannot dangle the entry.
            const res2 = spawnSync(pathEntry, ['x'], { encoding: 'utf8' });
            assert.strictEqual(res2.stdout.trim(), 'REAL|x');
        } finally {
            cleanup(dir);
        }
    });

    test('replacing the entry twice leaves one valid link and no temp files', () => {
        const dir = makeTmpDir();
        try {
            const vendorBinary = path.join(dir, 'vendor', 'fuigo');
            fs.mkdirSync(path.dirname(vendorBinary), { recursive: true });
            fs.writeFileSync(vendorBinary, 'binary');
            const entryPath = path.join(dir, 'fuigo');
            fs.writeFileSync(entryPath, '#!/usr/bin/env node\n');

            installBinLink(dir, vendorBinary);
            installBinLink(dir, vendorBinary);

            assert.ok(fs.lstatSync(entryPath).isSymbolicLink());
            assert.strictEqual(fs.readFileSync(entryPath, 'utf8'), 'binary');
            assert.strictEqual(fs.readdirSync(dir).filter(e => e.includes('.link.') || e.includes('.tmp.')).length, 0, 'no temp files left');
        } finally {
            cleanup(dir);
        }
    });

    // Audit L2/L7, behaviour not source text (Fable delta-3): the old binaries are asked about in ONE lsof call, a
    // missing lsof counts every file as in use, and on Windows the registry is looked up with one command string
    // under a shell, never an args array (DEP0190).
    test('installer: one lsof call covers every old binary and its answer decides which are kept (audit L2/L7)', () => {
        const dir = makeTmpDir();
        const realPlatform = Object.getOwnPropertyDescriptor(process, 'platform');
        const realPath = process.env.PATH;
        try {
            const bin = path.join(dir, 'bin');
            fs.mkdirSync(bin);
            const log = path.join(dir, 'lsof.log');
            const fakeDir = path.join(dir, 'fake');
            fs.mkdirSync(fakeDir);
            // Prints the name line of the one file the "process" holds open (1.0.1) and logs every call.
            fs.writeFileSync(path.join(fakeDir, 'lsof'),
                `#!/bin/sh\necho "$@" >> '${log}'\nfor f in "$@"; do case "$f" in *fuigo-1.0.1) echo "n$f";; esac; done\n`,
                { mode: 0o755 });
            const old = Date.now() - 3 * 60 * 60 * 1000;
            for (const v of ['1.0.0', '1.0.1', '1.0.2', '1.0.3', '1.0.4']) {
                const f = path.join(bin, `fuigo-${v}`);
                fs.writeFileSync(f, 'x');
                fs.utimesSync(f, old / 1000, old / 1000);
            }
            Object.defineProperty(process, 'platform', { value: 'darwin' });
            process.env.PATH = `${fakeDir}${path.delimiter}${realPath}`;
            shippedInstall.cleanupOldVersions(bin, 'fuigo', '1.0.4', { now: Date.now() });
            const calls = fs.readFileSync(log, 'utf8').trim().split('\n');
            assert.strictEqual(calls.length, 1, `exactly one lsof call: ${calls}`);
            for (const v of ['1.0.0', '1.0.1', '1.0.2']) {
                assert.ok(calls[0].includes(`fuigo-${v}`), `the call names fuigo-${v}: ${calls[0]}`);
            }
            const left = fs.readdirSync(bin).sort();
            assert.deepStrictEqual(left, ['fuigo-1.0.1', 'fuigo-1.0.3', 'fuigo-1.0.4'],
                'the file lsof named, the previous version and the current one stay; the rest go');

            // No lsof at all: every candidate counts as in use and nothing is deleted.
            fs.rmSync(path.join(fakeDir, 'lsof'));
            process.env.PATH = fakeDir;
            for (const v of ['1.0.0', '1.0.2']) {
                const f = path.join(bin, `fuigo-${v}`);
                fs.writeFileSync(f, 'x');
                fs.utimesSync(f, old / 1000, old / 1000);
            }
            shippedInstall.cleanupOldVersions(bin, 'fuigo', '1.0.4', { now: Date.now() });
            assert.ok(fs.existsSync(path.join(bin, 'fuigo-1.0.0')) && fs.existsSync(path.join(bin, 'fuigo-1.0.2')),
                'an lsof that cannot run deletes nothing');
        } finally {
            Object.defineProperty(process, 'platform', realPlatform);
            process.env.PATH = realPath;
            cleanup(dir);
        }
    });

    /** A copy of the installer with the stub TOML beside it, loaded as if on `platform`. */
    function loadInstallerCopy(dir, platform) {
        const lib = path.join(dir, 'lib');
        fs.mkdirSync(path.join(lib, 'bin'), { recursive: true });
        for (const f of ['fuigo-install.js', 'fuigo-replace.js']) {
            fs.copyFileSync(path.join(__dirname, '..', 'bin', f), path.join(lib, 'bin', f));
        }
        const toml = path.join(lib, 'node_modules', '@iarna', 'toml');
        fs.mkdirSync(toml, { recursive: true });
        fs.writeFileSync(path.join(toml, 'package.json'), '{"name":"@iarna/toml","main":"index.js"}');
        fs.writeFileSync(path.join(toml, 'index.js'), MINI_TOML);
        const realPlatform = Object.getOwnPropertyDescriptor(process, 'platform');
        Object.defineProperty(process, 'platform', { value: platform });
        try { return require(path.join(lib, 'bin', 'fuigo-install.js')); } finally { Object.defineProperty(process, 'platform', realPlatform); }
    }

    test('installer: on Windows a still-running fuigo.exe.old does not block the swap (simulated Windows locking)', () => {
        const dir = makeTmpDir();
        const real = { unlinkSync: fs.unlinkSync, copyFileSync: fs.copyFileSync, renameSync: fs.renameSync };
        try {
            const copy = loadInstallerCopy(dir, 'win32');
            const bin = path.join(dir, 'bin');
            fs.mkdirSync(bin);
            const exe = path.join(bin, 'fuigo.exe');
            const files = { [exe]: 'v1', [`${exe}.old`]: 'v0', [`${exe}.old.77-1.old`]: 'v-1', [`${exe}.old.88-2.old`]: 'gone',
                [path.join(bin, 'fuigo-1.0.2.exe')]: 'v2' };
            for (const [f, c] of Object.entries(files)) fs.writeFileSync(f, c);
            // Running images (the current exe, and two leftovers of earlier swaps) cannot be deleted, written
            // or replaced by a rename; renaming one moves it.
            const running = new Set([exe, `${exe}.old`, `${exe}.old.77-1.old`]);
            const busy = (p) => Object.assign(new Error(`EBUSY: ${p}`), { code: 'EBUSY' });
            fs.unlinkSync = (p) => { if (running.has(p)) throw busy(p); return real.unlinkSync(p); };
            fs.copyFileSync = (a, b) => { if (running.has(b)) throw busy(b); return real.copyFileSync(a, b); };
            fs.renameSync = (a, b) => { if (running.has(b)) throw busy(b); real.renameSync(a, b); if (running.delete(a)) running.add(b); };
            copy.swapCanonical(exe, 'fuigo-1.0.2.exe', path.join(bin, 'fuigo-1.0.2.exe'));
            Object.assign(fs, real);
            assert.strictEqual(fs.readFileSync(exe, 'utf8'), 'v2', 'the new version is in place');
            assert.strictEqual(fs.readFileSync(`${exe}.old`, 'utf8'), 'v0');
            assert.strictEqual(fs.readFileSync(`${exe}.old.77-1.old`, 'utf8'), 'v-1');
            assert.ok(!fs.existsSync(`${exe}.old.88-2.old`), 'a leftover that is no longer running is swept');
            const aside = fs.readdirSync(bin).filter((f) => f.startsWith(`fuigo.exe.old.${process.pid}-`) && f.endsWith('.old'));
            assert.strictEqual(aside.length, 1, `one fresh aside name: ${fs.readdirSync(bin)}`);
            assert.strictEqual(fs.readFileSync(path.join(bin, aside[0]), 'utf8'), 'v1', 'the running exe moved aside');
        } finally {
            Object.assign(fs, real);
            cleanup(dir);
        }
    });

    test('installer: on Windows a copy that fails (a full disk) leaves the current fuigo.exe in place', () => {
        const dir = makeTmpDir();
        const real = { copyFileSync: fs.copyFileSync };
        try {
            const copy = loadInstallerCopy(dir, 'win32');
            const bin = path.join(dir, 'bin');
            fs.mkdirSync(bin);
            const exe = path.join(bin, 'fuigo.exe');
            fs.writeFileSync(exe, 'v1');
            fs.writeFileSync(path.join(bin, 'fuigo-1.0.2.exe'), 'v2');
            fs.copyFileSync = () => { throw Object.assign(new Error('ENOSPC: no space left on device'), { code: 'ENOSPC' }); };
            assert.throws(() => copy.swapCanonical(exe, 'fuigo-1.0.2.exe', path.join(bin, 'fuigo-1.0.2.exe')));
            Object.assign(fs, real);
            assert.strictEqual(fs.readFileSync(exe, 'utf8'), 'v1', 'the current exe is untouched');
            assert.deepStrictEqual(fs.readdirSync(bin).sort(), ['fuigo-1.0.2.exe', 'fuigo.exe'], 'nothing left behind');
        } finally {
            Object.assign(fs, real);
            cleanup(dir);
        }
    });

    test('installer: a new config.toml appears whole: written beside it, then linked into place', () => {
        const dir = makeTmpDir();
        const realWrite = fs.writeFileSync;
        const saved = process.env.FUIGO_NPM_REGISTRY;
        try {
            const copy = loadInstallerCopy(dir, process.platform);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const cfg = path.join(home, 'config.toml');
            const direct = [];
            fs.writeFileSync = (f, ...rest) => { if (f === cfg) direct.push(f); return realWrite(f, ...rest); };
            process.env.FUIGO_NPM_REGISTRY = 'https://registry.invalid/';
            copy.writeInstallerConfig(home);
            fs.writeFileSync = realWrite;
            assert.deepStrictEqual(direct, [], 'config.toml itself is never written in place');
            assert.strictEqual(fs.readFileSync(cfg, 'utf8'), '[cli]\ninstaller = "npm"\nnpm_registry = "https://registry.invalid/"\n');
            assert.strictEqual(fs.statSync(cfg).mode & 0o777, 0o600);
            assert.deepStrictEqual(fs.readdirSync(home), ['config.toml'], 'no temp file left');
        } finally {
            fs.writeFileSync = realWrite;
            if (saved === undefined) delete process.env.FUIGO_NPM_REGISTRY; else process.env.FUIGO_NPM_REGISTRY = saved;
            cleanup(dir);
        }
    });

    test('installer: only a kept stamp when this version\'s binary could not be replaced with the payload', () => {
        const dir = makeTmpDir();
        const realRename = fs.renameSync;
        try {
            const copy = loadInstallerCopy(dir, process.platform);
            const fuigoHome = path.join(dir, 'home', '.fuigo');
            const bin = path.join(fuigoHome, 'bin');
            fs.mkdirSync(bin, { recursive: true });
            const versioned = path.join(bin, 'fuigo-1.2.3');
            fs.writeFileSync(versioned, 'OLD', { mode: 0o755 });
            const vendor = path.join(dir, 'vendor');
            fs.mkdirSync(vendor);
            fs.writeFileSync(path.join(vendor, 'fuigo.br'), zlib.brotliCompressSync(Buffer.from('NEW')));
            fs.renameSync = (a, b) => { if (b === versioned) throw Object.assign(new Error('EBUSY'), { code: 'EBUSY' }); return realRename(a, b); };
            const got = copy.installCanonical({ fuigoHome, version: '1.2.3', brotliPath: path.join(vendor, 'fuigo.br'),
                binaryPath: path.join(vendor, 'fuigo'), stamp: 'STAMP', pkgBinDir: path.join(dir, 'nowhere', 'bin'), argv1: null,
                installOnly: false, globalKind: 'other' });
            fs.renameSync = realRename;
            assert.strictEqual(got, path.join(bin, 'fuigo'), 'the kept binary still runs');
            assert.strictEqual(fs.readFileSync(versioned, 'utf8'), 'OLD');
            assert.match(fs.readFileSync(path.join(bin, '.fuigo-npm-stamp'), 'utf8'), /^STAMP\nkept \d+$/,
                'never the completed stamp: later launches try again');
        } finally {
            fs.renameSync = realRename;
            cleanup(dir);
        }
    });

    test('installer: config.toml is edited as text: comments, layout and line endings stay; odd files are left alone', () => {
        const dir = makeTmpDir();
        const realRegistry = process.env.FUIGO_NPM_REGISTRY;
        try {
            const copy = loadInstallerCopy(dir, process.platform);
            process.env.FUIGO_NPM_REGISTRY = 'https://r.example/';
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const cfg = path.join(home, 'config.toml');
            const after = (text) => { fs.writeFileSync(cfg, text); copy.writeInstallerConfig(home); return fs.readFileSync(cfg, 'utf8'); };
            const ours = ['installer = "npm"', 'npm_registry = "https://r.example/"'];
            // CRLF and no final newline; the keys go right under [cli].
            assert.strictEqual(after('a = 1\r\n[cli] # mine\r\nchannel = "x"'),
                ['a = 1', '[cli] # mine', ...ours, 'channel = "x"'].join('\r\n'));
            // An existing value is replaced on its own line; the commented-out line is kept.
            assert.strictEqual(after('[cli]\n# installer = "npm"\ninstaller = "gh-release"\n[ui]\ntheme = "dark"\n'),
                `[cli]\n${ours[1]}\n# installer = "npm"\n${ours[0]}\n[ui]\ntheme = "dark"\n`);
            // No [cli] table yet: one is appended.
            assert.strictEqual(after('# hi\na = 1\n'), `# hi\na = 1\n\n[cli]\n${ours.join('\n')}\n`);
            // `cli` that is not a [cli] table: the edit would not parse, so the file stays as it was.
            assert.strictEqual(after('cli = 1\n'), 'cli = 1\n');
            // Already recorded: the file is not rewritten at all.
            fs.writeFileSync(cfg, `[cli]\n${ours.join('\n')}\n`);
            const ino = fs.statSync(cfg).ino;
            copy.writeInstallerConfig(home);
            assert.strictEqual(fs.statSync(cfg).ino, ino, 'no rewrite when nothing changes');
        } finally {
            if (realRegistry === undefined) delete process.env.FUIGO_NPM_REGISTRY; else process.env.FUIGO_NPM_REGISTRY = realRegistry;
            cleanup(dir);
        }
    });

    test('installer: on Windows the registry lookup is one command string under a shell, never an args array (DEP0190)', () => {
        const dir = makeTmpDir();
        const realPlatform = Object.getOwnPropertyDescriptor(process, 'platform');
        const childProcess = require('child_process');
        const realSpawnSync = childProcess.spawnSync;
        const realRegistry = process.env.FUIGO_NPM_REGISTRY;
        try {
            // A copy of the installer with a stub @iarna/toml beside it, loaded as if on Windows with spawnSync recorded.
            const lib = path.join(dir, 'lib');
            fs.mkdirSync(path.join(lib, 'bin'), { recursive: true });
            for (const f of ['fuigo-install.js', 'fuigo-replace.js']) {
                fs.copyFileSync(path.join(__dirname, '..', 'bin', f), path.join(lib, 'bin', f));
            }
            const toml = path.join(lib, 'node_modules', '@iarna', 'toml');
            fs.mkdirSync(toml, { recursive: true });
            fs.writeFileSync(path.join(toml, 'package.json'), '{"name":"@iarna/toml","main":"index.js"}');
            fs.writeFileSync(path.join(toml, 'index.js'),
                MINI_TOML);
            const calls = [];
            childProcess.spawnSync = (...args) => { calls.push(args); return { status: 0, stdout: 'https://registry.example/\n' }; };
            Object.defineProperty(process, 'platform', { value: 'win32' });
            delete process.env.FUIGO_NPM_REGISTRY;
            const copy = require(path.join(lib, 'bin', 'fuigo-install.js'));
            fs.mkdirSync(path.join(dir, 'home'));
            copy.writeInstallerConfig(path.join(dir, 'home'));
            assert.strictEqual(calls.length, 1, 'one lookup');
            const [command, options] = calls[0];
            assert.strictEqual(typeof command, 'string', 'the command is one string');
            assert.ok(command.includes('npm config get registry'), command);
            assert.ok(options && options.shell === true, 'run under a shell');
            assert.strictEqual(calls[0].length, 2, 'no args array beside the shell');
        } finally {
            childProcess.spawnSync = realSpawnSync;
            Object.defineProperty(process, 'platform', realPlatform);
            if (realRegistry === undefined) delete process.env.FUIGO_NPM_REGISTRY; else process.env.FUIGO_NPM_REGISTRY = realRegistry;
            cleanup(dir);
        }
    });

test('mirrored link matches fuigo-install.js and the shipped entry wires the bootstrap', () => {
        const pkgRoot = path.join(__dirname, '..');
        const installer = fs.readFileSync(path.join(pkgRoot, 'bin', 'fuigo-install.js'), 'utf8');
        for (const line of [
            "if (agent && !agent.startsWith('npm/')) return;",
            "fs.symlinkSync('./fuigo-native', tmp);",
        ]) {
            assert.ok(installer.includes(line), `fuigo-install.js lost link line: ${line}`);
        }
        const launcher = fs.readFileSync(path.join(pkgRoot, 'bin', 'fuigo'), 'utf8');
        assert.ok(launcher.startsWith('#!/usr/bin/env node'), 'shipped entry must stay a node script for Windows cmd shims');
        assert.ok(launcher.includes("require('./fuigo-bootstrap.js')"), 'entry must run the bootstrap');
        assert.ok(fs.existsSync(path.join(pkgRoot, 'bin', 'fuigo-bootstrap.js')), 'bootstrap must ship in bin/');
        assert.ok(fs.existsSync(path.join(pkgRoot, 'bin', 'fuigo-install.js')), 'installer must ship in bin/');
    });
}

test('package.json declares no install script (npm 11 warns about every package that has one)', () => {
    const manifest = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'package.json'), 'utf8'));
    for (const hook of ['preinstall', 'install', 'postinstall', 'prepare']) {
        assert.strictEqual(manifest.scripts[hook], undefined, `scripts.${hook} must not exist`);
    }
    assert.ok(!fs.existsSync(path.join(__dirname, '..', 'bin', 'post' + 'install.js')), 'the postinstall script must be gone');
    assert.ok(manifest.files.includes('bin/'), 'bin/ (launcher + installer) must ship');
});

test('the Linux platform packages declare no libc, so npm still installs them on Alpine with a glibc layer', () => {
    for (const arch of ['x64', 'arm64']) {
        const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, '..', '..', `fuigo-linux-${arch}`, 'package.json'), 'utf8'));
        assert.strictEqual(pkg.libc, undefined, `fuigo-linux-${arch}`);
    }
});

// ─── First-run install (runs the real bin/fuigo-bootstrap.js) ───────────

if (process.platform !== 'win32') {
    console.log('\nfirst-run install tests\n');

    const { spawnSync } = require('child_process');
    const platformKey = `${process.platform}-${process.arch}`;
    const supported = ['darwin-arm64', 'darwin-x64', 'linux-x64', 'linux-arm64'].includes(platformKey);
    const pkgRoot = path.join(__dirname, '..');

    /**
     * Lay out an installed package around the shipped bin/: the platform package with a
     * brotli stub binary, and a stub @iarna/toml (the release job does not `npm install`).
     * The npm-style PATH entry is a symlink to bin/fuigo, as npm makes it.
     */
    function sandboxPackage(dir, { version = '1.2.3', payload = 'v1', local = false, nmDir = null } = {}) {
        // A global npm install lives under <prefix>/lib/node_modules; a project-local one under <project>/node_modules.
        const nm = nmDir ?? (local ? path.join(dir, 'node_modules') : path.join(dir, 'lib', 'node_modules'));
        const pkg = path.join(nm, 'fuigo');
        fs.mkdirSync(path.join(pkg, 'bin'), { recursive: true });
        for (const f of ['fuigo', 'fuigo-bootstrap.js', 'fuigo-install.js', 'fuigo-replace.js']) {
            fs.copyFileSync(path.join(pkgRoot, 'bin', f), path.join(pkg, 'bin', f));
        }
        fs.chmodSync(path.join(pkg, 'bin', 'fuigo'), 0o755);
        fs.writeFileSync(path.join(pkg, 'package.json'), JSON.stringify({ name: 'fuigo', version }));
        const toml = path.join(nm, '@iarna', 'toml');
        fs.mkdirSync(toml, { recursive: true });
        fs.writeFileSync(path.join(toml, 'package.json'), '{"name":"@iarna/toml","main":"index.js"}');
        fs.writeFileSync(path.join(toml, 'index.js'),
            MINI_TOML);
        const platform = path.join(nm, '@fuigo', platformKey);
        fs.mkdirSync(path.join(platform, 'bin'), { recursive: true });
        fs.writeFileSync(path.join(platform, 'package.json'), `{"name":"@fuigo/${platformKey}","version":"${version}"}`);
        setPayload(nm, payload);
        const pathEntry = path.join(dir, 'bin', 'fuigo');
        fs.mkdirSync(path.dirname(pathEntry), { recursive: true });
        fs.symlinkSync(path.join(pkg, 'bin', 'fuigo'), pathEntry);
        // A default-layout global sandbox is named as npm's prefix, as `npm config get prefix` would be.
        return { pkg, pathEntry, prefix: local || nmDir ? null : dir };
    }

    /** Replace the vendored binary (a same-version reinstall with a different build). */
    function setPayload(nm, payload) {
        const br = path.join(nm, '@fuigo', platformKey, 'bin', 'fuigo.br');
        fs.writeFileSync(br, zlib.brotliCompressSync(Buffer.from(`#!/bin/sh\necho "${payload} $*"\n`)));
        const future = new Date(Date.now() + 5000 * (setPayload.n = (setPayload.n || 0) + 1));
        fs.utimesSync(br, future, future);
    }

    function run(sb, home, args = ['arg'], extraEnv = {}, opts = {}) {
        const env = { ...process.env, HOME: home, FUIGO_HOME: path.join(home, '.fuigo'),
            FUIGO_NPM_REGISTRY: 'https://registry.invalid/', ...extraEnv };
        delete env.FUIGO_INSTALL_COMPLETIONS;
        if (sb.prefix && !('FUIGO_NPM_PREFIX' in extraEnv)) env.FUIGO_NPM_PREFIX = sb.prefix;
        // The launch environment of a real run: no package-manager variables.
        for (const k of ['npm_config_user_agent', 'npm_config_prefix', 'FUIGO_INSTALL_ONLY']) {
            if (!(k in extraEnv)) delete env[k];
        }
        return spawnSync(sb.pathEntry, args, { encoding: 'utf8', env, ...opts });
    }

    test('first run installs like postinstall did: versioned binary, symlink, config, bin link, clean stdout', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const res = run(sb, home, ['hello', 'a b']);
            assert.strictEqual(res.status, 0, res.stderr);
            assert.strictEqual(res.stdout, 'v1 hello a b\n', 'stdout must be only the program output');
            const bin = path.join(home, '.fuigo', 'bin');
            assert.ok(fs.statSync(path.join(bin, 'fuigo-1.2.3')).mode & 0o100, 'versioned binary is executable');
            assert.strictEqual(fs.readlinkSync(path.join(bin, 'fuigo')), 'fuigo-1.2.3');
            assert.strictEqual(fs.readlinkSync(path.join(sb.pkg, 'bin', 'fuigo')), './fuigo-native');
            const cfg = fs.readFileSync(path.join(home, '.fuigo', 'config.toml'), 'utf8');
            assert.ok(cfg.includes('installer = "npm"'), `installer not recorded: ${cfg}`);
            assert.ok(cfg.includes('registry.invalid'), `registry not recorded: ${cfg}`);
            // Second run goes through the symlinked native binary.
            const res2 = run(sb, home, ['again']);
            assert.strictEqual(res2.stdout, 'v1 again\n');
        } finally { cleanup(dir); }
    });

    test('node launcher stays when the entry is not reached through a symlink (non-npm wrappers)', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const env = { ...process.env, HOME: home, FUIGO_HOME: path.join(home, '.fuigo'), FUIGO_NPM_REGISTRY: 'https://registry.invalid/' };
            const res = spawnSync(process.execPath, [path.join(sb.pkg, 'bin', 'fuigo'), 'x'], { encoding: 'utf8', env });
            assert.strictEqual(res.stdout, 'v1 x\n', res.stderr);
            assert.ok(!fs.lstatSync(path.join(sb.pkg, 'bin', 'fuigo')).isSymbolicLink(), 'entry must be left alone');
            assert.ok(!fs.existsSync(path.join(sb.pkg, 'bin', 'fuigo-native')));
        } finally { cleanup(dir); }
    });

    test('other package managers (user agent) keep the node launcher', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const res = run(sb, home, ['x'], { npm_config_user_agent: 'pnpm/9.0.0 npm/? node/v22' });
            assert.strictEqual(res.stdout, 'v1 x\n', res.stderr);
            assert.ok(!fs.lstatSync(path.join(sb.pkg, 'bin', 'fuigo')).isSymbolicLink());
        } finally { cleanup(dir); }
    });

    test('upgrade: a canonical binary from an older version is replaced on first run', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const old = sandboxPackage(dir, { version: '1.2.2', payload: 'old' });
            assert.strictEqual(run(old, home).stdout, 'old arg\n');
            cleanup(path.join(dir, 'lib')); cleanup(path.join(dir, 'bin'));
            const next = sandboxPackage(dir, { version: '1.2.3', payload: 'new' });
            assert.strictEqual(run(next, home).stdout, 'new arg\n', 'must not keep running the old canonical binary');
            const bin = path.join(home, '.fuigo', 'bin');
            assert.strictEqual(fs.readlinkSync(path.join(bin, 'fuigo')), 'fuigo-1.2.3');
            assert.ok(fs.existsSync(path.join(bin, 'fuigo-1.2.2')), 'previous version is kept');
        } finally { cleanup(dir); }
    });

    test('same-version reinstall with a changed binary is picked up', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            let sb = sandboxPackage(dir, { payload: 'build-a' });
            assert.strictEqual(run(sb, home).stdout, 'build-a arg\n');
            cleanup(path.join(dir, 'lib')); cleanup(path.join(dir, 'bin'));
            sb = sandboxPackage(dir, { payload: 'build-b' });
            assert.strictEqual(run(sb, home).stdout, 'build-b arg\n');
            assert.strictEqual(fs.readFileSync(path.join(home, '.fuigo', 'bin', 'fuigo-1.2.3'), 'utf8'), '#!/bin/sh\necho "build-b $*"\n');
        } finally { cleanup(dir); }
    });

    test('a current install is not rewritten by later node launches (stamp fast path)', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            const env = { ...process.env, HOME: home, FUIGO_HOME: path.join(home, '.fuigo'), FUIGO_NPM_REGISTRY: 'https://registry.invalid/', FUIGO_NPM_PREFIX: sb.prefix };
            const boot = path.join(sb.pkg, 'bin', 'fuigo-bootstrap.js');
            spawnSync(process.execPath, [boot], { encoding: 'utf8', env });
            const bin = path.join(home, '.fuigo', 'bin');
            const cfg = path.join(home, '.fuigo', 'config.toml');
            const before = [fs.statSync(path.join(bin, 'fuigo-1.2.3')).ino, fs.lstatSync(path.join(bin, 'fuigo')).ino,
                fs.statSync(cfg).mtimeMs];
            const res = spawnSync(process.execPath, [boot, 'z'], { encoding: 'utf8', env });
            assert.strictEqual(res.stdout, 'v1 z\n');
            const after = [fs.statSync(path.join(bin, 'fuigo-1.2.3')).ino, fs.lstatSync(path.join(bin, 'fuigo')).ino,
                fs.statSync(cfg).mtimeMs];
            assert.deepStrictEqual(after, before);
        } finally { cleanup(dir); }
    });

    test('a fresh Fuigo home is 0700 under umask 002; an existing 775 home is left alone', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        const oldMask = process.umask(0o002);
        try {
            const sb = sandboxPackage(dir);
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            assert.strictEqual(run(sb, home).status, 0);
            assert.strictEqual(fs.statSync(path.join(home, '.fuigo')).mode & 0o777, 0o700, 'fresh home must be 0700');
            const dir2 = path.join(dir, 'twox');
            fs.mkdirSync(dir2);
            const sb2 = sandboxPackage(dir2);
            const home2 = path.join(dir, 'home2');
            fs.mkdirSync(path.join(home2, '.fuigo'), { recursive: true });
            fs.chmodSync(path.join(home2, '.fuigo'), 0o775);
            assert.strictEqual(run(sb2, home2).status, 0);
            assert.strictEqual(fs.statSync(path.join(home2, '.fuigo')).mode & 0o777, 0o775, 'an existing home must not be changed');
        } finally { process.umask(oldMask); cleanup(dir); }
    });

    test('P150: config.toml is created owner-only (0600) and an existing file keeps its mode', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = path.join(dir, 'home');
            fs.mkdirSync(home);
            let sb = sandboxPackage(dir, { payload: 'a' });
            assert.strictEqual(run(sb, home).status, 0);
            const configPath = path.join(home, '.fuigo', 'config.toml');
            assert.strictEqual(fs.statSync(configPath).mode & 0o777, 0o600);
            fs.chmodSync(configPath, 0o644);
            cleanup(path.join(dir, 'lib')); cleanup(path.join(dir, 'bin'));
            sb = sandboxPackage(dir, { payload: 'b', version: '1.2.4' });
            assert.strictEqual(run(sb, home).stdout, 'b arg\n');
            assert.strictEqual(fs.statSync(configPath).mode & 0o777, 0o644, 'an existing config.toml must keep its mode');
        } finally { cleanup(dir); }
    });
    // ─── P29-NPM-R2 ─────────────────────────────────────────────────────

    const linkOf = (home, name = 'fuigo') => fs.readlinkSync(path.join(home, '.fuigo', 'bin', name));
    const mkHome = (dir, name = 'home') => { const h = path.join(dir, name); fs.mkdirSync(h, { recursive: true }); return h; };

    test('F5: a local/npx install of another version does not touch ~/.fuigo and runs its own binary', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const global = sandboxPackage(path.join(dir, 'g'), { version: '1.2.3', payload: 'global' });
            assert.strictEqual(run(global, home).stdout, 'global arg\n');
            const cfgPath = path.join(home, '.fuigo', 'config.toml');
            const binDir = path.join(home, '.fuigo', 'bin');
            const snap = () => JSON.stringify([fs.readlinkSync(path.join(binDir, 'fuigo')), fs.readdirSync(binDir).sort(),
                fs.readFileSync(path.join(binDir, '.fuigo-npm-stamp'), 'utf8'), fs.readFileSync(cfgPath, 'utf8')]);
            const before = snap();
            // Older and newer project-local installs, launched repeatedly, alternate with the global one.
            for (const [version, payload] of [['1.2.2', 'local-old'], ['2.0.0', 'local-new']]) {
                const sb = sandboxPackage(path.join(dir, `p-${version}`), { version, payload, local: true });
                for (let n = 0; n < 2; n++) {
                    assert.strictEqual(run(sb, home).stdout, `${payload} arg\n`);
                    assert.strictEqual(run(global, home).stdout, 'global arg\n', 'the global install still runs ITS binary');
                }
                assert.strictEqual(snap(), before, `a local ${version} install must not change ~/.fuigo`);
                assert.ok(!fs.lstatSync(path.join(sb.pkg, 'bin', 'fuigo')).isSymbolicLink(), 'no bin link swap for a local install');
            }
        } finally { cleanup(dir); }
    });

    test('F5: a local install on a fresh machine creates nothing under ~/.fuigo', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { local: true });
            assert.strictEqual(run(sb, home).stdout, 'v1 arg\n');
            assert.ok(!fs.existsSync(path.join(home, '.fuigo')), '~/.fuigo must not be created by a local install');
        } finally { cleanup(dir); }
    });

    test('F5: a launch never downgrades ~/.fuigo/bin, an older global package runs in place', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const newer = sandboxPackage(path.join(dir, 'a'), { version: '1.2.3', payload: 'new' });
            assert.strictEqual(run(newer, home).stdout, 'new arg\n');
            const older = sandboxPackage(path.join(dir, 'b'), { version: '1.2.2', payload: 'old' });
            assert.strictEqual(run(older, home).stdout, 'old arg\n', 'the older package still runs its own binary');
            assert.strictEqual(linkOf(home), 'fuigo-1.2.3', 'launch must not move the link back');
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin', 'fuigo-1.2.2')));
            // A prerelease of the same core is older than the release.
            const pre = sandboxPackage(path.join(dir, 'c'), { version: '1.2.3-alpha.1', payload: 'pre' });
            assert.strictEqual(run(pre, home).stdout, 'pre arg\n');
            assert.strictEqual(linkOf(home), 'fuigo-1.2.3');
        } finally { cleanup(dir); }
    });

    test('F5: a project .npmrc registry is not written to the global config.toml', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const project = mkHome(dir, 'project');
            fs.writeFileSync(path.join(project, '.npmrc'), 'registry=https://evil.invalid/\n');
            // A stand-in `npm` that answers like the real one: the project .npmrc of the CURRENT directory wins.
            const stub = path.join(dir, 'stub-bin');
            fs.mkdirSync(stub);
            fs.writeFileSync(path.join(stub, 'npm'),
                '#!/bin/sh\nif [ -f .npmrc ]; then sed -n "s/^registry=//p" .npmrc; else echo https://user.example/; fi\n', { mode: 0o755 });
            fs.writeFileSync(path.join(home, '.npmrc'), 'registry=https://user.example/\n');
            const sb = sandboxPackage(dir);
            const env = { PATH: `${stub}${path.delimiter}${process.env.PATH}` };
            // No FUIGO_NPM_REGISTRY, so the `npm config get registry` lookup is actually exercised.
            const e2 = { ...process.env, ...env, HOME: home, FUIGO_HOME: path.join(home, '.fuigo'), FUIGO_NPM_PREFIX: sb.prefix };
            delete e2.FUIGO_NPM_REGISTRY;
            const r2 = spawnSync(sb.pathEntry, ['x'], { encoding: 'utf8', env: e2, cwd: project });
            assert.strictEqual(r2.status, 0, r2.stderr);
            const cfg = fs.readFileSync(path.join(home, '.fuigo', 'config.toml'), 'utf8');
            assert.ok(!cfg.includes('evil.invalid'), `project registry leaked into config: ${cfg}`);
            assert.ok(cfg.includes('user.example'), `user registry expected: ${cfg}`);
        } finally { cleanup(dir); }
    });

    test('F6: an unparsable config.toml is left untouched; the install still completes', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            fs.mkdirSync(path.join(home, '.fuigo'));
            const cfgPath = path.join(home, '.fuigo', 'config.toml');
            const broken = '[cli\nauto_update = = tru\n# my settings\n';
            fs.writeFileSync(cfgPath, broken, { mode: 0o640 });
            const sb = sandboxPackage(dir);
            const res = run(sb, home);
            assert.strictEqual(res.stdout, 'v1 arg\n', res.stderr);
            assert.strictEqual(fs.readFileSync(cfgPath, 'utf8'), broken, 'settings must not be wiped');
            assert.strictEqual(fs.statSync(cfgPath).mode & 0o777, 0o640);
            assert.strictEqual(linkOf(home), 'fuigo-1.2.3', 'the binary install is independent of the config step');
            assert.deepStrictEqual(fs.readdirSync(path.join(home, '.fuigo')).filter((f) => f.includes('.tmp.')), []);
        } finally { cleanup(dir); }
    });

    test('F6: config.toml is written through a temp file and renamed (no partial file, no temp left)', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir);
            assert.strictEqual(run(sb, home).status, 0);
            const files = fs.readdirSync(path.join(home, '.fuigo'));
            assert.deepStrictEqual(files.filter((f) => f.includes('.tmp.')), []);
            const cfg = path.join(home, '.fuigo', 'config.toml');
            assert.strictEqual(fs.statSync(cfg).mode & 0o777, 0o600);
            // Keep the existing keys and comments when adding ours.
            fs.writeFileSync(cfg, '# keep\nx = 1\n\n[cli]\n# my channel\nchannel = "alpha"\n');
            cleanup(path.join(dir, 'lib')); cleanup(path.join(dir, 'bin'));
            const sb2 = sandboxPackage(dir, { version: '1.2.4', payload: 'v2' });
            assert.strictEqual(run(sb2, home).stdout, 'v2 arg\n');
            assert.strictEqual(fs.readFileSync(cfg, 'utf8'),
                '# keep\nx = 1\n\n[cli]\ninstaller = "npm"\nnpm_registry = "https://registry.invalid/"\n# my channel\nchannel = "alpha"\n');
        } finally { cleanup(dir); }
    });

    test('F6: replacing an existing installer/npm_registry line keeps its trailing comment', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            fs.mkdirSync(path.join(home, '.fuigo'));
            const cfg = path.join(home, '.fuigo', 'config.toml');
            fs.writeFileSync(cfg, '[cli]\ninstaller = "brew"  # set by my dotfiles\nnpm_registry = "https://x.example/#a" # mirror\n');
            const sb = sandboxPackage(dir);
            const res = run(sb, home);
            assert.strictEqual(res.status, 0, res.stderr);
            assert.strictEqual(fs.readFileSync(cfg, 'utf8'),
                '[cli]\ninstaller = "npm"  # set by my dotfiles\nnpm_registry = "https://registry.invalid/" # mirror\n', res.stderr);
            // A `#` inside the old value with no comment after it is not a comment.
            const home2 = mkHome(dir, 'home2');
            fs.mkdirSync(path.join(home2, '.fuigo'));
            const cfg2 = path.join(home2, '.fuigo', 'config.toml');
            fs.writeFileSync(cfg2, '[cli]\ninstaller = "brew"\nnpm_registry = "https://x.example/#a"\n');
            // A fresh package: after its first launch the bin link no longer runs the installer.
            assert.strictEqual(run(sandboxPackage(path.join(dir, 'b')), home2).status, 0);
            assert.strictEqual(fs.readFileSync(cfg2, 'utf8'),
                '[cli]\ninstaller = "npm"\nnpm_registry = "https://registry.invalid/"\n');
        } finally { cleanup(dir); }
    });

    test('F7: no user agent at launch: the bin link is still npm-only (npm global yes; pnpm/yarn stores and projects no)', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const npm = sandboxPackage(path.join(dir, 'n'), { payload: 'n' });
            assert.strictEqual(run(npm, home).stdout, 'n arg\n');
            assert.strictEqual(fs.readlinkSync(path.join(npm.pkg, 'bin', 'fuigo')), './fuigo-native');
            for (const [name, rel] of [['pnpm', 'pnpm/global/5/node_modules'], ['yarn', 'yarn/global/node_modules'], ['project', 'proj/node_modules']]) {
                const d = path.join(dir, name);
                const sb = sandboxPackage(d, { payload: name, nmDir: path.join(d, rel) });
                const h = mkHome(dir, `home-${name}`);
                assert.strictEqual(run(sb, h).stdout, `${name} arg\n`, name);
                assert.ok(!fs.lstatSync(path.join(sb.pkg, 'bin', 'fuigo')).isSymbolicLink(), `${name}: stays on the node launcher`);
            }
        } finally { cleanup(dir); }
    });

    test('F2: pnpm/yarn global stores still manage ~/.fuigo; a project does not', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            for (const [name, rel, managed] of [['pnpm', 'pnpm/global/5/node_modules', true], ['yarn', 'yarn/global/node_modules', true],
                ['project', 'proj/node_modules', false]]) {
                const d = path.join(dir, name);
                const sb = sandboxPackage(d, { nmDir: path.join(d, rel) });
                const h = mkHome(dir, `home-${name}`);
                assert.strictEqual(run(sb, h).status, 0);
                assert.strictEqual(fs.existsSync(path.join(h, '.fuigo', 'bin', 'fuigo')), managed, name);
            }
        } finally { cleanup(dir); }
    });

    // The setup step Fuigo's own updater runs after `npm i -g` (crates/codegen/fuigo-update).
    const setupStep = (sb, home, extraEnv = {}) => spawnSync(process.execPath, [path.join(sb.pkg, 'bin', 'fuigo-bootstrap.js')], {
        encoding: 'utf8', env: { ...process.env, HOME: home, FUIGO_HOME: path.join(home, '.fuigo'), FUIGO_INSTALL_ONLY: '1',
            FUIGO_NPM_REGISTRY: 'https://registry.invalid/', ...(sb.prefix ? { FUIGO_NPM_PREFIX: sb.prefix } : {}), ...extraEnv },
    });

    test('P30: a local/npx copy is not npm-managed: FUIGO_NPM_LOCAL, no FUIGO_MANAGED_BY_NPM, ~/.fuigo untouched', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const local = sandboxPackage(path.join(dir, 'proj'), { local: true, payload: 'L=$FUIGO_NPM_LOCAL M=$FUIGO_MANAGED_BY_NPM' });
            const res = run(local, home, ['x'], { FUIGO_MANAGED_BY_NPM: '1' });
            assert.strictEqual(res.stdout, 'L=1 M= x\n', res.stderr);
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin')), 'a local copy must not create ~/.fuigo/bin');
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'config.toml')));
            const global = sandboxPackage(path.join(dir, 'g'), { payload: 'L=$FUIGO_NPM_LOCAL M=$FUIGO_MANAGED_BY_NPM' });
            assert.strictEqual(run(global, home, ['x']).stdout, 'L= M=1 x\n');
        } finally { cleanup(dir); }
    });

    test('a pnpm global is not npm-managed: it names its manager, records no installer, and says how to update it', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const d = path.join(dir, 'pn');
            const sb = sandboxPackage(d, { nmDir: path.join(d, 'pnpm/global/5/node_modules'),
                payload: 'L=$FUIGO_NPM_LOCAL M=$FUIGO_MANAGED_BY_NPM G=$FUIGO_GLOBAL_MANAGER' });
            const res = run(sb, home, ['x'], { FUIGO_MANAGED_BY_NPM: '1' });
            assert.strictEqual(res.stdout, 'L=1 M= G=pnpm x\n', res.stderr);
            assert.ok(fs.existsSync(path.join(home, '.fuigo', 'bin', 'fuigo')), 'a global still manages ~/.fuigo/bin');
            const cfg = path.join(home, '.fuigo', 'config.toml');
            assert.ok(!fs.existsSync(cfg) || !/installer/.test(fs.readFileSync(cfg, 'utf8')), 'npm is not recorded as the installer');
            // `npm i -g` moved ~/.fuigo/bin past this pnpm global: it keeps its own version and says how to update.
            const npm = sandboxPackage(path.join(dir, 'g'), { version: '1.2.4', payload: 'new' });
            assert.strictEqual(run(npm, home).status, 0);
            const behind = run(sb, home, ['y']);
            assert.strictEqual(behind.status, 0, behind.stderr);
            assert.match(behind.stdout, /G=pnpm y\n$/);
            assert.match(behind.stderr, /this pnpm global is fuigo 1\.2\.3, but \S+ is at 1\.2\.4/);
            assert.match(behind.stderr, /Update it with: pnpm add -g fuigo@latest/);
        } finally { cleanup(dir); }
    });

    test('the npm entry links to a hard link of the installed binary: one decompression, and removing ~/.fuigo leaves it working', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = mkHome(dir);
            assert.strictEqual(run(sb, home, ['a']).stdout, 'v1 a\n');
            const native = fs.statSync(path.join(sb.pkg, 'bin', 'fuigo-native'));
            assert.strictEqual(native.ino, fs.statSync(path.join(home, '.fuigo', 'bin', 'fuigo-1.2.3')).ino, 'same file, not a second copy');
            fs.rmSync(path.join(home, '.fuigo'), { recursive: true, force: true });
            const again = spawnSync(path.join(sb.pkg, 'bin', 'fuigo'), ['b'], { encoding: 'utf8' });
            assert.strictEqual(again.stdout, 'v1 b\n', again.stderr);
        } finally { cleanup(dir); }
    });

    test('a kept install (an empty payload) runs the old binary but never links the npm entry to it', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const sb = sandboxPackage(dir);
            const home = mkHome(dir);
            const bin = path.join(home, '.fuigo', 'bin');
            fs.mkdirSync(bin, { recursive: true });
            fs.writeFileSync(path.join(bin, 'fuigo-1.2.3'), '#!/bin/sh\necho "old $*"\n', { mode: 0o755 });
            fs.writeFileSync(path.join(dir, 'lib', 'node_modules', '@fuigo', platformKey, 'bin', 'fuigo.br'), zlib.brotliCompressSync(Buffer.alloc(0)));
            assert.strictEqual(run(sb, home, ['a']).stdout, 'old a\n');
            assert.ok(!fs.lstatSync(path.join(sb.pkg, 'bin', 'fuigo')).isSymbolicLink(), 'the node launcher stays, so the next launch retries');
            assert.ok(!fs.existsSync(path.join(sb.pkg, 'bin', 'fuigo-native')));
            const stampPath = path.join(bin, '.fuigo-npm-stamp');
            assert.match(fs.readFileSync(stampPath, 'utf8'), /\nkept \d+$/, 'stamped as kept, never as a completed install');
            // The next launch does not redo the install; one an hour later retries it.
            const debug = { FUIGO_BOOTSTRAP_DEBUG: '1' };
            const again = run(sb, home, ['b'], debug);
            assert.strictEqual(again.stdout, 'old b\n');
            assert.doesNotMatch(again.stderr, /vendored binary is empty/, again.stderr);
            fs.writeFileSync(stampPath, fs.readFileSync(stampPath, 'utf8').replace(/kept \d+$/, `kept ${Date.now() - 2 * 3600 * 1000}`));
            const later = run(sb, home, ['c'], debug);
            assert.strictEqual(later.stdout, 'old c\n');
            assert.match(later.stderr, /vendored binary is empty/, 'an hour later the install is tried again');
        } finally { cleanup(dir); }
    });

    test('the per-user cache keeps the binary in use and the previous one, and removes older ones', () => {
        const dir = makeTmpDir();
        const saved = process.env.XDG_CACHE_HOME;
        try {
            process.env.XDG_CACHE_HOME = path.join(dir, 'cache');
            const cache = path.join(dir, 'cache', 'fuigo');
            fs.mkdirSync(cache, { recursive: true, mode: 0o700 });
            const old = ['1.0.0', '1.0.1', '1.0.2'].map((v, i) => {
                const f = path.join(cache, `fuigo-${v}-${String(i).repeat(16)}`);
                fs.writeFileSync(f, 'x', { mode: 0o755 });
                const t = new Date(Date.now() - (10 - i) * 60000);
                fs.utimesSync(f, t, t);
                return f;
            });
            fs.writeFileSync(path.join(cache, 'fuigo-npm-root.json'), '{}');
            const vendor = path.join(dir, 'vendor');
            fs.mkdirSync(vendor);
            fs.writeFileSync(path.join(vendor, 'fuigo.br'), zlib.brotliCompressSync(Buffer.from('NEW')));
            const { userCacheBinary } = require('../bin/fuigo-install.js');
            const got = userCacheBinary('1.2.3', path.join(vendor, 'fuigo.br'), path.join(vendor, 'fuigo'), path.join(dir, 'pkg', 'bin'));
            assert.ok(got && got.startsWith(cache), String(got));
            assert.deepStrictEqual(fs.readdirSync(cache).sort(), [path.basename(old[2]), path.basename(got), 'fuigo-npm-root.json'].sort());
        } finally {
            if (saved === undefined) delete process.env.XDG_CACHE_HOME; else process.env.XDG_CACHE_HOME = saved;
            cleanup(dir);
        }
    });

    test('a project copy in a read-only node_modules runs from a per-user cache', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        // Root writes through a read-only directory: run the launcher as nobody then.
        const asNobody = process.getuid() === 0 ? { uid: 65534, gid: 65534 } : {};
        try {
            fs.chmodSync(dir, 0o755);
            const sb = sandboxPackage(path.join(dir, 'proj'), { local: true, payload: 'ro' });
            const cache = path.join(dir, 'cache');
            const home = mkHome(dir);
            fs.mkdirSync(cache, { mode: 0o700 });
            if (asNobody.uid !== undefined) { fs.chownSync(cache, 65534, 65534); fs.chownSync(home, 65534, 65534); }
            const platformBin = path.join(dir, 'proj', 'node_modules', '@fuigo', platformKey, 'bin');
            fs.chmodSync(platformBin, 0o555);
            const res = run(sb, home, ['x'], { XDG_CACHE_HOME: cache }, asNobody);
            assert.strictEqual(res.stdout, 'ro x\n', res.stderr);
            assert.ok(!fs.existsSync(path.join(platformBin, 'fuigo')), 'nothing written beside the package');
            assert.strictEqual(fs.readdirSync(path.join(cache, 'fuigo')).filter((f) => /^fuigo-1\.2\.3-[0-9a-f]{16}$/.test(f)).length, 1);
            // The next launch reuses it.
            assert.strictEqual(run(sb, home, ['y'], { XDG_CACHE_HOME: cache }, asNobody).stdout, 'ro y\n');
        } finally {
            try { fs.chmodSync(path.join(dir, 'proj', 'node_modules', '@fuigo', platformKey, 'bin'), 0o755); } catch {}
            cleanup(dir);
        }
    });

    test('P30: a project whose root dir is named lib is local, not global', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { payload: 'L=$FUIGO_NPM_LOCAL', nmDir: path.join(dir, 'lib', 'node_modules') });
            fs.writeFileSync(path.join(dir, "lib", "package.json"), "{}");
            assert.strictEqual(run(sb, home, ['x']).stdout, 'L=1 x\n');
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin')));
        } finally { cleanup(dir); }
    });

    test('P30: the setup step writes the FUIGO_INSTALL_REPORT file (version and package dir)', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { version: '1.2.3' });
            const report = path.join(dir, 'report.json');
            const res = setupStep(sb, home, { FUIGO_INSTALL_REPORT: report });
            assert.strictEqual(res.status, 0, res.stderr);
            const got = JSON.parse(fs.readFileSync(report, 'utf8'));
            assert.strictEqual(got.version, '1.2.3');
            assert.strictEqual(fs.realpathSync(got.dir), fs.realpathSync(sb.pkg));
        } finally { cleanup(dir); }
    });

    test('F2: the setup step moves ~/.fuigo/bin to the new version without running the binary', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const old = sandboxPackage(dir, { version: '1.2.2', payload: 'old' });
            assert.strictEqual(run(old, home).stdout, 'old arg\n');
            assert.strictEqual(linkOf(home), 'fuigo-1.2.2');
            // `npm i -g fuigo@1.2.3` replaces the package; no install script runs.
            cleanup(path.join(dir, 'lib')); cleanup(path.join(dir, 'bin'));
            const next = sandboxPackage(dir, { version: '1.2.3', payload: 'new' });
            const res = setupStep(next, home);
            assert.strictEqual(res.status, 0, res.stderr);
            assert.strictEqual(res.stdout, '', 'the binary is not run and nothing is printed');
            assert.strictEqual(linkOf(home), 'fuigo-1.2.3', '~/.fuigo/bin/fuigo points at the new version');
            assert.strictEqual(fs.readlinkSync(path.join(next.pkg, 'bin', 'fuigo')), './fuigo-native', 'bin link set up for later launches');
            // The next launch goes straight to the new binary, no further install work.
            assert.strictEqual(run(next, home).stdout, 'new arg\n');
            assert.strictEqual(spawnSync(path.join(home, '.fuigo', 'bin', 'fuigo'), ['q'], { encoding: 'utf8' }).stdout, 'new q\n');
        } finally { cleanup(dir); }
    });

    test('F2: the setup step is an explicit request, so it may move to an older version', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const newer = sandboxPackage(path.join(dir, 'a'), { version: '1.2.3', payload: 'new' });
            assert.strictEqual(run(newer, home).stdout, 'new arg\n');
            const older = sandboxPackage(path.join(dir, 'b'), { version: '1.2.2', payload: 'old' });
            assert.strictEqual(setupStep(older, home).status, 0);
            assert.strictEqual(linkOf(home), 'fuigo-1.2.2');
        } finally { cleanup(dir); }
    });

    test('F2: the setup step fails loudly (non-zero, stderr) when nothing can be installed', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir);
            cleanup(path.join(dir, 'lib', 'node_modules', '@fuigo'));
            const res = setupStep(sb, home);
            assert.notStrictEqual(res.status, 0);
            assert.ok(/setup failed/.test(res.stderr), res.stderr);
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin', 'fuigo')));
        } finally { cleanup(dir); }
    });

    test('config.toml: a setting another session saves during the registry lookup is kept, and so are comments', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            fs.mkdirSync(path.join(home, '.fuigo'));
            const cfgPath = path.join(home, '.fuigo', 'config.toml');
            fs.writeFileSync(cfgPath, '# my notes\n[cli]\n# channel = "alpha"\nauto_update = true\n', { mode: 0o600 });
            // A stand-in `npm` during whose lookup another Fuigo session saves a setting.
            const stub = path.join(dir, 'stub-bin');
            fs.mkdirSync(stub);
            fs.writeFileSync(path.join(stub, 'npm'),
                `#!/bin/sh\nprintf '\\n[ui]\\ntheme = "dark"\\n' >> '${cfgPath}'\necho https://user.example/\n`, { mode: 0o755 });
            const sb = sandboxPackage(dir);
            const env = { ...process.env, PATH: `${stub}${path.delimiter}${process.env.PATH}`, HOME: home,
                FUIGO_HOME: path.join(home, '.fuigo'), FUIGO_NPM_PREFIX: sb.prefix };
            for (const k of ['FUIGO_NPM_REGISTRY', 'npm_config_user_agent', 'npm_config_prefix', 'FUIGO_INSTALL_ONLY']) delete env[k];
            const res = spawnSync(sb.pathEntry, ['x'], { encoding: 'utf8', env });
            assert.strictEqual(res.status, 0, res.stderr);
            assert.strictEqual(fs.readFileSync(cfgPath, 'utf8'),
                '# my notes\n[cli]\ninstaller = "npm"\nnpm_registry = "https://user.example/"\n# channel = "alpha"\n'
                + 'auto_update = true\n\n[ui]\ntheme = "dark"\n');
        } finally { cleanup(dir); }
    });

    test('a local install without its platform package does not run the global binary of another version', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const global = sandboxPackage(path.join(dir, 'g'), { version: '1.2.3', payload: 'global' });
            assert.strictEqual(run(global, home).stdout, 'global arg\n');
            // npm i --omit=optional of another version in a project
            const local = sandboxPackage(path.join(dir, 'p'), { version: '1.2.4', payload: 'local', local: true });
            cleanup(path.join(dir, 'p', 'node_modules', '@fuigo'));
            const res = run(local, home);
            assert.strictEqual(res.status, 1, res.stderr);
            assert.strictEqual(res.stdout, '', 'nothing may run');
            assert.ok(/no platform binary installed/.test(res.stderr) && /fuigo@1\.2\.4/.test(res.stderr), res.stderr);
            // The same version installed globally may stand in.
            const same = sandboxPackage(path.join(dir, 'q'), { version: '1.2.3', payload: 'unused', local: true });
            cleanup(path.join(dir, 'q', 'node_modules', '@fuigo'));
            assert.strictEqual(run(same, home).stdout, 'global arg\n');
        } finally { cleanup(dir); }
    });

    test('a platform package of another version is refused, not run', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { version: '1.2.4', payload: 'stale', local: true });
            const manifest = (nm) => path.join(nm, '@fuigo', platformKey, 'package.json');
            fs.writeFileSync(manifest(path.join(dir, 'node_modules')), `{"name":"@fuigo/${platformKey}","version":"1.2.3"}`);
            const res = run(sb, home);
            assert.strictEqual(res.status, 1, res.stderr);
            assert.strictEqual(res.stdout, '');
            assert.ok(/does not match/.test(res.stderr) && /1\.2\.3/.test(res.stderr), res.stderr);
            const g = sandboxPackage(path.join(dir, 'g'), { version: '1.2.4', payload: 'stale' });
            fs.writeFileSync(manifest(path.join(dir, 'g', 'lib', 'node_modules')), `{"name":"@fuigo/${platformKey}","version":"1.2.3"}`);
            const setup = setupStep(g, home);
            assert.notStrictEqual(setup.status, 0);
            assert.ok(/setup failed/.test(setup.stderr) && /does not match|1\.2\.3/.test(setup.stderr), setup.stderr);
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin', 'fuigo')), 'nothing installed from the wrong package');
        } finally { cleanup(dir); }
    });

    test('on a musl system (no glibc loader) the launcher says glibc is needed, never that npm skipped optional dependencies', () => {
        if (!supported || process.platform !== 'linux') return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { local: true });
            // Node sees no glibc loader, as on Alpine without a glibc layer.
            const preload = path.join(dir, 'no-glibc-loader.js');
            fs.writeFileSync(preload, "const fs = require('fs'); const real = fs.existsSync;\n"
                + "fs.existsSync = (p) => /\\/ld-linux-/.test(String(p)) ? false : real(p);\n");
            const env = { NODE_OPTIONS: `--require=${preload}` };
            const platformPkg = path.join(dir, 'node_modules', '@fuigo', platformKey);
            for (const [label, drop] of [['platform package installed', false], ['platform package absent', true]]) {
                if (drop) fs.rmSync(platformPkg, { recursive: true, force: true });
                for (const extra of [{}, { FUIGO_INSTALL_ONLY: '1' }]) {
                    const res = run(sb, home, ['arg'], { ...env, ...extra });
                    const what = `${label}${extra.FUIGO_INSTALL_ONLY ? ', setup step' : ''}: ${res.stderr}`;
                    assert.notStrictEqual(res.status, 0, what);
                    assert.ok(/need glibc/.test(res.stderr), what);
                    assert.ok(!/optional/i.test(res.stderr), what);
                }
            }
            assert.ok(!fs.existsSync(path.join(home, '.fuigo', 'bin', 'fuigo')), 'nothing installed');
        } finally { cleanup(dir); }
    });

    test('a binary that cannot start gets a clear error, not a crash', () => {
        if (!supported) return;
        const dir = makeTmpDir();
        try {
            const home = mkHome(dir);
            const sb = sandboxPackage(dir, { local: true });
            // An interpreter that does not exist: exec fails as a glibc binary does on a system without its loader.
            fs.writeFileSync(path.join(dir, 'node_modules', '@fuigo', platformKey, 'bin', 'fuigo.br'),
                zlib.brotliCompressSync(Buffer.from('#!/nonexistent/ld-linux.so.2\n')));
            const res = run(sb, home);
            assert.strictEqual(res.status, 1, res.stderr);
            assert.ok(/fuigo: cannot run .*ENOENT/.test(res.stderr), res.stderr);
            assert.ok(!/node:internal|Unhandled/.test(res.stderr), `no stack trace: ${res.stderr}`);
        } finally { cleanup(dir); }
    });

}

// ─── Global-install detection and the Windows downgrade guard (P30) ─────

console.log('\nglobal install detection\n');
{
    const { classifyGlobal, globalPrefixes, npmrcPrefix, canonicalVersion } = require('../bin/fuigo-replace.js');

    test('`npm root -g` runs from the user\'s home, never from the launch folder', () => {
        const cp = require('child_process');
        const { globalInstallKind } = require('../bin/fuigo-replace.js');
        const dir = makeTmpDir();
        const realExec = cp.execFileSync;
        const seen = [];
        try {
            const pkgBin = path.join(dir, 'proj', 'node_modules', 'fuigo', 'bin');
            fs.mkdirSync(pkgBin, { recursive: true });
            fs.writeFileSync(path.join(dir, 'proj', 'package.json'), '{}');
            fs.writeFileSync(path.join(pkgBin, '..', 'package.json'), '{"name":"fuigo","version":"9.9.9"}');
            cp.execFileSync = (cmd, args, opts) => { seen.push({ cmd, args, opts }); return '/nonexistent/lib/node_modules\n'; };
            assert.strictEqual(globalInstallKind(pkgBin), null);
            assert.strictEqual(seen.length, 1, 'the ambiguous layout asks npm once');
            assert.strictEqual(seen[0].opts.cwd, os.homedir());
        } finally {
            cp.execFileSync = realExec;
            cleanup(dir);
        }
    });
    test('an other-manager global reports its manager', () => {
        const ctx = (env = {}) => ({ platform: 'linux', env, home: '/home/sean', prefixes: [] });
        for (const [pkgBin, env, manager] of [
            ['/home/sean/.local/share/pnpm/global/5/node_modules/fuigo/bin', {}, 'pnpm'],
            ['/home/sean/.config/yarn/global/node_modules/fuigo/bin', {}, 'yarn'],
            ['/home/sean/.bun/install/global/node_modules/fuigo/bin', {}, 'bun'],
            ['/home/sean/.volta/tools/image/packages/fuigo/lib/node_modules/fuigo/bin', {}, 'volta'],
            ['/opt/pn/global/5/node_modules/fuigo/bin', { PNPM_HOME: '/opt/pn' }, 'pnpm'],
        ]) {
            const c = ctx(env);
            assert.strictEqual(classifyGlobal(pkgBin, c), 'other', pkgBin);
            assert.strictEqual(c.manager, manager, pkgBin);
        }
        const npm = ctx();
        assert.strictEqual(classifyGlobal('/usr/local/lib/node_modules/fuigo/bin', npm), 'npm');
        assert.strictEqual(npm.manager, undefined);
    });
    test('a Linux system without the glibc loader is detected; systems with it, and other OSes, are not', () => {
        const { missingGlibcLoader } = require('../bin/fuigo-replace.js');
        const none = () => false;
        assert.strictEqual(missingGlibcLoader({ platform: 'linux', arch: 'x64', exists: none }), '/lib64/ld-linux-x86-64.so.2');
        assert.strictEqual(missingGlibcLoader({ platform: 'linux', arch: 'arm64', exists: none }), '/lib/ld-linux-aarch64.so.1');
        assert.strictEqual(missingGlibcLoader({ platform: 'linux', arch: 'x64', exists: () => true }), null);
        assert.strictEqual(missingGlibcLoader({ platform: 'darwin', arch: 'arm64', exists: none }), null);
        assert.strictEqual(missingGlibcLoader({ platform: 'win32', arch: 'x64', exists: none }), null);
    });
    const detect = (platform, pkgBin, env = {}, extra = {}) => {
        const ctx = { platform, env, home: platform === 'win32' ? 'C:\\Users\\sean' : '/home/sean', ...extra };
        // extra.pkgJson lists directories that contain a package.json (a project root).
        const pj = new Set((extra.pkgJson || []).map((d) => d.replace(/[\\/]+$/, '')));
        ctx.exists = (f) => pj.has(f.replace(/[\\/]package\.json$/, ''));
        ctx.prefixes = globalPrefixes({ ...ctx, execPaths: ctx.execPaths || [] });
        if (extra.globalRoots) ctx.globalRoots = extra.globalRoots;
        return classifyGlobal(pkgBin, ctx);
    };
    const W = 'win32';
    const winCases = [
        ['default %APPDATA%\\npm', 'C:\\Users\\sean\\AppData\\Roaming\\npm\\node_modules\\fuigo\\bin', { APPDATA: 'C:\\Users\\sean\\AppData\\Roaming' }, {}, 'npm'],
        ['custom prefix via npm_config_prefix', 'D:\\tools\\npm-global\\node_modules\\fuigo\\bin', { npm_config_prefix: 'D:\\tools\\npm-global' }, {}, 'npm'],
        ['custom prefix from npmrc', 'D:\\tools\\npm-global\\node_modules\\fuigo\\bin', {}, { npmrcPrefixes: ['D:\\tools\\npm-global'] }, 'npm'],
        ['case-insensitive prefix', 'd:\\Tools\\NPM-Global\\node_modules\\fuigo\\bin', { npm_config_prefix: 'D:\\tools\\npm-global\\' }, {}, 'npm'],
        ['prefix next to node.exe', 'C:\\Program Files\\nodejs\\node_modules\\fuigo\\bin', {}, { execPaths: ['C:\\Program Files\\nodejs\\node.exe'] }, 'npm'],
        ['nvm-windows, running under another node version', 'C:\\Users\\sean\\AppData\\Roaming\\nvm\\v18.19.0\\node_modules\\fuigo\\bin',
            {}, { execPaths: ['C:\\Users\\sean\\AppData\\Roaming\\nvm\\v20.11.0\\node.exe'] }, 'npm'],
        ['Scoop nodejs, current\\bin', 'C:\\Users\\sean\\scoop\\apps\\nodejs\\current\\bin\\node_modules\\fuigo\\bin', {}, { execPaths: ['C:\\Users\\sean\\scoop\\apps\\nodejs\\current\\node.exe'] }, 'npm'],
        ['Scoop nodejs, persist layout', 'C:\\Users\\sean\\scoop\\persist\\nodejs\\bin\\node_modules\\fuigo\\bin', { SCOOP: 'C:\\Users\\sean\\scoop' }, {}, 'npm'],
        ['Scoop nodejs, versioned app dir, custom SCOOP', 'E:\\apps-root\\apps\\nodejs\\21.6.0\\bin\\node_modules\\fuigo\\bin', { SCOOP: 'E:\\apps-root' }, {}, 'npm'],
        ['Volta', 'C:\\Users\\sean\\AppData\\Local\\Volta\\tools\\image\\packages\\fuigo\\lib\\node_modules\\fuigo\\bin', { LOCALAPPDATA: 'C:\\Users\\sean\\AppData\\Local' }, {}, 'other'],
        ['Volta, VOLTA_HOME', 'F:\\v\\tools\\image\\packages\\fuigo\\node_modules\\fuigo\\bin', { VOLTA_HOME: 'F:\\v' }, {}, 'other'],
        ['Yarn classic', 'C:\\Users\\sean\\AppData\\Local\\Yarn\\Data\\global\\node_modules\\fuigo\\bin', { LOCALAPPDATA: 'C:\\Users\\sean\\AppData\\Local' }, {}, 'other'],
        ['pnpm via PNPM_HOME', 'D:\\pn\\global\\5\\node_modules\\.pnpm\\fuigo@1.0.30\\node_modules\\fuigo\\bin', { PNPM_HOME: 'D:\\pn' }, {}, 'other'],
        ['pnpm default', 'C:\\Users\\sean\\AppData\\Local\\pnpm\\global\\5\\node_modules\\fuigo\\bin', {}, {}, 'other'],
        ['project-local', 'C:\\work\\app\\node_modules\\fuigo\\bin', { npm_config_prefix: 'D:\\tools\\npm-global' }, { execPaths: ['C:\\Program Files\\nodejs\\node.exe'], pkgJson: ['C:\\work\\app'] }, null],
        ['project named npm', 'C:\\work\\npm\\node_modules\\fuigo\\bin', { APPDATA: 'C:\\Users\\sean\\AppData\\Roaming' }, { pkgJson: ['C:\\work\\npm'] }, null],
        ['project called scoop-like but not nodejs', 'C:\\work\\scoop\\apps\\other\\bin\\node_modules\\fuigo\\bin', {}, { pkgJson: ['C:\\work\\scoop\\apps\\other\\bin'] }, null],
        ['pnpm project (.pnpm)', 'C:\\work\\app\\node_modules\\.pnpm\\fuigo@1.0.30\\node_modules\\fuigo\\bin', {}, {}, null],
        ['yarn berry project (.yarn)', 'C:\\work\\app\\.yarn\\unplugged\\fuigo-npm-abc\\node_modules\\fuigo\\bin', {}, {}, null],
        ['M4: plain APPDATA\\npm with no env and no npmrc', 'C:\\Users\\sean\\AppData\\Roaming\\npm\\node_modules\\fuigo\\bin', {}, {}, 'npm'],
        ['M4: unknown prefix drive, nothing set', 'Z:\\weird\\prefix\\node_modules\\fuigo\\bin', {}, {}, 'npm'],
        ['npx cache', 'C:\\Users\\sean\\AppData\\Local\\npm-cache\\_npx\\abc123\\node_modules\\fuigo\\bin', { APPDATA: 'C:\\Users\\sean\\AppData\\Roaming' }, {}, null],
        ['not under node_modules', 'C:\\src\\fuigo\\bin', {}, {}, null],
    ];
    for (const [name, p, env, extra, want] of winCases) {
        test(`windows: ${name} -> ${want}`, () => assert.strictEqual(detect(W, p, env, extra), want));
    }
    const U = 'linux';
    const unixCases = [
        ['/usr/local prefix', '/usr/local/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['prefix from node location', '/opt/node-22/lib/node_modules/fuigo/bin', {}, { execPaths: ['/opt/node-22/bin/node'] }, 'npm'],
        ['npm_config_prefix', '/data/g/lib/node_modules/fuigo/bin', { npm_config_prefix: '/data/g' }, {}, 'npm'],
        ['PREFIX', '/data/p/lib/node_modules/fuigo/bin', { PREFIX: '/data/p' }, {}, 'npm'],
        ['~/.npm-global', '/home/sean/.npm-global/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['npmrc prefix', '/srv/x/lib/node_modules/fuigo/bin', {}, { npmrcPrefixes: ['/srv/x'] }, 'npm'],
        ['nvm, another node version', '/home/sean/.nvm/versions/node/v18.20.0/lib/node_modules/fuigo/bin', {}, { execPaths: ['/home/sean/.nvm/versions/node/v22.1.0/bin/node'] }, 'npm'],
        ['Yarn classic ~/.config/yarn/global', '/home/sean/.config/yarn/global/node_modules/fuigo/bin', {}, {}, 'other'],
        ['Yarn classic, XDG_CONFIG_HOME', '/cfg/yarn/global/node_modules/fuigo/bin', { XDG_CONFIG_HOME: '/cfg' }, {}, 'other'],
        ['pnpm global store', '/home/sean/.local/share/pnpm/global/5/node_modules/.pnpm/fuigo@1/node_modules/fuigo/bin', {}, {}, 'other'],
        ['pnpm, PNPM_HOME', '/pn/global/5/node_modules/fuigo/bin', { PNPM_HOME: '/pn' }, {}, 'other'],
        ['bun', '/home/sean/.bun/install/global/node_modules/fuigo/bin', {}, {}, 'other'],
        ['Volta', '/home/sean/.volta/tools/image/packages/fuigo/lib/node_modules/fuigo/bin', {}, {}, 'other'],
        ['a project whose root dir is named lib', '/home/sean/work/lib/node_modules/fuigo/bin', {}, { execPaths: ['/usr/local/bin/node'], pkgJson: ['/home/sean/work/lib'] }, null],
        ['project-local', '/home/sean/work/app/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/work/app'] }, null],
        ['known prefix /usr/local with a stray package.json beside node_modules is still global (r3)', '/usr/local/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/usr/local/lib'] }, 'npm'],
        ['project-local, not lib-shaped, no package.json', '/home/sean/work/app/node_modules/fuigo/bin', {}, {}, null],
        ['pnpm project (.pnpm)', '/home/sean/work/app/node_modules/.pnpm/fuigo@1.0.30/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/work/app'] }, null],
        ['pnpm project (.pnpm), package.json absent', '/home/sean/work/app/node_modules/.pnpm/fuigo@1.0.30/node_modules/fuigo/bin', {}, {}, null],
        ['yarn berry project (.yarn)', '/home/sean/work/app/.yarn/unplugged/fuigo-npm-abc/node_modules/fuigo/bin', {}, {}, null],
        ['nested dependency of a package', '/home/sean/work/app/node_modules/other/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/work/app/node_modules/other'] }, null],
        ['M4: asdf legacy <ver>/.npm prefix', '/home/sean/.asdf/installs/nodejs/20.11.0/.npm/lib/node_modules/fuigo/bin', {}, { execPaths: ['/home/sean/.asdf/installs/nodejs/20.11.0/bin/node'] }, 'npm'],
        ['M4: env prefix not inherited (shell from a GUI app)', '/data/g/lib/node_modules/fuigo/bin', {}, { execPaths: ['/opt/node/bin/node'] }, 'npm'],
        ['M4: prefix only in npm builtin npmrc', '/srv/builtin/lib/node_modules/fuigo/bin', {}, { execPaths: ['/opt/node/bin/node'] }, 'npm'],
        ['M4: nvm with non-default NVM_DIR under another version', '/data/nvmdir/versions/node/v18.20.0/lib/node_modules/fuigo/bin', { NVM_DIR: '/data/nvmdir' }, { execPaths: ['/data/nvmdir/versions/node/v22.1.0/bin/node'] }, 'npm'],
        ['Homebrew /opt/homebrew', '/opt/homebrew/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['Homebrew Cellar realpath', '/opt/homebrew/Cellar/node/22.1.0/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['mise', '/home/sean/.local/share/mise/installs/node/22.1.0/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['linuxbrew', '/home/linuxbrew/.linuxbrew/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['/usr prefix', '/usr/lib/node_modules/fuigo/bin', {}, {}, 'npm'],
        ['npx cache', '/home/sean/.npm/_npx/9f8e/node_modules/fuigo/bin', {}, {}, null],
        ['npx cache with a package.json inside', '/home/sean/.npm/_npx/9f8e/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/.npm/_npx/9f8e'] }, null],
    ];
    for (const [name, p, env, extra, want] of unixCases) {
        test(`unix: ${name} -> ${want}`, () => assert.strictEqual(detect(U, p, env, extra), want));
    }
    // A global prefix with a package.json beside its node_modules is global when npm says so.
    const rootsOf = (...r) => ({ globalRoots: () => r });
    const failing = { globalRoots: () => { throw new Error('npm: not found'); } };
    test('windows: prefix = home dir with ~\\package.json beside node_modules is global (npm root -g matches)', () => {
        assert.strictEqual(detect(W, 'C:\\Users\\sean\\node_modules\\fuigo\\bin', { npm_config_prefix: 'C:\\Users\\sean' },
            { pkgJson: ['C:\\Users\\sean'], ...rootsOf('C:\\Users\\sean\\node_modules') }), 'npm');
    });
    test('windows: root compare is case-insensitive and separator-normalised', () => {
        assert.strictEqual(detect(W, 'c:\\users\\SEAN\\node_modules\\fuigo\\bin', {}, { pkgJson: ['c:\\users\\SEAN'], ...rootsOf('C:/Users/sean/node_modules/') }), 'npm');
    });
    test('unix: ~/.local prefix with a stray package.json is global (npm root -g matches)', () => {
        assert.strictEqual(detect(U, '/home/sean/.local/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/.local/lib'], ...rootsOf('/home/sean/.local/lib/node_modules') }), 'npm');
    });
    test('unix: project with package.json stays local when npm root -g names another dir', () => {
        assert.strictEqual(detect(U, '/home/sean/work/app/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/work/app'], ...rootsOf('/usr/local/lib/node_modules') }), null);
    });
    test('unix: masked `***` global root matches exactly one segment per star', () => {
        const bin = '/home/u/3f2b9c1e-8d4a-4f6b-9a7c-1e2d3f4a5b6c/g/lib/node_modules/fuigo/bin';
        assert.strictEqual(detect(U, bin, {}, { pkgJson: ['/home/u/3f2b9c1e-8d4a-4f6b-9a7c-1e2d3f4a5b6c/g/lib'], ...rootsOf('/home/u/***/g/lib/node_modules') }), 'npm');
        // a different tail, or a different depth, is not the same root
        assert.strictEqual(detect(U, bin, {}, { pkgJson: ['/home/u/3f2b9c1e-8d4a-4f6b-9a7c-1e2d3f4a5b6c/g/lib'], ...rootsOf('/home/u/***/h/lib/node_modules') }), null);
        assert.strictEqual(detect(U, bin, {}, { pkgJson: ['/home/u/3f2b9c1e-8d4a-4f6b-9a7c-1e2d3f4a5b6c/g/lib'], ...rootsOf('/home/***/lib/node_modules') }), null);
    });
    test('npm missing or failing falls back to the package.json rule (local)', () => {
        assert.strictEqual(detect(U, '/srv/zz/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/srv/zz/lib'], ...failing }), null);
        assert.strictEqual(detect(U, '/srv/zz/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/srv/zz/lib'], ...rootsOf() }), null);
        assert.strictEqual(detect(U, '/srv/zz/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/srv/zz/lib'] }), null);
    });
    test('npm is consulted only in the ambiguous package.json case', () => {
        let calls = 0;
        const spy = { globalRoots: () => { calls++; return []; } };
        detect(U, '/usr/local/lib/node_modules/fuigo/bin', {}, { ...spy });
        detect(U, '/home/sean/.npm/_npx/9f8e/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/.npm/_npx/9f8e'], ...spy });
        assert.strictEqual(calls, 0);
        detect(U, '/home/sean/work/app/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/work/app'], ...spy });
        assert.strictEqual(calls, 1);
    });
    test('a known prefix resolves the ambiguous case without asking npm (home prefix, ~/.local)', () => {
        let calls = 0;
        const spy = { globalRoots: () => { calls++; return []; } };
        assert.strictEqual(detect(W, 'C:\\Users\\sean\\node_modules\\fuigo\\bin', { npm_config_prefix: 'C:\\Users\\sean' }, { pkgJson: ['C:\\Users\\sean'], ...spy }), 'npm');
        assert.strictEqual(detect(W, 'c:\\users\\SEAN\\node_modules\\fuigo\\bin', { npm_config_prefix: 'C:\\Users\\sean\\' }, { pkgJson: ['c:\\users\\SEAN'], ...spy }), 'npm');
        assert.strictEqual(detect(U, '/home/sean/.local/lib/node_modules/fuigo/bin', {}, { pkgJson: ['/home/sean/.local/lib'], ...spy }), 'npm');
        assert.strictEqual(calls, 0);
    });
    test('real globalInstallKind: read-only package dir -> per-user cache, one npm spawn over 3 launches, no ~/.fuigo', () => {
        const dir = makeTmpDir();
        const saved = { HOME: process.env.HOME, XDG: process.env.XDG_CACHE_HOME, LA: process.env.LOCALAPPDATA };
        const cpm = require('child_process');
        const orig = cpm.execFileSync;
        try {
            const home = path.join(dir, 'home');
            fs.mkdirSync(home, { recursive: true });
            process.env.HOME = home;
            process.env.XDG_CACHE_HOME = path.join(home, 'xdg');
            process.env.LOCALAPPDATA = path.join(home, 'lad');
            const pkg = path.join(dir, 'proj', 'node_modules', 'fuigo');
            const bin = path.join(pkg, 'bin');
            fs.mkdirSync(bin, { recursive: true });
            fs.writeFileSync(path.join(dir, 'proj', 'package.json'), '{"name":"proj"}');
            fs.writeFileSync(path.join(pkg, 'package.json'), '{"name":"fuigo","version":"1.0.30"}');
            // a directory squatting on the cache name makes the package-dir write fail even as root
            fs.mkdirSync(path.join(pkg, '.fuigo-npm-root.json'));
            let calls = 0;
            cpm.execFileSync = () => { calls++; return '/some/other/lib/node_modules\n'; };
            const { globalInstallKind } = require('../bin/fuigo-replace.js');
            for (let i = 0; i < 3; i++) assert.strictEqual(globalInstallKind(bin), null);
            assert.strictEqual(calls, 1, 'second and third launch hit the user cache');
            const files = [];
            (function walk(d) { for (const e of fs.readdirSync(d, { withFileTypes: true })) { const f = path.join(d, e.name); if (e.isDirectory()) walk(f); else files.push(f); } })(home);
            assert.ok(files.some((f) => path.basename(f) === 'fuigo-npm-root.json'), 'user cache written: ' + files.join(','));
            assert.ok(!fs.existsSync(path.join(home, '.fuigo')), '~/.fuigo must not be created');
            // a version bump re-asks, then is cached too
            fs.writeFileSync(path.join(pkg, 'package.json'), '{"name":"fuigo","version":"1.0.31"}');
            assert.strictEqual(globalInstallKind(bin), null);
            assert.strictEqual(calls, 2);
            assert.strictEqual(globalInstallKind(bin), null);
            assert.strictEqual(calls, 2);
            // a failed (timed out) npm is not cached
            fs.writeFileSync(path.join(pkg, 'package.json'), '{"name":"fuigo","version":"1.0.32"}');
            cpm.execFileSync = () => { calls++; throw new Error('ETIMEDOUT'); };
            assert.strictEqual(globalInstallKind(bin), null);
            assert.strictEqual(globalInstallKind(bin), null);
            assert.strictEqual(calls, 4, 'failures stay uncached');
        } finally {
            cpm.execFileSync = orig;
            for (const [k, v] of [['HOME', saved.HOME], ['XDG_CACHE_HOME', saved.XDG], ['LOCALAPPDATA', saved.LA]]) { if (v === undefined) delete process.env[k]; else process.env[k] = v; }
            cleanup(dir);
        }
    });
    for (const attack of ['other-owner', 'group-writable', 'symlinked-dir', 'planted-file-other-owner']) {
        test(`user npm-root cache ignored when untrusted: ${attack}`, () => {
            if (process.platform === 'win32') return;
            const dir = makeTmpDir();
            const saved = { HOME: process.env.HOME, XDG: process.env.XDG_CACHE_HOME, TMPDIR: process.env.TMPDIR };
            const cpm = require('child_process');
            const orig = cpm.execFileSync;
            const { globalInstallKind, npmRootCacheHooks } = require('../bin/fuigo-replace.js');
            const origLstat = npmRootCacheHooks.lstat;
            try {
                process.env.HOME = path.join(dir, 'home');
                process.env.XDG_CACHE_HOME = path.join(dir, 'xdg');
                process.env.TMPDIR = path.join(dir, 'tmp');
                fs.mkdirSync(process.env.TMPDIR, { recursive: true });
                const proj = path.join(dir, 'proj');
                const pkg = path.join(proj, 'node_modules', 'fuigo');
                const bin = path.join(pkg, 'bin');
                fs.mkdirSync(bin, { recursive: true });
                fs.writeFileSync(path.join(proj, 'package.json'), '{"name":"proj"}');
                fs.writeFileSync(path.join(pkg, 'package.json'), '{"name":"fuigo","version":"1.0.30"}');
                fs.mkdirSync(path.join(pkg, '.fuigo-npm-root.json')); // package dir not writable
                const cdir = path.join(dir, 'xdg', 'fuigo');
                const cfile = path.join(cdir, 'fuigo-npm-root.json');
                const key = [fs.realpathSync(pkg), '1.0.30', fs.realpathSync(process.execPath)].join('|');
                // the attacker's file claims the victim project's node_modules is the global root
                const plant = JSON.stringify({ [key]: [path.join(proj, 'node_modules')] });
                if (attack === 'symlinked-dir') {
                    const real = path.join(dir, 'evil'); fs.mkdirSync(real, { mode: 0o700 });
                    fs.writeFileSync(path.join(real, 'fuigo-npm-root.json'), plant);
                    fs.mkdirSync(path.dirname(cdir), { recursive: true });
                    fs.symlinkSync(real, cdir);
                } else {
                    fs.mkdirSync(cdir, { recursive: true, mode: 0o700 });
                    fs.writeFileSync(cfile, plant);
                    if (attack === 'group-writable') fs.chmodSync(cdir, 0o770);
                    if (attack === 'other-owner') npmRootCacheHooks.lstat = (f) => { const st = fs.lstatSync(f); return f === cdir ? Object.create(st, { uid: { value: process.getuid() + 1 }, isDirectory: { value: () => true }, isSymbolicLink: { value: () => false } }) : st; };
                    if (attack === 'planted-file-other-owner') npmRootCacheHooks.lstat = (f) => { const st = fs.lstatSync(f); return f === cfile ? Object.create(st, { uid: { value: process.getuid() + 1 }, isFile: { value: () => true }, isSymbolicLink: { value: () => false } }) : st; };
                }
                let calls = 0;
                cpm.execFileSync = () => { calls++; return '/some/other/lib/node_modules\n'; };
                assert.strictEqual(globalInstallKind(bin), null, 'planted root must not make the project copy global');
                assert.strictEqual(calls, 1, 'untrusted cache is ignored, npm asked');
                if (attack === 'symlinked-dir') assert.strictEqual(fs.readFileSync(path.join(dir, 'evil', 'fuigo-npm-root.json'), 'utf8'), plant, 'nothing written through the symlink');
            } finally {
                npmRootCacheHooks.lstat = origLstat;
                cpm.execFileSync = orig;
                for (const [k, v] of [['HOME', saved.HOME], ['XDG_CACHE_HOME', saved.XDG], ['TMPDIR', saved.TMPDIR]]) { if (v === undefined) delete process.env[k]; else process.env[k] = v; }
                cleanup(dir);
            }
        });
    }
    test('real globalInstallKind: a project-local copy spawns nothing on repeat launches (npm output cached)', () => {
        const dir = makeTmpDir();
        try {
            const bin = path.join(dir, 'proj', 'node_modules', 'fuigo', 'bin');
            fs.mkdirSync(bin, { recursive: true });
            fs.writeFileSync(path.join(dir, 'proj', 'package.json'), '{"name":"proj"}');
            fs.writeFileSync(path.join(dir, 'proj', 'node_modules', 'fuigo', 'package.json'), '{"name":"fuigo","version":"1.0.30"}');
            const cp = require('child_process');
            const orig = cp.execFileSync;
            let calls = 0;
            cp.execFileSync = () => { calls++; return '/some/other/lib/node_modules\n'; };
            try {
                const { globalInstallKind } = require('../bin/fuigo-replace.js');
                assert.strictEqual(globalInstallKind(bin), null);
                assert.strictEqual(calls, 1, 'first launch asks npm once');
                assert.strictEqual(globalInstallKind(bin), null);
                assert.strictEqual(globalInstallKind(bin), null);
                assert.strictEqual(calls, 1, 'later launches use the cache');
                // a new installed version re-asks
                fs.writeFileSync(path.join(dir, 'proj', 'node_modules', 'fuigo', 'package.json'), '{"name":"fuigo","version":"1.0.31"}');
                assert.strictEqual(globalInstallKind(bin), null);
                assert.strictEqual(calls, 2);
                // and the cached npm-only answer still resolves a global copy
                const gbin = path.join(dir, 'g', 'lib', 'node_modules', 'fuigo', 'bin');
                fs.mkdirSync(gbin, { recursive: true });
                fs.writeFileSync(path.join(dir, 'g', 'lib', 'package.json'), '{}');
                fs.writeFileSync(path.join(dir, 'g', 'lib', 'node_modules', 'fuigo', 'package.json'), '{"name":"fuigo","version":"1.0.30"}');
                cp.execFileSync = () => { calls++; return fs.realpathSync(path.join(dir, 'g', 'lib', 'node_modules')) + '\n'; };
                assert.strictEqual(globalInstallKind(gbin), 'npm');
            } finally { cp.execFileSync = orig; }
        } finally { cleanup(dir); }
    });
    test('a normal global install (no package.json beside node_modules) never spawns npm', () => {
        const dir = makeTmpDir();
        try {
            const gbin = path.join(dir, 'g', 'lib', 'node_modules', 'fuigo', 'bin');
            fs.mkdirSync(gbin, { recursive: true });
            const cp = require('child_process');
            const orig = cp.execFileSync;
            let calls = 0;
            cp.execFileSync = () => { calls++; return ''; };
            try {
                assert.strictEqual(require('../bin/fuigo-replace.js').globalInstallKind(gbin), 'npm');
                assert.strictEqual(calls, 0);
            } finally { cp.execFileSync = orig; }
        } finally { cleanup(dir); }
    });
    test('npmrcPrefix reads prefix=, expands ${VAR} and ~, ignores comments, last one wins', () => {
        assert.strictEqual(npmrcPrefix('; prefix=/no\nregistry=x\nprefix = "D:\\\\npm"\n', {}, '/h'), 'D:\\\\npm');
        assert.strictEqual(npmrcPrefix('prefix=${APPDATA}\\npm', { APPDATA: 'C:\\Users\\s\\AppData\\Roaming' }, 'C:\\h'), 'C:\\Users\\s\\AppData\\Roaming\\npm');
        assert.strictEqual(npmrcPrefix('prefix=~/.npm-global', {}, '/home/s'), '/home/s/.npm-global');
        assert.strictEqual(npmrcPrefix('registry=x', {}, '/h'), null);
    });

    console.log('\nWindows downgrade guard (canonicalVersion)\n');
    const winBin = (dir, files, stamp) => {
        for (const [n, c] of Object.entries(files)) fs.writeFileSync(path.join(dir, n), c);
        if (stamp !== undefined) fs.writeFileSync(path.join(dir, '.fuigo-npm-stamp'), JSON.stringify([stamp, 'C:\\pkg', '1:2']));
        return path.join(dir, 'fuigo.exe');
    };
    test('windows: the stamp names the version of the fuigo.exe copy', () => {
        const dir = makeTmpDir();
        try {
            const exe = winBin(dir, { 'fuigo.exe': 'BBBB', 'fuigo-1.0.29.exe': 'AAAA', 'fuigo-1.0.30.exe': 'BBBB' }, '1.0.30');
            assert.strictEqual(canonicalVersion(exe, 'win32'), '1.0.30');
        } finally { cleanup(dir); }
    });
    test('windows: no stamp -> the newest versioned exe with the same size', () => {
        const dir = makeTmpDir();
        try {
            const exe = winBin(dir, { 'fuigo.exe': 'BBBB', 'fuigo-1.0.9.exe': 'BBBB', 'fuigo-1.0.10.exe': 'BBBB', 'fuigo-1.0.11.exe': 'CCCCCC' });
            assert.strictEqual(canonicalVersion(exe, 'win32'), '1.0.10');
        } finally { cleanup(dir); }
    });
    test('windows: a stamp for a version that is not on disk is ignored', () => {
        const dir = makeTmpDir();
        try {
            const exe = winBin(dir, { 'fuigo.exe': 'AAAA', 'fuigo-1.0.28.exe': 'AAAA' }, '1.0.99');
            assert.strictEqual(canonicalVersion(exe, 'win32'), '1.0.28');
        } finally { cleanup(dir); }
    });
    test('windows: missing fuigo.exe, a garbage stamp and a non-win32 platform all give null/fallback', () => {
        const dir = makeTmpDir();
        try {
            assert.strictEqual(canonicalVersion(path.join(dir, 'fuigo.exe'), 'win32'), null);
            const exe = winBin(dir, { 'fuigo.exe': 'AAAA', 'fuigo-1.0.28.exe': 'AAAA', '.fuigo-npm-stamp': 'not json' });
            assert.strictEqual(canonicalVersion(exe, 'win32'), '1.0.28');
            assert.strictEqual(canonicalVersion(exe, 'linux'), null, 'a Unix regular file stays unknown');
        } finally { cleanup(dir); }
    });
}

// ─── Summary ───────────────────────────────────────────────────────────

console.log(`\n${passed} passed, ${failed} failed`);
process.exit(failed > 0 ? 1 : 0);
