#!/usr/bin/env node
// Tests for npm provenance readiness and the pinned post-publish verifier (packet P126).
//
//   node scripts/test-release-provenance.js
//
// Needs only node, tar and npm (for `npm pack` of local directories). Nothing is published and
// the network is never touched: the registry is a fake `npm` shim placed first on PATH, and
// the release workflow is checked as text.

const fs = require('fs');
const os = require('os');
const path = require('path');
const zlib = require('zlib');
const crypto = require('crypto');
const {execFileSync, spawnSync} = require('child_process');
const assert = require('assert/strict');

const SCRIPTS = __dirname;
const NPM_ROOT = path.resolve(SCRIPTS, '..', '..');
const REPO_ROOT = path.resolve(NPM_ROOT, '../../../..');
const PLATFORMS = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-arm64', 'win32-x64'];
const posixOnly = process.platform !== 'win32';

let passed = 0, failed = 0, skipped = 0;
function test(name, fn, {skip = false} = {}) {
    if (skip) { console.log(`  - ${name} (skipped)`); skipped++; return; }
    try { fn(); console.log(`  ✓ ${name}`); passed++; }
    catch (e) { console.error(`  ✗ ${name}\n    ${String(e.message).split('\n').join('\n    ')}`); failed++; }
}

const tmpDirs = [];
const tmp = (label = 't') => { const d = fs.mkdtempSync(path.join(os.tmpdir(), `fuigo-p126-${label}-`)); tmpDirs.push(d); return d; };
const write = (file, data, mode) => { fs.mkdirSync(path.dirname(file), {recursive: true}); fs.writeFileSync(file, data, mode ? {mode} : undefined); };
const readJson = f => JSON.parse(fs.readFileSync(f, 'utf8'));
const cleanEnv = extra => {
    const env = {...process.env};
    delete env.GITHUB_REPOSITORY; delete env.GITHUB_SHA; delete env.FUIGO_EXPECTED_RELEASE_COMMIT;
    return {...env, ...extra};
};
const run = (cmd, args, options = {}) => spawnSync(cmd, args, {encoding: 'utf8', ...options, env: cleanEnv(options.env)});
const sha = (algo, bytes, enc = 'hex') => crypto.createHash(algo).update(bytes).digest(enc);

const meta = require('./release-metadata');
const pinned = require('./pinned-npm');
const {verifyDigests, ASSET_PLATFORM} = require(path.join(REPO_ROOT, 'scripts/release/verify-release-digests.js'));
const version = readJson(path.join(NPM_ROOT, 'fuigo/package.json')).version;
const dirOf = p => (p ? `fuigo-${p}` : 'fuigo');

/** A copy of the npm package tree (scripts, bin, package.json files) plus the repo files it reads. */
function makeTree() {
    const root = tmp('tree');
    const npm = path.join(root, 'crates/codegen/fuigo-pager/npm');
    fs.cpSync(NPM_ROOT, npm, {recursive: true, filter: s => !s.includes('node_modules') && !s.endsWith('.tgz')});
    write(path.join(root, 'crates/codegen/fuigo-version/Cargo.toml'), `[package]\nname = "fuigo-version"\nversion = "${version}"\n`);
    for (const f of ['LICENSE', 'NOTICE', 'THIRD-PARTY-NOTICES', 'crates/codegen/fuigo-tools/THIRD_PARTY_NOTICES.md',
        'third_party/NOTICE', 'third_party/ordered_hashmap/LICENCE', 'third_party/graphlib_rust/LICENCE',
        'third_party/dagre_rust/LICENCE', 'third_party/mermaid-to-svg/LICENSE', 'third_party/mermaid-to-svg/THIRD_PARTY_NOTICES']) {
        write(path.join(root, f), `fixture ${f}\n`);
    }
    for (const p of PLATFORMS) {
        write(path.join(npm, `fuigo-${p}`, 'bin', p.startsWith('win32') ? 'fuigo.exe.br' : 'fuigo.br'), 'x');
    }
    execFileSync('node', [path.join(npm, 'fuigo/scripts/package-notices.js')], {cwd: npm});
    return {root, npm, scripts: path.join(npm, 'fuigo/scripts')};
}
const pkgJsonOf = (tree, p) => path.join(tree.npm, dirOf(p), 'package.json');

console.log('repository field on the committed packages');
test('all seven committed package.json files name this repository, with their own directory', () => {
    for (const p of [...PLATFORMS, null]) {
        const m = readJson(path.join(NPM_ROOT, dirOf(p), 'package.json'));
        assert.deepEqual(meta.repositoryProblems(m, dirOf(p)), [], dirOf(p));
        assert.equal(m.repository.url, 'git+https://github.com/FerroxLabs/fuigo.git');
        assert.equal(m.repository.directory, `crates/codegen/fuigo-pager/npm/${dirOf(p)}`);
    }
});
test('repositoryProblems rejects missing, wrong url, wrong directory and a foreign publisher', () => {
    const good = {name: 'x', repository: meta.repositoryFor('fuigo')};
    assert.deepEqual(meta.repositoryProblems(good, 'fuigo'), []);
    assert.deepEqual(meta.repositoryProblems(good, 'fuigo', 'FerroxLabs/fuigo'), []);
    assert.match(meta.repositoryProblems({name: 'x'}, 'fuigo')[0], /no "repository" field/);
    assert.match(meta.repositoryProblems({name: 'x', repository: 'github:FerroxLabs/fuigo'}, 'fuigo')[0], /expected/);
    assert.match(meta.repositoryProblems({name: 'x', repository: {...good.repository, url: 'git+https://github.com/a/b.git'}}, 'fuigo')[0], /expected/);
    assert.match(meta.repositoryProblems({name: 'x', repository: {...good.repository, directory: 'nope'}}, 'fuigo')[0], /expected/);
    assert.match(meta.repositoryProblems(good, 'fuigo', 'someone/fork').join('\n'), /not the publishing repository/);
});

