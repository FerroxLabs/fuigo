#!/usr/bin/env node
// Resolves the fuigo binary and runs it, in order of preference:
//   1. $FUIGO_HOME/bin/fuigo, when its stamp says it was installed from this
//      exact package payload
//   2. install it (fuigo-install.js, loaded only then) from the per-platform
//      @fuigo/<platform> package: decompress into $FUIGO_HOME/bin, link, write
//      config. This replaces an npm postinstall script, which npm 11 warns about.
//   3. decompress in place under node_modules (no resolvable version, an
//      unwritable home, or a package that is not a global install)
//
// Only a GLOBAL install (npm's prefix, or a pnpm/yarn/bun global store) manages
// $FUIGO_HOME/bin and config.toml. A project-local or npx copy runs its own packaged
// binary and touches nothing under $FUIGO_HOME, so two installs of different versions
// never take turns re-swapping the user's binary. A launch also never moves
// $FUIGO_HOME/bin to an OLDER version than it already points at.
//
// FUIGO_INSTALL_ONLY=1 is the setup step Fuigo's own updater runs after `npm i -g`
// (npm no longer runs an install script): do the install above synchronously, do not
// exec the binary, and exit non-zero unless $FUIGO_HOME/bin/fuigo now points at this
// package's version. It installs even when that is a downgrade (an explicit request).
//
// Binaries ship brotli-compressed to stay under npm's tarball size limit.
const { spawn } = require('child_process');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { installStamp, STAMP_NAME, globalInstallKind, compareVersions, canonicalVersion, missingGlibcLoader } = require('./fuigo-replace.js');

const pkgName = 'fuigo';
const IS_WINDOWS = process.platform === 'win32';
const EXE = IS_WINDOWS ? '.exe' : '';
const BIN_NAME = `fuigo${EXE}`;
// $FUIGO_HOME/bin (else ~/.fuigo/bin), matching the Rust fuigo_home():
// a symlinked $HOME resolves the same way.
function defaultFuigoHome() {
    const home = os.homedir();
    try { return path.join(fs.realpathSync(home), '.fuigo'); } catch { return path.join(home, '.fuigo'); }
}
const INSTALL_ONLY = process.env.FUIGO_INSTALL_ONLY === '1';
const FUIGO_HOME = process.env.FUIGO_HOME ?? defaultFuigoHome();
const CANONICAL_DIR = path.join(FUIGO_HOME, 'bin');
const CANONICAL_PATH = path.join(CANONICAL_DIR, BIN_NAME);
// Decided once, from where this package lives (see globalInstallKind): null for a
// project-local or npx copy. GLOBAL.manager names the manager of an 'other' global.
const GLOBAL = {};
const GLOBAL_KIND = globalInstallKind(__dirname, GLOBAL);
// How to update a global another package manager installed: `npm i -g` would not reach it.
const UPDATE_COMMANDS = { pnpm: 'pnpm add -g fuigo@latest', yarn: 'yarn global add fuigo@latest', bun: 'bun add -g fuigo@latest', volta: 'volta install fuigo@latest' };

function readLocalVersion() {
    try { return require('../package.json').version; } catch { return undefined; }
}

// The platform packages are scoped under the `fuigo` npm org: @fuigo/<platform>-<arch>.
// The meta package stays unscoped -- it is the name users install, and this is
// the same split @next, @anthropic-ai and @vscode use for native sidecars.
//
// Scoping is not cosmetic. npm's spam filter refuses to CREATE an unscoped
// package name containing the token `win32-arm64` (403 "Package name triggered
// spam detection"), which is why fuigo-win32-arm64 never existed at any version
// and Windows ARM shipped without a binary until 1.0.3. Measured: the refused
// name fails even when published ALONE ten minutes after a successful sibling,
// while the same binary under a different name publishes fine. A scope removes
// that entire class of failure for every platform, not just the one that hit it.
//
// The DIRECTORY is still fuigo-<platform>-<arch>; only the npm name is scoped.
const platformPackageName = (k) => `@fuigo/${k}`;