console.log('sync-version requires and stamps repository');
test('--check fails when a package has no repository, the stamp adds it, then --check passes', () => {
    const t = makeTree();
    const target = pkgJsonOf(t, 'linux-x64');
    const m = readJson(target); delete m.repository;
    write(target, JSON.stringify(m, null, 4) + '\n');
    const bad = run('node', [path.join(t.scripts, 'sync-version.js'), '--check']);
    assert.equal(bad.status, 1, bad.stdout + bad.stderr);
    assert.match(bad.stderr, /fuigo-linux-x64 repository/);
    const stamp = run('node', [path.join(t.scripts, 'sync-version.js')]);
    assert.equal(stamp.status, 0, stamp.stderr);
    assert.deepEqual(readJson(target).repository, meta.repositoryFor('fuigo-linux-x64'));
    assert.equal(run('node', [path.join(t.scripts, 'sync-version.js'), '--check']).status, 0);
});
test('--check fails on the meta package with a wrong repository url', () => {
    const t = makeTree();
    const target = pkgJsonOf(t, null);
    const m = readJson(target); m.repository = {type: 'git', url: 'git+https://github.com/other/repo.git'};
    write(target, JSON.stringify(m, null, 4) + '\n');
    const bad = run('node', [path.join(t.scripts, 'sync-version.js'), '--check']);
    assert.equal(bad.status, 1);
    assert.match(bad.stderr, /meta repository/);
});

console.log('verify-package-archives requires repository in the packed manifest');
test('passes on a complete tree and writes the manifest', () => {
    const t = makeTree();
    const out = path.join(tmp('out'), 'pk');
    const r = run('node', [path.join(t.scripts, 'verify-package-archives.js'), out]);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.equal(readJson(path.join(out, 'release-manifest.json')).packages.length, 7);
});
test('fails when one package lacks repository', () => {
    const t = makeTree();
    const target = pkgJsonOf(t, 'win32-arm64');
    const m = readJson(target); delete m.repository;
    write(target, JSON.stringify(m, null, 4) + '\n');
    const r = run('node', [path.join(t.scripts, 'verify-package-archives.js'), path.join(tmp('out'), 'pk')]);
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /@fuigo\/win32-arm64: package\.json has no "repository" field/);
});
test('fails under Actions when repository does not name the publishing repository', () => {
    const t = makeTree();
    const r = run('node', [path.join(t.scripts, 'verify-package-archives.js'), path.join(tmp('out'), 'pk')],
        {env: {GITHUB_REPOSITORY: 'someone/fork'}});
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /not the publishing repository/);
    const ok = run('node', [path.join(t.scripts, 'verify-package-archives.js'), path.join(tmp('out'), 'pk2')],
        {env: {GITHUB_REPOSITORY: 'FerroxLabs/fuigo'}});
    assert.equal(ok.status, 0, ok.stderr);
});

/** A fake `npm` first on PATH. It logs argv, cwd and environment, and serves fixtures. */
function makeShim(fixtures) {
    const bin = tmp('shim');
    const log = path.join(bin, 'calls.jsonl');
    write(path.join(bin, 'fixtures.json'), JSON.stringify(fixtures));
    write(path.join(bin, 'npm'), `#!${process.execPath}
const fs = require('fs'), path = require('path');
const [, , ...argv] = process.argv;
fs.appendFileSync(${JSON.stringify(log)}, JSON.stringify({argv, cwd: process.cwd(), env: process.env}) + '\\n');
const fx = JSON.parse(fs.readFileSync(${JSON.stringify(path.join(bin, 'fixtures.json'))}, 'utf8'));
const args = argv.filter(a => !a.startsWith('--registry=') && !a.startsWith('--@fuigo:registry='));
const spec = args[1];
const f = fx[spec];
if (!f) { console.error('fake registry: E404 ' + spec); process.exit(1); }
if (args[0] === 'view') { console.log(f.viewIntegrity || f.integrity); process.exit(0); }
if (args[0] === 'pack') {
    const dest = argv[argv.indexOf('--pack-destination') + 1];
    fs.copyFileSync(f.tgz, path.join(dest, f.filename));
    console.log(JSON.stringify([{filename: f.filename}]));
    process.exit(0);
}
console.error('fake registry: unsupported ' + args.join(' ')); process.exit(1);
`, 0o755);
    return {bin, calls: () => fs.readFileSync(log, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l))};
}

/** A platform tarball like the registry serves. `shell` is the 'native' executable the verifier runs. */
// The binary stamp is the first 12 hex of the source TREE id (build.rs), never the commit id.
const gitOut = ref => execFileSync('git', ['-C', REPO_ROOT, 'rev-parse', ref], {encoding: 'utf8'}).trim();
const TREE12 = gitOut('HEAD^{tree}').slice(0, 12);
const COMMIT12 = gitOut('HEAD').slice(0, 12);
function makeFixtureTarball(platform, {repository, shell, stamp = TREE12} = {}) {
    const dir = tmp('pkg');
    const [os_, arch] = platform.split('-');
    const m = {name: `@fuigo/${platform}`, version, os: [os_], cpu: [arch]};
    if (repository !== null) m.repository = repository || meta.repositoryFor(`fuigo-${platform}`);
    write(path.join(dir, 'package/package.json'), JSON.stringify(m));
    const exe = shell || `#!/bin/sh\necho "fuigo ${version} (${stamp})"\n`;
    write(path.join(dir, 'package/bin', `${os_ === 'win32' ? 'fuigo.exe' : 'fuigo'}.br`), zlib.brotliCompressSync(Buffer.from(exe)));
    const tgz = path.join(tmp('tgz'), `fuigo-${platform}-${version}.tgz`);
    execFileSync('tar', ['-czf', tgz, '-C', dir, 'package']);
    const integrity = 'sha512-' + sha('sha512', fs.readFileSync(tgz), 'base64');
    return {tgz, filename: path.basename(tgz), integrity, exeSha256: sha('sha256', exe)};
}

// A file(1) stand-in so the architecture assertion sees what a real binary would say.
function makeFileShim(bin, text) {
    write(path.join(bin, 'file'), `#!/bin/sh\necho "${text}"\n`, 0o755);
}

const POISON = {npm_config_registry: 'https://evil.example/', NPM_CONFIG_REGISTRY: 'https://evil.example/',
    NODE_AUTH_TOKEN: 'sekret-token', HTTPS_PROXY: 'http://evil.example:3128', npm_config__authtoken: 'sekret-token'};

console.log('pinned npm (fake registry)');
test('publicNpm runs from an empty directory with only the pinned environment', () => {
    const fx = makeFixtureTarball('linux-x64');
    const shim = makeShim({[`@fuigo/linux-x64@${version}`]: fx});
    const home = tmp('home'); write(path.join(home, '.npmrc'), 'registry=https://evil.example/\n');
    const cwd = tmp('cwd'); write(path.join(cwd, '.npmrc'), 'registry=https://evil.example/\n');
    const saved = {...process.env};
    try {
        Object.assign(process.env, POISON, {PATH: `${shim.bin}${path.delimiter}${process.env.PATH}`, HOME: home});
        process.chdir(cwd);
        const iso = pinned.makeHome();
        try { pinned.publicNpm(iso.home, ['view', `@fuigo/linux-x64@${version}`, 'dist.integrity'], {encoding: 'utf8'}); }
        finally { iso.cleanup(); }
    } finally {
        for (const k of Object.keys(POISON)) delete process.env[k];
        Object.assign(process.env, saved);
        process.chdir(SCRIPTS);
    }
    const [call] = shim.calls();
    assert(call.argv.includes('--registry=https://registry.npmjs.org/'), call.argv.join(' '));
    assert(call.argv.includes('--@fuigo:registry=https://registry.npmjs.org/'), call.argv.join(' '));
    for (const k of Object.keys(POISON)) assert.equal(call.env[k], undefined, `${k} leaked into npm`);
    assert.match(call.env.NPM_CONFIG_GLOBALCONFIG, /no-global-npmrc$/);
    assert.match(call.env.NPM_CONFIG_USERCONFIG, /no-user-npmrc$/);
    assert(!fs.existsSync(call.env.NPM_CONFIG_GLOBALCONFIG) && !fs.existsSync(call.env.NPM_CONFIG_USERCONFIG));
    const strip = d => d.replace(/^\/private/, '');
    assert.equal(strip(call.cwd), strip(call.env.HOME), 'npm must run from its empty HOME');
    assert.notEqual(call.env.HOME, home);
    assert.deepEqual(Object.keys(call.env).sort().filter(k => !['PATH', 'HOME', 'NPM_CONFIG_GLOBALCONFIG',
        'NPM_CONFIG_USERCONFIG', 'PWD', 'OLDPWD', 'SHLVL', '_', 'LC_CTYPE', 'LANG', '__CF_USER_TEXT_ENCODING'].includes(k)), []);
}, {skip: !posixOnly});
const WIN_SRC = {Path: 'C:\\node', SystemRoot: 'C:\\Windows', windir: 'C:\\Windows', ComSpec: 'C:\\Windows\\system32\\cmd.exe',
    PATHEXT: '.COM;.EXE;.CMD', Temp: 'C:\\t', TMP: 'C:\\t', APPDATA: 'C:\\Users\\r\\AppData\\Roaming',
    LOCALAPPDATA: 'C:\\Users\\r\\AppData\\Local', USERPROFILE: 'C:\\Users\\r', HOME: 'C:\\Users\\r',
    ProgramData: 'C:\\PD', GITHUB_TOKEN: 'ghs_x', ...POISON};