// { dir } of this package's platform package, or { dir: null } when npm skipped the matching optional
// dependency (unsupported platform, or --omit=optional). A package that resolves but is another version
// (e.g. one installed directly higher up node_modules) is not ours: { dir: null, mismatch }.
function resolvePlatformPackageDir(version) {
    const platformPkg = platformPackageName(`${process.platform}-${process.arch}`);
    let dir;
    try {
        dir = path.dirname(require.resolve(`${platformPkg}/package.json`));
    } catch {
        return { dir: null };
    }
    let manifest = {};
    try { manifest = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8')); } catch {}
    if (manifest.name !== platformPkg || (version && manifest.version !== version)) {
        return { dir: null, mismatch: `${dir} holds ${manifest.name}@${manifest.version}, not ${platformPkg}@${version}` };
    }
    return { dir };
}

function exitUnsupportedLibc(loader) {
    console.error(`${pkgName}: this Linux system has no glibc loader (${loader}); it looks like a musl system such as Alpine.`);
    console.error(`  Fuigo's Linux binaries need glibc. Use a glibc-based distribution or image (Debian, Ubuntu, Fedora, ...).`);
    process.exit(1);
}

// The canonical binary may stand in only when it is known to be this package's version.
function canonicalIfSameVersion(version) {
    if (!version || !fs.existsSync(CANONICAL_PATH)) return null;
    return compareVersions(canonicalVersion(CANONICAL_PATH) ?? '', version) === 0 ? CANONICAL_PATH : null;
}

// The cheap check made on every node launch: the canonical binary exists and
// the stamp says it was installed from exactly this package's vendored payload
// (version, package location, payload size and mtime). A reinstall of the same
// version with a changed binary changes the payload stat, so it is picked up.
// A kept install (this version's file could not be replaced with the payload) is retried at most hourly.
const KEPT_RETRY_MS = 60 * 60 * 1000;
function isCurrent(stamp) {
    try {
        if (!fs.existsSync(CANONICAL_PATH)) return false;
        const text = fs.readFileSync(path.join(CANONICAL_DIR, STAMP_NAME), 'utf8');
        if (text === stamp) return true;
        const kept = text.startsWith(`${stamp}\nkept `) && Number(text.slice(stamp.length + 6));
        return kept > 0 && Date.now() - kept < KEPT_RETRY_MS;
    } catch {
        return false;
    }
}

function failSetup(why) {
    console.error(`${pkgName}: setup failed: ${why}`);
    process.exit(2);
}

function resolveBinary() {
    const glibcLoader = missingGlibcLoader();
    if (glibcLoader) {
        if (INSTALL_ONLY) failSetup(`this Linux system has no glibc loader (${glibcLoader}); Fuigo's Linux binaries need glibc`);
        exitUnsupportedLibc(glibcLoader);
    }
    const version = readLocalVersion();
    const { dir: platformDir, mismatch } = resolvePlatformPackageDir(version);
    if (!platformDir) {
        const wanted = platformPackageName(`${process.platform}-${process.arch}`);
        if (INSTALL_ONLY) failSetup(mismatch ?? `no platform package for ${process.platform}-${process.arch}`);
        // No payload to install from: the installed binary may stand in only if it is this same version.
        const same = canonicalIfSameVersion(version);
        if (same) return same;
        if (mismatch) {
            console.error(`${pkgName}: the platform package does not match this fuigo version: ${mismatch}.`);
        } else {
            console.error(`${pkgName}: no platform binary installed for ${process.platform}-${process.arch}.`);
            console.error(`  Expected sibling package ${wanted}.`);
            console.error(`  This usually means npm skipped optionalDependencies (e.g. --omit=optional)`);
            console.error(`  or the platform is not supported.`);
        }
        console.error(`  Reinstall fuigo${version ? `@${version}` : ''} with optional dependencies so npm installs ${wanted}${version ? `@${version}` : ''}.`);
        process.exit(1);
    }

    const binaryPath = path.join(platformDir, 'bin', BIN_NAME);
    const brotliPath = binaryPath + '.br';

    const managed = INSTALL_ONLY || GLOBAL_KIND !== null;
    if (INSTALL_ONLY && !version) failSetup('the package has no readable version');
    const expected = process.env.FUIGO_INSTALL_EXPECT_VERSION;
    if (INSTALL_ONLY && expected && version !== expected) {
        failSetup(`the installed package is fuigo@${version}, not the requested fuigo@${expected}`);
    }
    if (version && managed) {
        const stamp = installStamp(version, __dirname, brotliPath, binaryPath);
        if (isCurrent(stamp)) return CANONICAL_PATH;
        const linked = canonicalVersion(CANONICAL_PATH);
        const wouldDowngrade = !INSTALL_ONLY && linked !== null && compareVersions(linked, version) > 0;
        if (wouldDowngrade) {
            // A launch never moves ~/.fuigo/bin backwards: run this package's own binary in place.
            if (GLOBAL_KIND === 'other' && GLOBAL.manager) {
                // Typically `fuigo update` ran npm for a global this manager owns: say how to update it.
                console.error(`${pkgName}: this ${GLOBAL.manager} global is fuigo ${version}, but ${CANONICAL_PATH} is at ${linked}; running ${version}.`);
                console.error(`  Update it with: ${UPDATE_COMMANDS[GLOBAL.manager]}`);
            } else if (process.env.FUIGO_BOOTSTRAP_DEBUG) {
                console.error(`fuigo-bootstrap: ${CANONICAL_PATH} is at ${linked}, newer than ${version}; not downgrading`);
            }
        } else {
            // First run after an install or upgrade: do what a postinstall script used to.
            const installed = require('./fuigo-install.js').installCanonical({
                fuigoHome: FUIGO_HOME, version, brotliPath, binaryPath, stamp,
                pkgBinDir: __dirname, argv1: process.argv[1], installOnly: INSTALL_ONLY, globalKind: GLOBAL_KIND,
            });
            if (installed) return installed;
            if (INSTALL_ONLY) failSetup('the install did not complete');
        }
    } else if (!version && fs.existsSync(CANONICAL_PATH)) {
        return CANONICAL_PATH;
    }

    if (!fs.existsSync(binaryPath)
        && !require('./fuigo-install.js').writeVendorBinary(brotliPath, binaryPath, binaryPath)) {
        const same = canonicalIfSameVersion(version);
        if (same) return same;
        // A read-only node_modules: decompress into a per-user cache instead.
        const cached = version && require('./fuigo-install.js').userCacheBinary(version, brotliPath, binaryPath, __dirname);
        if (cached) return cached;
        console.error(`${pkgName}: missing binary at ${binaryPath}`);
        process.exit(1);
    }
    return binaryPath;
}

const execPath = resolveBinary();
if (INSTALL_ONLY) {
    // setup only: resolveBinary exits non-zero on failure
    const report = process.env.FUIGO_INSTALL_REPORT;
    if (report) {
        try {
            fs.writeFileSync(report, JSON.stringify({ version: readLocalVersion(), dir: path.resolve(__dirname, '..') }));
        } catch (e) { failSetup(`cannot write the install report: ${e.message}`); }
    }
    process.exit(0);
}
const childEnv = { ...process.env };
delete childEnv.FUIGO_GLOBAL_MANAGER;
if (GLOBAL_KIND === 'npm') {
    childEnv.FUIGO_MANAGED_BY_NPM = '1';
    delete childEnv.FUIGO_NPM_LOCAL;
} else if (GLOBAL_KIND === 'other') {
    // Not npm's: `fuigo update` must never run `npm i -g` (the old launcher would keep running) nor record npm
    // as the installer. Like a local copy it does not update itself; FUIGO_GLOBAL_MANAGER names the manager
    // whose command updates it.
    delete childEnv.FUIGO_MANAGED_BY_NPM;
    childEnv.FUIGO_NPM_LOCAL = '1';
    if (GLOBAL.manager) childEnv.FUIGO_GLOBAL_MANAGER = GLOBAL.manager;
} else {
    // A local/npx copy is not the user's global install: never let it look npm-managed.
    delete childEnv.FUIGO_MANAGED_BY_NPM;
    childEnv.FUIGO_NPM_LOCAL = '1';
}
const child = spawn(execPath, process.argv.slice(2), { stdio: 'inherit', env: childEnv });
child.on('error', (e) => {
    console.error(`${pkgName}: cannot run ${execPath}: ${e.message}`);
    process.exit(1);
});
child.on('exit', (code, signal) => {
    if (signal) {
        process.kill(process.pid, signal);
    } else {
        process.exit(code ?? 0);
    }
});