const CONFIG_ENV = ['NPM_CONFIG_GLOBALCONFIG', 'NPM_CONFIG_USERCONFIG'];
test('pinnedEnv on win32 passes exactly the system variables, points profile dirs at the private home', () => {
    const env = pinned.pinnedEnv('H', {}, 'win32', WIN_SRC);
    assert.deepEqual(Object.keys(env).sort(), ['APPDATA', 'ComSpec', 'HOME', 'LOCALAPPDATA', 'NPM_CONFIG_GLOBALCONFIG',
        'NPM_CONFIG_USERCONFIG', 'PATH', 'PATHEXT', 'SystemRoot', 'TEMP', 'TMP', 'USERPROFILE', 'windir'].sort());
    assert.equal(env.PATH, 'C:\\node');
    assert.equal(env.SystemRoot, 'C:\\Windows'); assert.equal(env.windir, 'C:\\Windows');
    assert.equal(env.ComSpec, WIN_SRC.ComSpec); assert.equal(env.PATHEXT, WIN_SRC.PATHEXT);
    assert.equal(env.TEMP, 'C:\\t', 'case-insensitive pick of Temp'); assert.equal(env.TMP, 'C:\\t');
    for (const k of ['APPDATA', 'LOCALAPPDATA', 'USERPROFILE', 'HOME']) assert.equal(env[k], 'H', `${k} must be the private home`);
    for (const k of Object.keys(POISON)) assert.equal(env[k], undefined, `${k} leaked`);
    for (const k of ['GITHUB_TOKEN', 'ProgramData']) assert.equal(env[k], undefined, `${k} leaked`);
    assert(CONFIG_ENV.every(k => env[k].startsWith('H')));
    assert.deepEqual(pinned.WIN32_SYSTEM_VARS.sort(),
        ['ComSpec', 'PATHEXT', 'SystemRoot', 'TEMP', 'TMP', 'windir'].sort());
});
test('pinnedEnv on win32 tolerates absent system variables', () => {
    const env = pinned.pinnedEnv('H', {}, 'win32', {Path: 'p'});
    assert.deepEqual(Object.keys(env).sort(), ['APPDATA', 'HOME', 'LOCALAPPDATA', 'NPM_CONFIG_GLOBALCONFIG',
        'NPM_CONFIG_USERCONFIG', 'PATH', 'USERPROFILE']);
});
test('pinnedEnv on posix is PATH, HOME and the two npmrc pins only', () => {
    for (const platform of ['linux', 'darwin']) {
        const env = pinned.pinnedEnv('H', {}, platform, {...WIN_SRC, PATH: '/bin'});
        assert.deepEqual(Object.keys(env).sort(), ['HOME', 'NPM_CONFIG_GLOBALCONFIG', 'NPM_CONFIG_USERCONFIG', 'PATH']);
        assert.equal(env.PATH, '/bin');
    }
});
test('pinnedEnv defaults follow process.platform and process.env at call time', () => {
    const real = Object.getOwnPropertyDescriptor(process, 'platform');
    const saved = process.env.SystemRoot;
    try {
        Object.defineProperty(process, 'platform', {value: 'win32'});
        process.env.SystemRoot = 'C:\\W';
        const env = pinned.pinnedEnv('H');
        assert.equal(env.USERPROFILE, 'H'); assert(env.SystemRoot === 'C:\\W' || env.SYSTEMROOT === 'C:\\W');
    } finally {
        Object.defineProperty(process, 'platform', real);
        if (saved === undefined) delete process.env.SystemRoot; else process.env.SystemRoot = saved;
    }
    assert.equal(pinned.pinnedEnv('H', {}).USERPROFILE, process.platform === 'win32' ? 'H' : undefined);
});
test('pinnedEnv refuses npm configuration in extraEnv and keeps lifecycle variables', () => {
    for (const platform of ['win32', 'linux']) {
        for (const k of ['npm_config_registry', 'NPM_CONFIG_REGISTRY', 'Npm_Config_Userconfig']) {
            assert.throws(() => pinned.pinnedEnv('H', {[k]: 'x'}, platform, {}), /pinned/);
        }
        assert.equal(pinned.pinnedEnv('H', {FUIGO_HOME: 'F'}, platform, {}).FUIGO_HOME, 'F');
    }
});
test('both registries stay pinned on the command line, and the module is the only env source', () => {
    assert.deepEqual(pinned.pinnedFlags(), ['--registry=https://registry.npmjs.org/', '--@fuigo:registry=https://registry.npmjs.org/']);
    const src = fs.readFileSync(path.join(SCRIPTS, 'pinned-npm.js'), 'utf8');
    assert(/pinnedEnv\(home, extraEnv\)/.test(src), 'publicNpm must pass pinnedEnv(home, extraEnv)');
    assert(!/\.\.\.process\.env/.test(src), 'pinned-npm.js must never spread process.env');
});
test('fetchFromPublicRegistry accepts a matching dist.integrity and rejects a different one', () => {
    const fx = makeFixtureTarball('linux-x64');
    const spec = `@fuigo/linux-x64@${version}`;
    const shim = makeShim({[spec]: fx});
    const saved = process.env.PATH;
    try {
        process.env.PATH = `${shim.bin}${path.delimiter}${saved}`;
        const iso = pinned.makeHome();
        try {
            const got = pinned.fetchFromPublicRegistry(iso.home, spec, tmp('dl'));
            assert.equal(got.integrity, fx.integrity);
            const bad = makeShim({[spec]: {...fx, viewIntegrity: 'sha512-AAAA'}});
            process.env.PATH = `${bad.bin}${path.delimiter}${saved}`;
            assert.throws(() => pinned.fetchFromPublicRegistry(iso.home, spec, tmp('dl')), /the registry says sha512-AAAA/);
        } finally { iso.cleanup(); }
    } finally { process.env.PATH = saved; }
}, {skip: !posixOnly});
test('the JavaScript pin matches public_npm in registry-release-inputs.sh', () => {
    const sh = fs.readFileSync(path.join(REPO_ROOT, 'scripts/release/registry-release-inputs.sh'), 'utf8');
    assert(sh.includes(`REGISTRY=${pinned.REGISTRY}`), 'registry differs');
    assert(sh.includes('npm --registry="$REGISTRY" --@fuigo:registry="$REGISTRY"'));
    assert(sh.includes('env -i PATH="$PATH" HOME="$NPM_HOME"'));
    assert(sh.includes('NPM_CONFIG_GLOBALCONFIG="$NPM_HOME/no-global-npmrc"'));
    assert(sh.includes('NPM_CONFIG_USERCONFIG="$NPM_HOME/no-user-npmrc"'));
    assert.deepEqual(pinned.pinnedFlags(), [`--registry=${pinned.REGISTRY}`, `--@fuigo:registry=${pinned.REGISTRY}`]);
});

console.log('verify-published-platform.js (fake registry)');
function runVerifier(platform, fixture, extraArgs = [], extraEnv = {}) {
    const spec = `@fuigo/${platform}@${version}`;
    const shim = makeShim({[spec]: fixture});
    makeFileShim(shim.bin, platform.endsWith('arm64') ? 'Mach-O 64-bit arm64 executable' : 'Mach-O 64-bit x86_64 executable');
    const r = run(process.execPath, [path.join(SCRIPTS, 'verify-published-platform.js'), platform, ...extraArgs],
        {env: {...POISON, PATH: `${shim.bin}${path.delimiter}${process.env.PATH}`, ...extraEnv}});
    return {r, shim};
}
test('downloads through the pinned npm and writes digests that match the tarball and executable', () => {
    const fx = makeFixtureTarball('darwin-x64');
    const out = path.join(tmp('d'), 'verified.json');
    const {r, shim} = runVerifier('darwin-x64', fx, ['--digest-out', out]);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.deepEqual(readJson(out), {platform: 'darwin-x64', name: '@fuigo/darwin-x64', version,
        integrity: fx.integrity, sha256: fx.exeSha256});
    const calls = shim.calls();
    assert(calls.some(c => c.argv.includes('view')) && calls.some(c => c.argv.includes('pack')));
    for (const c of calls) {
        assert(c.argv.includes('--registry=https://registry.npmjs.org/'), c.argv.join(' '));
        assert(c.argv.includes('--@fuigo:registry=https://registry.npmjs.org/'));
        for (const k of Object.keys(POISON)) assert.equal(c.env[k], undefined, `${k} leaked into npm`);
        assert.match(c.env.NPM_CONFIG_USERCONFIG, /no-user-npmrc$/);
    }
}, {skip: !posixOnly});
test('fails when the registry tarball differs from the integrity the registry advertises', () => {
    const fx = makeFixtureTarball('darwin-x64');
    const {r} = runVerifier('darwin-x64', {...fx, viewIntegrity: 'sha512-AAAA'});
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /the registry says sha512-AAAA/);
}, {skip: !posixOnly});
test('source stamp: a tree-stamped binary passes (default), and a full tree id override is compared by its first 12 hex', () => {
    assert.equal(runVerifier('darwin-x64', makeFixtureTarball('darwin-x64')).r.status, 0);
    const fx = makeFixtureTarball('darwin-x64', {stamp: 'aaaaaaaaaaaa'});
    assert.equal(runVerifier('darwin-x64', fx, [], {FUIGO_EXPECTED_RELEASE_COMMIT: 'aaaaaaaaaaaa' + 'b'.repeat(28)}).r.status, 0);
}, {skip: !posixOnly});
test('source stamp: a commit-stamped binary fails, and GITHUB_SHA is not the expected stamp', () => {
    assert.notEqual(TREE12, COMMIT12);
    const fx = makeFixtureTarball('darwin-x64', {stamp: COMMIT12});
    const {r} = runVerifier('darwin-x64', fx, [], {GITHUB_SHA: gitOut('HEAD')});
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /Wrong source stamp/);
}, {skip: !posixOnly});
test('source stamp: fails loudly when git cannot give the tree id', () => {
    const {r} = runVerifier('darwin-x64', makeFixtureTarball('darwin-x64'), [], {GIT_DIR: tmp('nogit')});
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /cannot read the source tree id/);
}, {skip: !posixOnly});
test('fails when the published package.json has no repository', () => {
    const fx = makeFixtureTarball('darwin-x64', {repository: null});
    const {r} = runVerifier('darwin-x64', fx);
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /no "repository" field/);
}, {skip: !posixOnly});
test('fails when the published repository is not the publishing repository', () => {
    const fx = makeFixtureTarball('darwin-x64');
    const {r} = runVerifier('darwin-x64', fx, [], {GITHUB_REPOSITORY: 'someone/fork'});
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /not the publishing repository/);
}, {skip: !posixOnly});

console.log('verify-release-digests.js');
function makeRelease(opts = {}) {
    const release = tmp('release'), verified = tmp('verified');
    const packages = [];
    const sums = [];
    for (const [p, ap] of Object.entries(ASSET_PLATFORM)) {
        const tgzBytes = Buffer.from(`tarball ${p}`), rawBytes = Buffer.from(`binary ${p}`);
        write(path.join(release, `fuigo-${p}-${version}.tgz`), tgzBytes);
        write(path.join(release, `fuigo-${version}-${ap}`), rawBytes);
        const integrity = 'sha512-' + sha('sha512', tgzBytes, 'base64');
        packages.push({name: `@fuigo/${p}`, version, filename: `fuigo-${p}-${version}.tgz`, integrity});
        sums.push([`fuigo-${p}-${version}.tgz`, sha('sha256', tgzBytes, 'hex')], [`fuigo-${version}-${ap}`, sha('sha256', rawBytes, 'hex')]);
        write(path.join(verified, `verified-${p}.json`), JSON.stringify({platform: p, name: `@fuigo/${p}`, version,
            integrity, sha256: sha('sha256', rawBytes, 'hex')}));
    }
    write(path.join(release, 'release-manifest.json'), JSON.stringify({version, packages}));
    write(path.join(release, 'SHA256SUMS'), sums.map(([n, h]) => `${h}  ${n}\n`).join(''));
    return {release, verified};
}
test('accepts release assets equal to what the verifiers executed', () => {
    const {release, verified} = makeRelease();
    assert.deepEqual(verifyDigests(version, verified, release), []);
    const r = run(process.execPath, [path.join(REPO_ROOT, 'scripts/release/verify-release-digests.js'), version, verified, release]);
    assert.equal(r.status, 0, r.stderr);
});
test('rejects a raw binary that differs from the verified executable', () => {
    const {release, verified} = makeRelease();
    fs.appendFileSync(path.join(release, `fuigo-${version}-linux-x86_64`), 'x');
    const e = verifyDigests(version, verified, release).join('\n');
    assert.match(e, /fuigo-.*-linux-x86_64 is sha256/);
    const r = run(process.execPath, [path.join(REPO_ROOT, 'scripts/release/verify-release-digests.js'), version, verified, release]);
    assert.equal(r.status, 1);
});
test('rejects a tarball that differs from the verified integrity', () => {
    const {release, verified} = makeRelease();
    fs.appendFileSync(path.join(release, `fuigo-win32-x64-${version}.tgz`), 'x');
    assert.match(verifyDigests(version, verified, release).join('\n'), /fuigo-win32-x64-.*\.tgz is sha512-/);
});
test('rejects SHA256SUMS and release-manifest.json entries that disagree with the verifier', () => {
    const a = makeRelease();
    const sumsFile = path.join(a.release, 'SHA256SUMS');
    fs.writeFileSync(sumsFile, fs.readFileSync(sumsFile, 'utf8').replace(/^[0-9a-f]{64}( {2}fuigo-[^ ]*-macos-aarch64)$/m, `${'0'.repeat(64)}$1`));
    assert.match(verifyDigests(version, a.verified, a.release).join('\n'), /SHA256SUMS says .* for fuigo-.*-macos-aarch64/);
    const b = makeRelease();
    const mf = path.join(b.release, 'release-manifest.json');
    const m = readJson(mf); m.packages[0].integrity = 'sha512-BBBB'; write(mf, JSON.stringify(m));
    assert.match(verifyDigests(version, b.verified, b.release).join('\n'), /release-manifest\.json says sha512-BBBB/);
});
test('rejects a missing verifier record, a wrong version and an unknown platform', () => {
    const a = makeRelease();
    fs.rmSync(path.join(a.verified, 'verified-linux-arm64.json'));
    assert.match(verifyDigests(version, a.verified, a.release).join('\n'), /no verified digests for linux-arm64/);
    const b = makeRelease();
    assert.match(verifyDigests('9.9.9', b.verified, b.release).join('\n'), /verified version/);
    const c = makeRelease();
    write(path.join(c.verified, 'verified-plan9-x64.json'), JSON.stringify({platform: 'plan9-x64'}));
    assert.match(verifyDigests(version, c.verified, c.release).join('\n'), /unknown platform plan9-x64/);
});
test('the asset platform names equal the ones github-release-assets.sh lays out', () => {
    const sh = fs.readFileSync(path.join(REPO_ROOT, 'scripts/release/github-release-assets.sh'), 'utf8');
    for (const [p, ap] of Object.entries(ASSET_PLATFORM)) assert(sh.includes(`${p}) asset_platform=${ap} ;;`), p);
});

console.log('release workflow');
const wf = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/release.yml'), 'utf8');
const jobs = (() => {
    const body = wf.slice(wf.indexOf('\njobs:\n') + 7);
    const out = {};
    let name = null;
    for (const line of body.split('\n')) {
        const m = /^ {2}([a-z][a-z0-9-]*):\s*$/.exec(line);
        if (m) { name = m[1]; out[name] = ''; } else if (name) out[name] += line + '\n';
    }
    return out;
})();
test('every npm publish asks for provenance', () => {
    const lines = wf.split('\n').filter(l => /npm publish\b/.test(l) && !l.trim().startsWith('#'));
    assert.equal(lines.length, 2, lines.join('\n'));
    for (const l of lines) assert(l.includes('--provenance'), l);
});
// P203: the `sign` job also needs an OIDC token (Azure login for Authenticode signing). It is the only other
// holder, it is bound to the `release` environment, and it can never publish to npm.
test('only the publish and sign jobs hold id-token: write, and the workflow default does not', () => {
    const top = wf.slice(0, wf.indexOf('\njobs:\n'));
    assert(!/id-token/.test(top), 'workflow-level id-token');
    assert(/^ {4}permissions:\n(?: {6}.*\n)*? {6}id-token: write$/m.test(jobs.publish), 'publish job lacks id-token: write');
    assert(/^ {4}permissions:\n(?: {6}.*\n)*? {6}id-token: write$/m.test(jobs.sign), 'sign job lacks id-token: write');
    for (const [n, body] of Object.entries(jobs)) {
        if (n !== 'publish' && n !== 'sign') assert(!/^\s*id-token:\s*write/m.test(body), `${n} has id-token: write`);
    }
});
test('the sign job is bound to the release environment, cannot publish, and signs before publish', () => {
    assert(/^ {4}environment: release$/m.test(jobs.sign), 'sign job is not bound to the release environment');
    assert(!/npm publish\b/.test(jobs.sign), 'sign job runs npm publish');
    assert(!/NODE_AUTH_TOKEN|NPM_TOKEN/.test(jobs.sign), 'sign job references an npm token');
    assert(/^ {4}needs: \[build, sign, security\]$/m.test(jobs.publish), 'publish does not wait for sign');
    assert(/name: unsigned-fuigo-\$\{\{ matrix\.npm_platform \}\}/.test(jobs.sign), 'sign does not consume the unsigned artifact');
    assert(/^ {10}name: fuigo-\$\{\{ matrix\.npm_platform \}\}$/m.test(jobs.sign), 'sign does not upload under the name publish consumes');
    assert(/azure\/login@[0-9a-f]{40}\b/.test(jobs.sign), 'azure/login is not pinned to a commit');
    assert(/artifact-signing-action@[0-9a-f]{40}\b/.test(jobs.sign), 'the signing action is not pinned to a commit');
    // Windows signing has no switch: its steps depend on the platform only.
    for (const m of jobs.sign.matchAll(/^ {8}if: (.*)$/gm)) {
        if (/windows|win32/.test(m[1])) assert(!/MAC_SIGN|mac_sign|dry_run/.test(m[1]), `Windows step is conditional: ${m[1]}`);
    }
});
// A flaky module download may fail the first signing attempt only: the retry has no continue-on-error, and the
// Authenticode gate runs after every signing step, so an unsigned binary can never reach publish.
test('Windows signing retries once and the Authenticode gate follows every attempt', () => {
    const steps = jobs.sign.split(/\n(?= {6}- )/);
    const signing = steps.map((s, i) => [s, i]).filter(([s]) => /artifact-signing-action@/.test(s));
    assert.equal(signing.length, 2, 'expected a first attempt and one retry');
    assert(/continue-on-error: true/.test(signing[0][0]), 'first attempt is not allowed to fail');
    assert(/id: sign_first/.test(signing[0][0]), 'first attempt has no id for the retry to check');
    assert(!/continue-on-error/.test(signing[1][0]), 'the retry may not swallow a failure');
    assert(/steps\.sign_first\.outcome == 'failure'/.test(signing[1][0]), 'the retry does not run on a failed first attempt');
    const gate = steps.findIndex(s => /name: Gate - Authenticode Valid and Ferrox Labs signer/.test(s));
    assert(gate > signing[1][1], 'the Authenticode gate does not follow the retry');
    assert(!/continue-on-error/.test(steps[gate]), 'the Authenticode gate may not swallow a failure');
});
test('the publish job starts with a guard that refuses a real publish off a tag or unsigned', () => {
    const steps = jobs.publish.split(/\n(?= {6}- )/);
    const first = steps.find(x => /^ {6}- /.test(x));
    assert(/name: Refuse a real publish/.test(first), 'first publish step is not the release guard');
    assert(/REF_TYPE: \$\{\{ github\.ref_type \}\}/.test(first) && /MAC_SIGN:/.test(first) && /DRY_RUN:/.test(first), 'guard lacks inputs');
    assert(/exit 1/.test(first) && /\$REF_TYPE" = tag/.test(first) && /\$MAC_SIGN" = true/.test(first), 'guard does not require a tag and MAC_SIGN');
    assert(!/uses: actions\/checkout/.test(first), 'guard must come before checkout');
});
test('verify-published records digests and github-release compares them with the assets', () => {
    assert(/verify-published-platform\.js[^\n]*\\\n\s*--digest-out /.test(jobs['verify-published']));
    assert(/name: verified-\$\{\{ matrix\.platform \}\}/.test(jobs['verify-published']));
    const rel = jobs['github-release'];
    assert(/pattern: verified-\*/.test(rel));
    const layout = rel.indexOf('registry-release-inputs.sh'), cmp = rel.indexOf('verify-release-digests.js'),
        create = rel.indexOf('name: Create or complete the release');
    assert(layout > 0 && layout < cmp && cmp < create, 'compare must run after layout and before the release is created');
});

// audit S8-F6: every action is pinned to a full commit SHA, and a real release (tag push or dry_run == false)
// never restores a build cache.
test('every uses: in release.yml is pinned to a 40-hex commit SHA', () => {
    const uses = [...wf.matchAll(/^\s*(?:- )?uses: (\S+)/gm)].map(m => m[1]);
    assert(uses.length > 10, `found only ${uses.length} uses: lines`);
    for (const u of uses) assert(/@[0-9a-f]{40}$/.test(u), `action is not pinned to a commit SHA: ${u}`);
});
// Reviewed table of action -> commit SHA (each resolved as a commit, not a tag object, through the GitHub API).
// A pin that is 40 hex but not in this table (an annotated tag object, a typo) fails. Update it on review.
const REVIEWED_ACTION_COMMITS = {
    'actions/checkout': ['11d5960a326750d5838078e36cf38b85af677262'],
    'actions/download-artifact': ['d3f86a106a0bac45b974a628896c90dbdf5c8093'],
    'actions/setup-node': ['49933ea5288caeca8642d1e84afbd3f7d6820020'],
    'actions/upload-artifact': ['ea165f8d65b6e75b540449e92b4886f43607fa02'],
    'azure/artifact-signing-action': ['c7ab2a863ab5f9a846ddb8265964877ef296ee82'],
    'azure/login': ['f5d393ae46f8fde4be8b75f32e3fc50e654ad0ca'],
    'dtolnay/rust-toolchain': ['b725eda525362e7cf34af9a7243cac1e3f01a7ec'],
    'Swatinem/rust-cache': ['d1527c8f67ef9af357290475d4af4b0fab8f12e0'],
};
function unreviewedPins(text) {
    const bad = [];
    for (const m of text.matchAll(/^\s*(?:- )?uses: ([^@\s]+)@([0-9a-f]{40})\b/gm)) {
        const ok = REVIEWED_ACTION_COMMITS[m[1]];
        if (!ok || !ok.includes(m[2])) bad.push(`${m[1]}@${m[2]}`);
    }
    return bad;
}
test('every pinned action matches the reviewed action-to-commit table', () => {
    assert.deepEqual(unreviewedPins(wf), []);
});
test('the reviewed-pin check rejects the annotated tag object that once stood for rust-cache', () => {
    const old = 'Swatinem/rust-cache@2201cc584a476d1b508be977bbe4b7d1c7a52e9c';
    assert.deepEqual(unreviewedPins(`      - uses: ${old} # v2.9.3\n`), [old]);
});
test('the build job restores no target cache on a tag push or a real dispatch', () => {
    const steps = jobs.build.split(/\n(?= {6}- )/).filter(st => /Swatinem\/rust-cache@/.test(st));
    assert.equal(steps.length, 1, 'expected exactly one cache step in the build job');
    const cond = /^ {8}if: (.*)$/m.exec(steps[0]);
    assert(cond, 'the cache step is unconditional');
    assert.equal(cond[1], "github.event_name == 'workflow_dispatch' && inputs.dry_run",
        `cache condition does not exclude real releases: ${cond[1]}`);
});

// audit S8-F7: the published packages' registry signatures and provenance attestations are checked after publish,
// on real releases only, without touching what or how anything is published.
test('verify-published runs npm audit signatures on the installed packages and only on a real release', () => {
    const job = jobs['verify-published'];
    assert(/^ {4}if: github\.event_name == 'push' \|\| inputs\.dry_run == false$/m.test(job), 'verify-published runs on a dry run');
    const steps = job.split(/\n(?= {6}- )/).filter(st => /^\s+(?:if )?npm audit signatures(?:\s|$)/m.test(st));
    assert.equal(steps.length, 1, 'expected exactly one npm audit signatures step in verify-published');
    assert(!/^ {8}if:/m.test(steps[0]) || !/dry_run/.test(steps[0]), 'the step carries its own dry-run condition');
    assert(/npm install[^\n]*--ignore-scripts[^\n]*fuigo@/.test(steps[0]), 'it must install the just-published meta package without running scripts');
    assert(!/npm publish|npm dist-tag/.test(steps[0]), 'the audit step must not publish or tag');
    // audit review L1: one check covers the published packages; the other platforms (unrehearsed on Windows) skip it.
    assert(/^ {8}if: matrix\.platform == 'linux-x64'\s*$/m.test(steps[0]), 'the audit step must run on the linux-x64 entry only');
    for (const [n, body] of Object.entries(jobs)) {
        if (n !== 'verify-published') assert(!/^\s+(?:if )?npm audit signatures(?:\s|$)/m.test(body), `${n} runs npm audit signatures`);
    }
});

// audit S8-F5: the runbook must describe the pipeline that exists.
test('RELEASE.md does not contradict the code on SHA256SUMS, signing or the update CDN', () => {
    const doc = fs.readFileSync(path.join(REPO_ROOT, 'RELEASE.md'), 'utf8');
    const updater = fs.readFileSync(path.join(REPO_ROOT, 'crates/codegen/fuigo-update/src/auto_update.rs'), 'utf8');
    if (/fn verify_gh_asset\b/.test(updater)) {
        assert(!/does not check SHA256SUMS/i.test(doc), 'RELEASE.md says the installer does not check SHA256SUMS');
    }
    if (/Developer ID/.test(wf) && /artifact-signing-action@/.test(wf)) {
        assert(!/only the linker's ad-hoc signature/i.test(doc), 'RELEASE.md says raw binaries are only ad-hoc signed');
        assert(!/linker already applies an ad-hoc signature/i.test(doc), 'RELEASE.md describes ad-hoc signing as the release posture');
    }
    assert(!/update CDN/i.test(doc), 'RELEASE.md refers to an update CDN that does not exist');
    assert(!/the build job's binary/i.test(doc), 'RELEASE.md says release assets come from the build job');
});

for (const d of tmpDirs) fs.rmSync(d, {recursive: true, force: true});
console.log(`\n${passed} passed, ${failed} failed, ${skipped} skipped`);
process.exit(failed ? 1 : 0);
