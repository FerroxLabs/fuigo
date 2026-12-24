#!/usr/bin/env node
// Tests for npm provenance readiness and the pinned post-publish verifier (packet P126).
//
//   node scripts/test-release-provenance.js
//
// Needs node, tar and npm (for `npm pack` of local directories), plus bash and jq for the
// workflow shell checks on Unix. Nothing is published and
// the network is never touched: the registry is a fake `npm` shim placed first on PATH, and
// the release workflow is checked as text.

const fs = require('fs');
const os = require('os');
const path = require('path');
const zlib = require('zlib');
const crypto = require('crypto');
const {execFileSync, spawnSync} = require('child_process');
const assert = require('assert/strict');
const {runInNewContext} = require('vm');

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
function makeFixtureTarball(platform, {repository, shell, stamp = TREE12, cpu} = {}) {
    const dir = tmp('pkg');
    const [os_, arch] = platform.split('-');
    const m = {name: `@fuigo/${platform}`, version, os: [os_], cpu: [cpu || arch]};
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
test('packedRecord reads npm 10 and npm 12 pack output and rejects anything else', () => {
    const rec = {name: 'fuigo', filename: 'fuigo-1.0.0.tgz'};
    assert.deepEqual(pinned.packedRecord(JSON.stringify([rec])), rec);
    assert.deepEqual(pinned.packedRecord(JSON.stringify({fuigo: rec})), rec);
    for (const bad of [[], [rec, rec], {a: rec, b: rec}, {error: {code: 'E404'}}, null, 'x']) {
        assert.throws(() => pinned.packedRecord(JSON.stringify(bad)), /unexpected npm pack --json output/);
    }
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

test('--no-meta-install runs the binary and writes the digests, but installs no meta package', () => {
    const out = path.join(tmp('d'), 'verified.json');
    const {r, shim} = runVerifier('linux-x64', makeFixtureTarball('linux-x64'), ['--no-meta-install', '--digest-out', out]);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.equal(readJson(out).platform, 'linux-x64');
    assert(!shim.calls().some(c => c.argv.includes('install')), 'no meta-package install before the meta package is published');
}, {skip: !posixOnly});
// --no-exec: the publish job checks a platform package an earlier run published before the meta package pins it.
// The fixture executable exits 7 if run, so a pass proves the binary was searched, not executed.
const notRunnable = stamp => `#!/bin/sh\nexit 7\n# fuigo ${version} (${stamp})\n`;
test('--no-exec accepts a published package carrying this source stamp without running it or installing anything', () => {
    const {r, shim} = runVerifier('win32-arm64', makeFixtureTarball('win32-arm64', {shell: notRunnable(TREE12)}), ['--no-exec']);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.match(r.stdout, /stamp found, not executed/);
    assert(!shim.calls().some(c => c.argv.includes('install')), 'no meta-package install in --no-exec');
    const {r: linux, shim: linuxShim} = runVerifier('linux-x64', makeFixtureTarball('linux-x64', {shell: notRunnable(TREE12)}), ['--no-exec']);
    assert.equal(linux.status, 0, linux.stdout + linux.stderr);
    assert(!linuxShim.calls().some(c => c.argv.includes('install')), 'no meta-package install in --no-exec');
}, {skip: !posixOnly});
test('--no-exec rejects another source stamp, another version, a wrong cpu and a wrong architecture', () => {
    const wrongStamp = runVerifier('linux-arm64', makeFixtureTarball('linux-arm64', {shell: notRunnable('aaaaaaaaaaaa')}), ['--no-exec']).r;
    assert.notEqual(wrongStamp.status, 0);
    assert.match(wrongStamp.stderr, /Wrong source stamp/);
    const wrongVersion = runVerifier('linux-arm64', makeFixtureTarball('linux-arm64',
        {shell: `#!/bin/sh\nexit 7\n# fuigo 0.0.1 (${TREE12})\n`}), ['--no-exec']).r;
    assert.notEqual(wrongVersion.status, 0);
    assert.match(wrongVersion.stderr, /Wrong source stamp/);
    const wrongCpu = runVerifier('linux-arm64', makeFixtureTarball('linux-arm64', {shell: notRunnable(TREE12), cpu: 'x64'}), ['--no-exec']).r;
    assert.notEqual(wrongCpu.status, 0);
    assert.match(wrongCpu.stderr, /x64/);
    const spec = `@fuigo/linux-arm64@${version}`;
    const shim = makeShim({[spec]: makeFixtureTarball('linux-arm64', {shell: notRunnable(TREE12)})});
    makeFileShim(shim.bin, 'ELF 64-bit LSB pie executable, x86-64');
    const wrongArch = run(process.execPath, [path.join(SCRIPTS, 'verify-published-platform.js'), 'linux-arm64', '--no-exec'],
        {env: {PATH: `${shim.bin}${path.delimiter}${process.env.PATH}`}});
    assert.notEqual(wrongArch.status, 0);
    assert.match(wrongArch.stderr, /x86-64/);
    assert.notEqual(runVerifier('linux-x64', makeFixtureTarball('linux-x64'), ['--no-exec', '--digest-out', path.join(tmp('d'), 'v.json')]).r.status, 0,
        '--no-exec must not write digests that claim native execution');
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
const stepsOf = job => jobs[job].split(/\n(?= {6}- )/).slice(1);
const stepNamed = (job, name) => stepsOf(job).find(step => step.split('\n')[0] === `      - name: ${name}`);
const dependencies = job => /^ {4}needs: (.+)$/m.exec(jobs[job])?.[1].replace(/[\[\]]/g, '').split(/,\s*/) ?? [];

function conditionOf(body, indent) {
    const raw = new RegExp(`^ {${indent}}if: (>-?\\n(?: {${indent + 2},}\\S[^\\n]*\\n)+|[^\\n]+)`, 'm').exec(body)?.[1] ?? 'true';
    return raw.replace(/^>-?\n|^\$\{\{|\}\}$/g, '').trim();
}

function conditionRuns(condition, context, success) {
    // Without a status function, Actions requires success across all ancestors or earlier steps.
    const explicitStatus = /\b(?:success|failure|cancelled|always)\(\)/.test(condition);
    return (explicitStatus || success) && runInNewContext(condition, {...context, success: () => success});
}

test('release jobs and publication steps follow the event and dependency results', () => {
    const push = {event_name: 'push', ref_type: 'tag'};
    const dispatch = {...push, event_name: 'workflow_dispatch'};
    const fullBuild = {dry_run: false, from_trial_run: ''};
    const reuseTrial = {...fullBuild, from_trial_run: '42'};
    const releases = ['sign', 'publish', 'verify-published', 'publish-meta', 'verify-meta', 'github-release'];
    const remoteVars = {
        FUIGO_REMOTE_PAGE_ORIGIN: 'https://page.example.invalid',
        FUIGO_REMOTE_PAGES_PROJECT: 'remote',
        FUIGO_REMOTE_PAGES_ACCOUNT: 'fixture',
    };
    const unsetRemoteVars = Object.fromEntries(Object.keys(remoteVars).map(key => [key, '']));
    const promotionGuard = 'Require an unpublished version for trial promotion';
    const publishSteps = ['Publish platform packages', 'Wait until every platform package resolves'];
    const publication = [promotionGuard, ...publishSteps, 'Dry run summary'].map(name => {
        const step = stepNamed('publish', name);
        assert(step, `missing publication step: ${name}`);
        return [name, conditionOf(step, 8)];
    });
    const scenarios = [
        ['normal tag push', push, {}, 'build', releases, publishSteps],
        ['full-build dispatch', dispatch, fullBuild, 'build', releases, publishSteps],
        ['dry run', dispatch, {...fullBuild, dry_run: true}, 'build', releases.slice(0, 2), ['Dry run summary']],
        ['dry run with a trial ID', dispatch, {...reuseTrial, dry_run: true}, 'build', releases.slice(0, 2), ['Dry run summary']],
        ['from_trial_run publish', dispatch, reuseTrial, 'reuse', releases, [promotionGuard, ...publishSteps]],
    ];
    for (const [label, github, inputs, source, downstream, expectedSteps] of scenarios) {
        const expected = ['build', 'reuse', 'security', ...releases].filter(job =>
            [source, 'security', ...downstream].includes(job));
        check(label, null, null, expected, expectedSteps);
        const withRemote = downstream.includes('github-release') ? [...expected, 'remote-page'] : expected;
        check(`${label}: Remote configured`, null, null, withRemote, expectedSteps, remoteVars);
        check(`${label}: failed GitHub Release`, 'github-release', 'failure', expected, expectedSteps, remoteVars);
        for (const job of [source, 'security', ...downstream.slice(0, -1)]) {
            const remaining = job === source ? [source, 'security']
                : job === 'security' ? [source, 'security', 'sign'] : expected.slice(0, expected.indexOf(job) + 1);
            for (const outcome of ['failure', 'skipped', 'cancelled']) {
                check(`${label}: ${job} ${outcome}`, job, outcome, remaining.filter(j => j !== job || outcome !== 'skipped'));
            }
        }

        const healthy = Object.fromEntries(Object.keys(jobs).map(job => [job, {result: expected.includes(job) ? 'success' : 'skipped'}]));
        for (const job of downstream) {
            const needs = Object.fromEntries(dependencies(job).map(dep => [dep, healthy[dep]]));
            assert.equal(conditionRuns(conditionOf(jobs[job], 4), {github, inputs, needs, cancelled: () => true}, false),
                false, `${label}: ${job} starts after workflow cancellation`);
        }

        function check(description, broken, outcome, expectedJobs, expectedPublication, vars = unsetRemoteVars) {
            const results = new Map();
            const context = job => ({
                github, inputs, vars, cancelled: () => false,
                needs: Object.fromEntries(dependencies(job).map(dep => [dep, {result: result(dep)}])),
            });
            const success = job => dependencies(job).every(dep => result(dep) === 'success' && success(dep));
            function result(job) {
                if (!results.has(job)) {
                    const runs = conditionRuns(conditionOf(jobs[job], 4), context(job), success(job));
                    results.set(job, runs ? (job === broken ? outcome : 'success') : 'skipped');
                }
                return results.get(job);
            }
            assert.deepEqual(Object.keys(jobs).filter(job => result(job) !== 'skipped').sort(), [...expectedJobs].sort(), description);
            if (expectedPublication) {
                const activeSteps = success => publication.filter(([, condition]) =>
                    conditionRuns(condition, context('publish'), success)).map(([name]) => name);
                assert.deepEqual(activeSteps(true), expectedPublication, `${description}: publication steps`);
                assert.deepEqual(activeSteps(false), [], `${description}: publication after a failed step`);
            }
        }
    }
});
test('a full-build recovery checks every already-published platform package before the meta package can publish', () => {
    const step = stepNamed('publish', 'Publish platform packages');
    const skip = step.slice(step.indexOf('already published'), step.indexOf('continue', step.indexOf('already published')));
    assert.match(skip, /node fuigo\/scripts\/verify-published-platform\.js "\$p" --no-exec \|\| \{[^}]*exit 1/,
        'the skip branch must verify the existing package and fail the step');
    assert.match(step, /working-directory: crates\/codegen\/fuigo-pager\/npm\n/);
    assert.equal(stepNamed('publish', 'Publish meta package'), undefined, 'the meta package publishes in its own job');
    assert.deepEqual(dependencies('publish-meta'), ['reuse', 'publish', 'verify-published'],
        'the meta package waits for every platform package to execute natively');
    assert.deepEqual(dependencies('verify-meta'), ['publish-meta']);
    assert.match(jobs['verify-published'], /verify-published-platform\.js '\$\{\{ matrix\.platform \}\}' --no-meta-install /);
    assert.doesNotMatch(jobs['verify-published'], /npm view "fuigo@|for name in "fuigo"/, 'verify-published cannot wait for the meta package');
    assert.deepEqual(dependencies('github-release'), ['publish', 'verify-published', 'verify-meta']);
    assert.match(jobs.publish, /^ {6}meta_integrity: \$\{\{ steps\.archives\.outputs\.meta_integrity \}\}$/m);
    assert.match(stepNamed('publish-meta', 'Publish meta package'), /^ {10}META_INTEGRITY: \$\{\{ needs\.publish\.outputs\.meta_integrity \}\}$/m);
});
// Stand-ins for the registry: `npm view` answers from the environment and `npm publish` must never run.
const registryShim = `npm() { case "$*" in
  "view fuigo@"*" optionalDependencies --json") printf '%s\\n' "$PINS" ;;
  "view "*" dist.integrity") printf '%s\\n' "$INTEGRITY" ;;
  "view "*" version") echo "$VERSION" ;;
  publish*) echo "PUBLISHED $*"; return 9 ;;
  *) echo "unexpected npm $*" >&2; return 99 ;;
esac; }
`;
// A PATH `npm` for reads through pinned-npm.js (which passes only PATH on): it logs its argv, fails the
// first <empty-left> calls with no answer, then prints <answer>.
function pinnedNpmShim(answer, emptyLeft = 0) {
    const dir = tmp('pinned-shim');
    write(path.join(dir, 'answer'), answer);
    write(path.join(dir, 'empty-left'), String(emptyLeft));
    write(path.join(dir, 'npm'), `#!/bin/sh
echo "$*" >> '${dir}/calls'
n=$(cat '${dir}/empty-left')
if [ "$n" -gt 0 ]; then echo $((n - 1)) > '${dir}/empty-left'; exit 1; fi
cat '${dir}/answer'
`, 0o755);
    const calls = () => (fs.existsSync(path.join(dir, 'calls')) ? fs.readFileSync(path.join(dir, 'calls'), 'utf8').trim().split('\n') : []);
    return {PATH: `${dir}${path.delimiter}${process.env.PATH}`, calls};
}
const noSleep = 'sleep() { echo "slept $1" >&2; }\n';
test('each platform package this run published must be served as the tarball it packed', () => {
    const temp = tmp('wait-integrity');
    write(path.join(temp, 'fuigo-release-packages', 'release-manifest.json'), JSON.stringify({version, packages:
        PLATFORMS.map(p => ({name: `@fuigo/${p}`, version, integrity: `sha512-${p}`}))}));
    write(path.join(temp, 'published-platform-packages'), '@fuigo/linux-x64\n');
    let shim;
    const wait = (integrity, emptyLeft = 0) => {
        shim = pinnedNpmShim(integrity, emptyLeft);
        return runWorkflowStep('publish', 'Wait until every platform package resolves', {prelude: registryShim + noSleep, cwd: REPO_ROOT,
            env: {VERSION: version, PROMOTING_TRIAL: 'false', RUNNER_TEMP: temp, PATH: shim.PATH}});
    };
    const ok = wait('sha512-linux-x64');
    assert.equal(ok.status, 0, ok.stderr + ok.stdout);
    assert.deepEqual(shim.calls(), [`--registry=https://registry.npmjs.org/ --@fuigo:registry=https://registry.npmjs.org/ view @fuigo/linux-x64@${version} dist.integrity`],
        'the integrity is read once, through the pinned public npm');
    // A registry with no answer yet is retried with backoff.
    const slow = wait('sha512-linux-x64', 2);
    assert.equal(slow.status, 0, slow.stderr + slow.stdout);
    assert.equal(shim.calls().length, 3);
    assert.match(slow.stderr, /slept 20\n(?:.*\n)*slept 40/);
    const silent = wait('', 99);
    assert.equal(silent.status, 1);
    assert.equal(shim.calls().length, 6, 'bounded retries');
    // A different answer fails at once.
    const wrongBytes = wait('sha512-other');
    assert.equal(wrongBytes.status, 1);
    assert.equal(shim.calls().length, 1);
    assert.match(wrongBytes.stdout, /::error::the registry serves @fuigo\/linux-x64@\S+ as sha512-other, this run published sha512-linux-x64/);
    // A package an earlier run published is checked by verify-published-platform.js instead.
    fs.rmSync(path.join(temp, 'published-platform-packages'));
    assert.equal(wait('sha512-other').status, 0);
    assert.match(stepNamed('publish', 'Publish platform packages'), /echo "\$name" >> "\$RUNNER_TEMP\/published-platform-packages"/);
}, {skip: !posixOnly});
test('publish-meta publishes the packed tarball, and accepts an existing meta package only when it pins the six at this version', () => {
    const work = tmp('publish-meta');
    const tgz = path.join(work, 'npm-packages', `fuigo-${version}.tgz`);
    write(tgz, 'meta tarball');
    const integrity = 'sha512-' + sha('sha512', fs.readFileSync(tgz), 'base64');
    const pinsAt = (v, drop) => JSON.stringify(Object.fromEntries(PLATFORMS.filter(p => p !== drop).map(p => [`@fuigo/${p}`, v])));
    const meta = (env, published = true, registryIntegrity = integrity) => runWorkflowStep('publish-meta', 'Publish meta package', {
        prelude: registryShim + noSleep + (published ? '' : 'npm() { [ "$1" = publish ] && { echo "PUBLISHED $*"; return 0; }; return 1; }\n'),
        cwd: path.join(NPM_ROOT, 'fuigo'),
        env: {VERSION: version, PROMOTING_TRIAL: 'false', GITHUB_WORKSPACE: work, META_INTEGRITY: integrity,
            PATH: pinnedNpmShim(registryIntegrity).PATH, ...env}});
    const fresh = meta({}, false);
    assert.equal(fresh.status, 0, fresh.stderr + fresh.stdout);
    assert.match(fresh.stdout, new RegExp(`PUBLISHED publish ${tgz.replace(/[.]/g, '\\.')} --access public --provenance`));
    const swapped = meta({META_INTEGRITY: 'sha512-other'}, false);
    assert.equal(swapped.status, 1);
    assert.doesNotMatch(swapped.stdout, /PUBLISHED/);
    for (const pins of [pinsAt(version), `[${pinsAt(version)}]`]) { // npm 10 and npm 12 output
        const same = meta({PINS: pins});
        assert.equal(same.status, 0, same.stderr + same.stdout);
        assert.doesNotMatch(same.stdout, /PUBLISHED/);
        // The right pins on other bytes (other dependencies, scripts or files) are refused.
        const other = meta({PINS: pins}, true, 'sha512-other');
        assert.equal(other.status, 1);
        assert.match(other.stdout, /::error::the published fuigo@\S+ is sha512-other, this run packed sha512-/);
    }
    const old = JSON.parse(pinsAt(version));
    old['@fuigo/win32-arm64'] = '0.0.1';
    for (const pins of [JSON.stringify(old), `[${JSON.stringify(old)}]`, pinsAt(version, 'win32-x64'), '',
        JSON.stringify({...JSON.parse(pinsAt(version)), other: version}), `[${pinsAt(version)},${pinsAt(version)}]`]) {
        const r = meta({PINS: pins});
        assert.equal(r.status, 1, `accepted ${pins}`);
        assert.match(r.stderr, /::error::the published fuigo@\S+ pins/);
        assert.doesNotMatch(r.stdout, /PUBLISHED/);
    }
}, {skip: !posixOnly});
// A `gh` stand-in: `release list` prints RELEASES (newest created first) and logs its argv.
const ghShim = `gh() { echo "gh $*" >> "$GH_LOG"; case "$1 $2" in
  "release list") case "$*" in *"--limit 1 "*) printf '%s\n' "$RELEASES" | head -n 1 ;; *) printf '%s\n' "$RELEASES" ;; esac ;;
  "api repos/"*) cat "$RELEASE_JSON" ;;
  "release download") cp "$D/$7" "$9" ;;
  *) echo "unexpected gh $*" >&2; return 99 ;;
esac; }
`;
test('the release read-back takes the highest version like the updater, not the newest created', () => {
    const temp = tmp('read-back');
    const D = path.join(temp, 'gh-release');
    const asset = `fuigo-${version}-linux-x86_64`;
    write(path.join(D, asset), 'binary');
    write(path.join(D, 'SHA256SUMS'), `${sha('sha256', 'binary')}  ${asset}\n`);
    write(path.join(temp, 'served-release.json'), JSON.stringify({draft: false, assets: fs.readdirSync(D).map(name =>
        ({name, state: 'uploaded', digest: `sha256:${sha('sha256', fs.readFileSync(path.join(D, name)))}`}))}));
    const readBack = releases => runWorkflowStep('github-release', 'Verify the release as the gh-release installer sees it', {
        prelude: ghShim + `D=${JSON.stringify(D)}\n`,
        env: {VERSION: version, REPO: 'example/fuigo', RUNNER_TEMP: temp, GITHUB_OUTPUT: path.join(temp, 'out'), GITHUB_WORKSPACE: REPO_ROOT,
            GH_LOG: path.join(temp, 'gh.log'), RELEASE_JSON: path.join(temp, 'served-release.json'), RELEASES: releases.join('\n')}});
    // A rerun after an older line was backfilled: the backfill is the newest created release.
    const backfilled = readBack(['v0.0.1', `v${version}`]);
    assert.equal(backfilled.status, 0, backfilled.stderr + backfilled.stdout);
    assert.match(backfilled.stdout, new RegExp(`installers select: v${version.replace(/\./g, '\\.')}`));
    assert.match(fs.readFileSync(path.join(temp, 'gh.log'), 'utf8'), /release list .*--limit 1000 /);
    const older = readBack([`v${version}`, 'v999.0.0']);
    assert.equal(older.status, 0, older.stderr + older.stdout);
    assert.match(older.stdout, /::warning::v\S+ is not the highest release \(v999\.0\.0 is\)/);
    const rc = readBack([`v${version}`, `v${version}-rc.2`]);
    assert.match(rc.stdout, new RegExp(`installers select: v${version.replace(/\./g, '\\.')}\n`), 'an -rc ranks below its release');
}, {skip: !posixOnly});
test('a rerun of an older tag does not redeploy the Remote page', () => {
    const cwd = tmp('remote-deploy');
    write(path.join(cwd, 'web/remote/deploy/node_modules/.bin/wrangler'), '#!/bin/sh\necho DEPLOYED\nexit 42\n', 0o755);
    const deploy = (tag, releases) => runWorkflowStep('remote-page', 'Deploy Remote page to Cloudflare Pages', {cwd, prelude: ghShim,
        env: {TAG: tag, REPO: 'example/fuigo', RUNNER_TEMP: cwd, GH_LOG: path.join(cwd, 'gh.log'), RELEASES: releases.join('\n'), GITHUB_WORKSPACE: REPO_ROOT,
            PAGES_PROJECT: 'p', FUIGO_REMOTE_PAGE_ORIGIN: 'https://page.example.invalid'}});
    const older = deploy('v1.0.52', ['v1.0.52', 'v1.0.54']);
    assert.equal(older.status, 0, older.stderr + older.stdout);
    assert.doesNotMatch(older.stdout, /DEPLOYED/);
    assert.match(older.stdout, /::notice::v1\.0\.52 is not the highest release \(v1\.0\.54 is\)/);
    const highest = deploy('v1.0.54', ['v1.0.52', 'v1.0.54']);
    assert.match(highest.stdout, /DEPLOYED/, 'the highest release deploys');
    assert.match(deploy('v1.0.54', ['v1.0.54-rc.2', 'v1.0.54']).stdout, /DEPLOYED/, 'an -rc ranks below its release');
    assert.doesNotMatch(deploy('v1.0.54-rc.2', ['v1.0.54', 'v1.0.54-rc.2']).stdout, /DEPLOYED/);
}, {skip: !posixOnly});
test('release ordering follows semver precedence, as the updater does', () => {
    const { highest } = require(path.join(REPO_ROOT, 'scripts/release/highest-release.js'));
    const order = ['v1.0.0-alpha', 'v1.0.0-alpha.1', 'v1.0.0-alpha.beta', 'v1.0.0-beta', 'v1.0.0-beta.2', 'v1.0.0-beta.11',
        'v1.0.0-rc.1', 'v1.0.0', 'v1.0.9', 'v1.0.10', 'v1.2.0', 'v10.0.0'];
    for (let i = 1; i < order.length; i++) {
        assert.equal(highest([order[i], order[i - 1]]), order[i], `${order[i]} > ${order[i - 1]}`);
        assert.equal(highest([order[i - 1], order[i]]), order[i]);
    }
    assert.equal(highest(['latest', 'v1.0.53', 'v1.0.53-rc.9', '']), 'v1.0.53');
    assert.equal(highest(['nightly']), '');
});
test('Remote Page build and deployment require the dedicated credential', () => {
    const guard = stepNamed('remote-page', 'Check page deploy credential');
    assert.match(guard, /secrets\.FUIGO_REMOTE_PAGES_TOKEN/);
    assert.match(guard, /if \[ -n "\$CLOUDFLARE_API_TOKEN" \]; then/);
    for (const step of stepsOf('remote-page').slice(1)) {
        const condition = conditionOf(step, 8);
        assert.equal(conditionRuns(condition, {steps: {credential: {outputs: {}}}}, true), false);
        assert.equal(conditionRuns(condition, {steps: {credential: {outputs: {enabled: 'true'}}}}, true), true);
    }
});
test('Remote Page installs its deploy tool from a committed lockfile before the deploy step and checks what is served', () => {
    const steps = stepsOf('remote-page');
    const at = text => steps.findIndex(step => step.includes(text));
    const install = at('npm ci'), deploy = at('pages deploy');
    assert(install > 0 && deploy > install, 'npm ci must run before the deploy step');
    assert(!steps[install].includes('CLOUDFLARE_API_TOKEN'), 'the install step must not hold the deploy credential');
    assert(steps[deploy].includes('CLOUDFLARE_API_TOKEN'));
    assert(!/npx|wrangler@/.test(jobs['remote-page']), 'the deploy tool must come from the lockfile only');
    const lock = readJson(path.join(REPO_ROOT, 'web/remote/deploy/package-lock.json'));
    assert.match(lock.packages['node_modules/wrangler'].integrity, /^sha512-/);
    assert.equal(readJson(path.join(REPO_ROOT, 'web/remote/deploy/package.json')).dependencies.wrangler, lock.packages['node_modules/wrangler'].version);
    assert(/content-security-policy/i.test(steps[deploy]) && /\$policy/.test(steps[deploy]), 'the full policy line is compared');
    assert(/find \. -type f/.test(steps[deploy]) && /cmp served "\$site\/\$file"/.test(steps[deploy]), 'every published file is compared');
    assert(/for attempt in 1 2 3 4 5 6/.test(steps[deploy]) && /sleep 12/.test(steps[deploy]), 'the live check is tried up to six times');
    assert(/for path in \/ \/app\.js \/sw\.js/.test(steps[deploy]), 'policy and cache headers are checked on the page, a script and the worker');
    assert(/cache-control/i.test(steps[deploy]) && /grep -qvx 'no-cache'/.test(steps[deploy]), 'every cache-control value must be the one we set');
});
test('every npm publish asks for provenance', () => {
    const lines = wf.split('\n').filter(l => /npm publish\b/.test(l) && !l.trim().startsWith('#'));
    assert.equal(lines.length, 2, lines.join('\n'));
    for (const l of lines) assert(l.includes('--provenance'), l);
});
// W-DIST-06: npm trusted publishing (OIDC). No npm secret anywhere; npm itself must be new enough to exchange the token.
test('release.yml names no npm token', () => {
    assert(!/NPM_TOKEN|NODE_AUTH_TOKEN/.test(wf), 'release.yml still references an npm token');
});
test('publish and publish-meta pin npm >= 11.5.1 before their first npm publish', () => {
    for (const job of ['publish', 'publish-meta']) {
        const m = /npm install -g npm@(\d+)\.(\d+)\.(\d+)/.exec(jobs[job]);
        assert(m, `${job} does not pin npm`);
        const v = m.slice(1).map(Number), min = [11, 5, 1];
        assert(v[0] !== min[0] ? v[0] > min[0] : v[1] !== min[1] ? v[1] > min[1] : v[2] >= min[2], `${job}: npm@${v.join('.')} is below 11.5.1`);
        const publish = jobs[job].search(/^(?!\s*#).*\bnpm publish\b/m); // any non-comment line: the platform loop publishes mid-line
        assert(publish !== -1 && m.index < publish, `${job}: npm is pinned after the first publish`);
    }
});
// P203: the `sign` job also needs an OIDC token (Azure login for Authenticode signing). It is the only other
// holder, it is bound to the `release` environment, and it can never publish to npm.
test('only the publish, publish-meta and sign jobs hold id-token: write, and the workflow default does not', () => {
    const top = wf.slice(0, wf.indexOf('\njobs:\n'));
    assert(!/id-token/.test(top), 'workflow-level id-token');
    assert(/^ {4}permissions:\n(?: {6}.*\n)*? {6}id-token: write$/m.test(jobs.publish), 'publish job lacks id-token: write');
    assert(/^ {4}permissions:\n(?: {6}.*\n)*? {6}id-token: write$/m.test(jobs.sign), 'sign job lacks id-token: write');
    assert(/^ {4}permissions:\n(?: {6}.*\n)*? {6}id-token: write$/m.test(jobs['publish-meta']), 'publish-meta job lacks id-token: write');
    assert(/^ {4}environment: npm-publish$/m.test(jobs['publish-meta']), 'publish-meta is not bound to the npm-publish environment');
    for (const [n, body] of Object.entries(jobs)) {
        if (n !== 'publish' && n !== 'publish-meta' && n !== 'sign') assert(!/^\s*id-token:\s*write/m.test(body), `${n} has id-token: write`);
    }
});
test('the sign job is bound to the release environment, cannot publish, and signs before publish', () => {
    assert(/^ {4}environment: release$/m.test(jobs.sign), 'sign job is not bound to the release environment');
    assert(!/npm publish\b/.test(jobs.sign), 'sign job runs npm publish');
    assert(!/NODE_AUTH_TOKEN|NPM_TOKEN/.test(jobs.sign), 'sign job references an npm token');
    assert(/^ {4}needs: \[build, reuse, sign, security\]$/m.test(jobs.publish), 'publish does not wait for sign and both input paths');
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

const distribution = {
    'bump-homebrew': ['gtm-homebrew', 'HOMEBREW_TAP_SSH_KEY', 'homebrew'],
    'bump-scoop': ['gtm-scoop', 'SCOOP_BUCKET_SSH_KEY', 'scoop'],
    'bump-aur': ['gtm-aur', 'AUR_SSH_KEY', 'aur'],
    'sync-review-action': ['gtm-review', 'REVIEW_ACTION_SSH_KEY', 'review'],
    'render-winget': [null, null, 'winget'],
};
for (const [id, [environment, secret, channel]] of Object.entries(distribution)) {
    test(`${id} is isolated downstream of a verified stable tag release`, () => {
        const job = jobs[id];
        assert(job, `missing job ${id}`);
        const [header, stepsText] = job.split(/^ {4}steps:\n/m);
        assert.match(header, /^ {4}needs: github-release$/m);
        const gate = header.match(/^ {4}if: >-\n((?: {6}[^\n]*\n)+)/m)[1].trim().replace(/\s+/g, ' ');
        assert.equal(gate, "!cancelled() && github.repository == 'FerroxLabs/fuigo' && needs.github-release.result == 'success' && github.ref_type == 'tag' && !contains(github.ref_name, '-') && (github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.dry_run == false))");
        const allow = (github, result, dryRun, cancelled = false) => Function('github', 'needs', 'inputs', 'contains', 'cancelled',
            `return ${gate.replace('needs.github-release', "needs['github-release']")}`)(github, {'github-release': {result}}, {dry_run: dryRun}, (s, x) => s.includes(x), () => cancelled);
        const tag = {repository: 'FerroxLabs/fuigo', ref_type: 'tag', ref_name: 'v1.2.3', event_name: 'push'};
        assert(allow(tag, 'success', undefined));
        assert(allow({...tag, event_name: 'workflow_dispatch'}, 'success', false));
        assert(!allow({...tag, event_name: 'workflow_dispatch'}, 'success', true));
        assert(!allow({...tag, event_name: 'schedule'}, 'success', false));
        assert(!allow({...tag, ref_type: 'branch'}, 'success', false));
        assert(!allow({...tag, ref_name: 'v1.2.3-rc.1'}, 'success', false));
        assert(!allow({...tag, repository: 'fork/fuigo'}, 'success', false));
        for (const result of ['skipped', 'failure', 'cancelled']) assert(!allow(tag, result, false));
        assert(!allow(tag, 'success', false, true), 'a cancelled run must not start the job');
        // With an upstream job skipped (build or reuse always is) GitHub skips any job whose if has no status function.
        assert(conditionRuns(gate.replace('needs.github-release', "needs['github-release']"), {github: tag, inputs: {dry_run: false}, needs: {'github-release': {result: 'success'}},
            contains: (s, x) => s.includes(x), cancelled: () => false}, false), 'the gate needs a status function');
        assert.match(header, /^ {4}runs-on: ubuntu-24\.04$/m);
        assert.match(header, /^ {4}timeout-minutes: 15$/m);
        assert.match(header, /^ {4}continue-on-error: true$/m);
        assert.match(header, /^ {4}permissions:\n {6}contents: read\n(?! {6}\S)/m);
        assert.match(header, new RegExp(`^ {6}group: gtm-${channel}$`, 'm'));
        assert.match(header, /^ {6}cancel-in-progress: false$/m);
        assert.match(header, /^ {6}SUMS_DIGEST: \$\{\{ needs\.github-release\.outputs\.sums_digest \}\}$/m);
        const steps = stepsText.split(/\n(?= {6}- )/);
        assert.match(stepsText, /uses: actions\/checkout@[0-9a-f]{40}[\s\S]*?ref: \$\{\{ github\.sha \}\}\n +persist-credentials: false/);
        assert.match(stepsText, new RegExp(`gtm\\.js prepare ${channel}`));
        assert.equal(steps.filter(s => s.includes('GTM_API_TOKEN: ${{ github.token }}')).length, 1);
        assert(steps.find(s => s.includes('GTM_API_TOKEN')).includes(`gtm.js prepare ${channel}`));
        if (secret) {
            assert.match(header, new RegExp(`^ {4}environment: ${environment}$`, 'm'));
            assert(header.includes(`ENABLED: \${{ secrets.${secret} != '' }}`));
            assert.deepEqual([...job.matchAll(/secrets\.(\w+)/g)].map(m => m[1]), [secret, secret]);
            for (const step of steps.filter(s => /\b(?:uses|run):/.test(s))) {
                if (/name: Report/.test(step)) {
                    assert.match(step, /if: always\(\)/);
                    assert.match(step, /GITHUB_STEP_SUMMARY/);
                } else assert.match(step, /if: env\.ENABLED == 'true'/);
            }
            const writes = steps.filter(s => s.includes(`secrets.${secret}`));
            assert.equal(writes.length, 1);
            assert(writes[0].includes(`gtm.js push ${channel}`));
            assert(!steps.slice(steps.indexOf(writes[0]) + 1).some(s => /secrets\.|uses:/.test(s)));
        } else {
            assert.doesNotMatch(job, /secrets\.|environment:|gtm\.js push/);
            assert.match(stepsText, /uses: actions\/upload-artifact@/);
            assert.match(stepsText, /name: winget-manifests/);
        }
        for (const [other, body] of Object.entries(jobs)) {
            assert(!body.match(/^ {4}needs:.*$/m)?.[0].includes(id), `${other} depends on ${id}`);
        }
    });
}
test('every job with needs starts its condition with !cancelled()', () => {
    for (const name of Object.keys(jobs).filter(j => dependencies(j).length)) {
        assert(/^!cancelled\(\) &&/.test(conditionOf(jobs[name], 4)), `${name} must start its if with !cancelled() &&`);
    }
});
test('the distribution tests cannot stop the npm publish but run in pull requests and preflight', () => {
    assert.match(stepNamed('publish', 'Check versions'), /\n {8}env:\n {10}SKIP_DISTRIBUTION_TESTS: '1'\n/);
    const script = fs.readFileSync(path.join(REPO_ROOT, 'scripts/release/test-release-scripts.sh'), 'utf8');
    assert.match(script, /if \[ -n "\$\{SKIP_DISTRIBUTION_TESTS:-\}" \]; then\n[^\n]*\nelif node "\$HERE\/test-gtm\.js"/);
    const lint = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/lint.yml'), 'utf8');
    assert.match(lint, /pull_request:[\s\S]*run: scripts\/release\/test-release-scripts\.sh\n/);
    assert.doesNotMatch(lint, /SKIP_DISTRIBUTION_TESTS/);
    assert.doesNotMatch(fs.readFileSync(path.join(REPO_ROOT, 'scripts/release/preflight-local.sh'), 'utf8'), /SKIP_DISTRIBUTION_TESTS/);
});
test('public text names no AUR package until it exists under our account', () => {
    const roots = ['README.md', 'docs', 'crates/codegen/fuigo-pager/docs', 'crates/codegen/fuigo-pager/npm/fuigo/README.md',
        'github-action/review/README.md'];
    const files = [];
    const walk = p => {
        const full = path.join(REPO_ROOT, p);
        if (!fs.existsSync(full)) return;
        if (fs.statSync(full).isDirectory()) fs.readdirSync(full).filter(n => n !== 'node_modules' && n !== 'strike').forEach(n => walk(path.join(p, n)));
        else if (/\.(md|txt)$/.test(p)) files.push(p);
    };
    roots.forEach(walk);
    assert(files.includes('README.md') && files.some(f => f.endsWith('01-getting-started.md')));
    for (const f of files) {
        assert.doesNotMatch(fs.readFileSync(path.join(REPO_ROOT, f), 'utf8'), /fuigo-bin|aur\.archlinux|makepkg|\bAUR\b/, f);
    }
    assert.match(fs.readFileSync(path.join(REPO_ROOT, 'RELEASE.md'), 'utf8'), /only after `fuigo-bin` exists under our own account/);
});
test('only the final GitHub Release read-back exports the checked sums digest', () => {
    const job = jobs['github-release'];
    assert.match(job, /sums_digest: \$\{\{ steps\.read_back\.outputs\.sums_digest \}\}/);
    const step = job.split(/\n(?= {6}- )/).find(s => s.includes('id: read_back'));
    assert.match(step, /name: Verify the release as the gh-release installer sees it/);
    assert.match(step, /sha256sum -c -[\s\S]*sums_digest=.*GITHUB_OUTPUT/);
});

// audit S8-F6: every action is pinned to a full commit SHA.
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
test('the reviewed-pin check rejects an unknown SHA and the former annotated rust-cache tag', () => {
    const old = 'Swatinem/rust-cache@2201cc584a476d1b508be977bbe4b7d1c7a52e9c';
    assert.deepEqual(unreviewedPins(`      - uses: ${old} # v2.9.3\n`), [old]);
    const wrong = `actions/checkout@${'a'.repeat(40)}`;
    assert.deepEqual(unreviewedPins(`      - uses: ${wrong}\n`), [wrong]);
});
function cacheFree(body, job) {
    // Review behavior at the pinned revision. Unknown actions and reusable workflows fail closed.
    for (const step of body.split(/\n(?= {6}- )/)) {
        const code = step.replace(/^\s*#.*$/gm, '');
        const uses = /(?:^\s*(?:- )?|[{,]\s*)["']?uses["']?:\s*["']?([^\s"',}]+)/m.exec(code);
        if (uses) {
            const [action, sha] = uses[1].split('@');
            assert(REVIEWED_ACTION_COMMITS[action]?.includes(sha), `${job}: unreviewed action on the release path: ${uses[1]}`);
            if (action === 'actions/setup-node') {
                assert(!/\b(?:package-manager-cache|cache)\s*["']?\s*:/m.test(code), `${job}: setup-node has cache settings`);
            }
            if (action === 'azure/artifact-signing-action') {
                assert.match(step, /^\s*cache-dependencies: false$/m, `${job}: signing dependencies can restore a cache`);
            }
        }
        assert(!/ACTIONS_(?:CACHE|RESULTS)_URL|artifactcache|@actions\/cache|\brestoreCache\b|\bgh cache\b/i.test(code),
            `${job}: step uses a cache service`);
    }
}
test('no job on a signing or publication path restores a cache on any event', () => {
    // A dry-run build can supply a later promotion, so inspect steps even when their if is false on a tag push.
    const releasePath = new Set(['sign', 'publish', 'github-release']);
    for (const job of releasePath) {
        cacheFree(jobs[job], job);
        for (const dep of dependencies(job)) releasePath.add(dep);
    }
});
test('the cache check rejects a dry-run restore, an unreviewed action and cache options on reviewed actions', () => {
    const pin = 'a'.repeat(40);
    assert.throws(() => cacheFree(`      - uses: Swatinem/rust-cache@${pin}\n        if: inputs.dry_run`, 'build'), /unreviewed action/);
    assert.throws(() => cacheFree(`      - name: Prepare tools\n        uses: example/prepare@${pin}`, 'reuse'), /unreviewed action/);
    const setupNode = `      - uses: actions/setup-node@${REVIEWED_ACTION_COMMITS['actions/setup-node'][0]}`;
    assert.throws(() => cacheFree(`${setupNode}\n        with:\n          cache: npm`, 'publish'), /cache settings/);
    const signing = stepsOf('sign').find(step => step.includes('uses: azure/artifact-signing-action@'));
    assert.throws(() => cacheFree(signing.replace('cache-dependencies: false', 'cache-dependencies: true'), 'sign'), /can restore a cache/);
});
test('only the unprivileged reuse job reads another run, before signing', () => {
    assert.match(jobs.reuse, /^    permissions:\n      actions: read\n      contents: read\n    \S/m);
    const checkout = stepsOf('reuse').find(step => step.includes('uses: actions/checkout@'));
    assert.match(checkout, /^          persist-credentials: false$/m);
    assert(!/^    environment:|secrets\./m.test(jobs.reuse));
    for (const [name, job] of Object.entries(jobs)) {
        if (name !== 'reuse') assert(!/^\s*(actions: read|run-id:)/m.test(job), name);
    }
    assert.match(jobs.sign, /^    needs: \[build, reuse\]$/m);
    assert.match(jobs.sign, /needs\.build\.result == 'skipped' && needs\.reuse\.result == 'success'/);
});

function runWorkflowStep(job, name, {env, cwd, prelude = '', context = {}} = {}) {
    const step = stepNamed(job, name);
    assert(step, `missing workflow step: ${job}: ${name}`);
    const raw = /^ {8}run: \|\n((?: {10}[^\n]*\n?|\n)+)/m.exec(step); // blank lines inside the script too
    assert(raw, `missing shell body: ${job}: ${name}`);
    const script = raw[1].replace(/^ {10}/gm, '').replace(/\$\{\{ (.+?) \}\}/g,
        (_, expr) => String(runInNewContext(expr, context)));
    const result = run('bash', ['-eo', 'pipefail', '-c', prelude + script], {env, cwd});
    assert.ifError(result.error);
    assert.notEqual(result.status, null, name);
    return result;
}

test('both trial attempt checks reject a rerun, bracketing the download', () => {
    const initial = 'Require a successful release dispatch on this commit';
    const final = 'Confirm the trial stayed on attempt 1 during download';
    const steps = stepsOf('reuse'), download = steps.filter(s => s.includes('actions/download-artifact@'));
    assert.equal(download.length, 2);
    assert(steps.indexOf(stepNamed('reuse', initial)) < steps.indexOf(download[0]));
    assert(steps.indexOf(download[1]) < steps.indexOf(stepNamed('reuse', final)));
    assert(steps.indexOf(stepNamed('reuse', final)) < steps.findIndex(s => s.includes('actions/upload-artifact@')));

    const meta = {id: 42, head_sha: 'a'.repeat(40), path: '.github/workflows/release.yml',
        event: 'workflow_dispatch', status: 'completed', conclusion: 'success'};
    const prelude = 'gh() { printf "%s\\n" "$RESPONSE"; }\n';
    for (const name of [initial, final]) {
        const checkAttempt = runAttempt => runWorkflowStep('reuse', name, {prelude, env: {
            TRIAL: String(meta.id), GITHUB_SHA: meta.head_sha, GITHUB_REPOSITORY: 'example/repo',
            RESPONSE: JSON.stringify({...meta, run_attempt: runAttempt}),
        }});
        assert.equal(checkAttempt(1).status, 0, name);
        for (const attempt of [2, '1', undefined]) {
            const result = checkAttempt(attempt);
            assert.equal(result.status, 1, `${name} accepted attempt ${attempt}`);
            assert.match(result.stderr + result.stdout, /::error::/);
        }
    }
}, {skip: !posixOnly});

test('every release artifact hand-off records and checks its job output digest', () => {
    const cwd = tmp('release-digests');
    fs.symlinkSync(path.join(REPO_ROOT, 'scripts'), path.join(cwd, 'scripts'));
    const output = path.join(cwd, 'output');
    // The sign job's checkout holds the repo's bin/protoc; its signing input must not share that directory.
    write(path.join(cwd, 'bin', 'protoc'), 'repo file');
    const targets = Object.fromEntries([...jobs.build.matchAll(/target: ([^\s]+)\n +npm_platform: ([^\s]+)\n +bin: ([^\s]+)/g)]
        .map(([, target, platform, bin]) => [platform, {target, bin}]));
    assert.deepEqual(Object.keys(targets).sort(), PLATFORMS);
    const signed = PLATFORMS.filter(p => !p.startsWith('linux-'));
    const linux = PLATFORMS.filter(p => p.startsWith('linux-'));
    const sources = Object.fromEntries(['build', 'reuse', 'sign'].map(job => [job, {}]));

    function requiredStep(job, name, before) {
        const step = stepNamed(job, name), steps = stepsOf(job);
        assert(step, `${job}: missing ${name}`);
        assert.equal(conditionOf(step, 8), 'true', name);
        assert.doesNotMatch(step, /^ {8}continue-on-error:/m, name);
        assert(steps.indexOf(step) < steps.findIndex(before), `${job}: misplaced ${name}`);
        return step;
    }

    for (const [job, id, name, platforms] of [
        ['build', 'digest', 'Hash the tested unsigned binary', PLATFORMS],
        ['reuse', 'verified', 'Verify the exact trial file and SHA-256 manifest', PLATFORMS],
        ['sign', 'signed', 'Record signed digest', signed],
    ]) {
        const upload = stepsOf(job).find(s => s.includes('actions/upload-artifact@') && s.includes('compression-level: 0'));
        const step = requiredStep(job, name, s => s === upload);
        assert(step.includes(`id: ${id}\n`));
        const declarations = /^ {4}outputs:\n((?: {6}\S[^\n]*\n)+)/m.exec(jobs[job]);
        assert.deepEqual(declarations?.[1].trim().split(/\n +/).sort(),
            platforms.map(p => `${p}: ${'$'}{{ steps.${id}.outputs.${p} }}`));
        if (job === 'sign') {
            assert(stepsOf(job).indexOf(stepNamed(job, 'Guard - artifact to upload is signed')) < stepsOf(job).indexOf(step));
        }
        for (const platform of platforms) {
            const {target, bin} = targets[platform];
            const matrix = {target, bin, npm_platform: platform};
            const env = {GITHUB_OUTPUT: output, RUNNER_TEMP: path.join(cwd, 'manifest'), PLATFORM: platform, BIN: bin};
            const bytes = `${job}/${platform}`;
            if (job === 'build') {
                write(path.join(cwd, 'target', target, 'release-dist', bin), bytes);
            } else if (job === 'reuse') {
                write(path.join(cwd, platform, bin), bytes);
                write(path.join(cwd, 'manifest', 'SHA256SUMS'), `${sha('sha256', bytes)}  ${platform}/${bin}\n`);
            } else {
                write(path.join(cwd, 'sign-input', bin), bytes);
            }
            write(output, '');
            const context = {matrix, github: {event_name: 'push'}, inputs: {dry_run: false}};
            const result = runWorkflowStep(job, name, {cwd, context, env});
            assert.equal(result.status, 0, result.stderr);
            const digest = sha('sha256', bytes);
            assert.equal(fs.readFileSync(output, 'utf8'), `${platform}=${digest}\n`);
            sources[job][platform] = digest;
            if (job === 'sign') fs.unlinkSync(path.join(cwd, 'sign-input', bin));
        }
    }

    const sign = 'Verify the unsigned digest before signing';
    const linuxCheck = 'Verify the Linux digests before packaging';
    const signedCheck = 'Verify the signed digests before packaging';
    const assemble = stepNamed('publish', 'Assemble platform packages');
    const signCheck = requiredStep('sign', sign, s => s.includes('name: Sign with Azure Artifact Signing'));
    const linuxStep = requiredStep('publish', linuxCheck, s => s === assemble);
    const signedStep = requiredStep('publish', signedCheck, s => s.includes('name: Verify binaries are signed'));
    for (const [job, step] of [['sign', signCheck], ['publish', linuxStep], ['publish', signedStep]]) {
        const steps = stepsOf(job), download = steps.findIndex(s => s.includes('actions/download-artifact@'));
        assert(download >= 0 && download < steps.indexOf(step), `${job}: digest check must follow download`);
    }
    assert(stepsOf('publish').indexOf(signedStep) < stepsOf('publish').indexOf(assemble));
    for (const firstUse of ['macOS signing is OFF', 'Sign, verify and notarize']) {
        assert(stepsOf('sign').indexOf(signCheck) < stepsOf('sign').indexOf(stepNamed('sign', firstUse)));
    }

    for (const source of ['build', 'reuse']) {
        const needs = Object.fromEntries(Object.entries(sources).map(([job, outputs]) =>
            [job, job === source || job === 'sign' ? {result: 'success', outputs} : {result: 'skipped', outputs: {}}]));
        const check = (job, name, step, platforms, producer, matrix = {}) => {
            const envOf = needs => Object.fromEntries([...step.matchAll(/^ {10}(\w+_SHA256): \$\{\{ (.+?) \}\}$/gm)]
                .map(([, key, expr]) => [key, runInNewContext(expr, {needs, matrix}) ?? '']));
            const runCheck = needs => runWorkflowStep(job, name, {cwd, context: {matrix}, env: envOf(needs)});
            const good = runCheck(needs);
            assert.equal(good.status, 0, good.stderr);
            for (const platform of platforms) {
                for (const value of ['', '0'.repeat(64)]) {
                    const outputs = {...needs[producer].outputs, [platform]: value};
                    assert.notEqual(runCheck({...needs, [producer]: {...needs[producer], outputs}}).status, 0,
                        `${name} accepted ${producer}/${platform}=${value}`);
                }
            }
        };
        for (const platform of signed) {
            const {bin} = targets[platform];
            const file = path.join(cwd, 'sign-input', bin);
            write(file, `${source}/${platform}`);
            check('sign', sign, signCheck, [platform], source, {bin, npm_platform: platform});
            const extra = path.join(cwd, 'sign-input', 'unexpected.exe');
            write(extra, 'unrecorded input');
            const rejected = runWorkflowStep('sign', sign, {cwd, context: {matrix: {bin}},
                env: {EXPECTED_SHA256: sources[source][platform]}});
            assert.notEqual(rejected.status, 0, 'signing accepted a second file');
            fs.unlinkSync(extra);
            fs.unlinkSync(file);
        }
        for (const platform of PLATFORMS) {
            const producer = linux.includes(platform) ? source : 'sign';
            write(path.join(cwd, 'artifacts', `fuigo-${platform}`, targets[platform].bin), `${producer}/${platform}`);
        }
        check('publish', linuxCheck, linuxStep, linux, source);
        check('publish', signedCheck, signedStep, signed, 'sign');
    }
}, {skip: !posixOnly});

test('trial promotion requires a confirmed E404 for all seven versions', () => {
    const name = 'Require an unpublished version for trial promotion';
    const steps = stepsOf('publish'), guard = stepNamed('publish', name);
    assert(guard, 'missing seven-version guard');
    assert(steps.indexOf(guard) < steps.indexOf(stepNamed('publish', 'Publish platform packages')));
    const cwd = tmp('registry-guard'), calls = path.join(cwd, 'calls');
    const fixtures = path.join(REPO_ROOT, 'scripts/release/fixtures');
    const npm11 = fs.readFileSync(path.join(fixtures, 'npm-11-e404.json'), 'utf8');
    const npm12 = fs.readFileSync(path.join(fixtures, 'npm-12-e404.json'), 'utf8');
    const npm12Stderr = fs.readFileSync(path.join(fixtures, 'npm-12-e404.stderr'), 'utf8');
    const prelude = `npm() {
        [ "$#" -eq 4 ] && [ "$1 $2 $4" = 'view --json version' ] || return 127
        printf '%s\\n' "$3" >> "$CALLS"
        if [ "$3" = "$EXISTING" ]; then printf '"%s"\\n' "$VERSION"; return 0; fi
        if [ "$3" = "$UNCERTAIN" ]; then printf '%s\\n' 'npm error code ECONNRESET' >&2; return 1; fi
        printf '%s' "$RESPONSE"
        printf '%s' "$ERROR_RESPONSE" >&2
        return "$STATUS"
    }\n`;
    const specs = ['fuigo', ...PLATFORMS.map(p => `@fuigo/${p}`)].map(pkg => `${pkg}@${version}`);
    const check = (status, match, env) => {
        write(calls, '');
        const result = runWorkflowStep('publish', name, {cwd, prelude, env: {
            VERSION: version, CALLS: calls, EXISTING: '', UNCERTAIN: '',
            RESPONSE: npm11, ERROR_RESPONSE: '', STATUS: '1', ...env,
        }});
        assert.equal(result.status, status, result.stderr + result.stdout);
        if (match) assert(result.stdout.includes(match), result.stdout + result.stderr);
    };
    for (const env of [{}, {RESPONSE: '', ERROR_RESPONSE: 'npm error code E404\n'},
        {RESPONSE: '', ERROR_RESPONSE: npm11}, {RESPONSE: npm12, ERROR_RESPONSE: npm12Stderr}]) {
        check(0, null, env);
        assert.deepEqual(fs.readFileSync(calls, 'utf8').trim().split('\n'), specs);
    }
    for (const spec of specs) {
        check(1, `${spec} already exists`, {EXISTING: spec});
        check(1, `could not confirm ${spec}`, {UNCERTAIN: spec});
    }
    for (const env of [
        {RESPONSE: '{"error":{"code":"E401"}}'},
        {RESPONSE: JSON.stringify({error: {code: 'E404\n'}})},
        {RESPONSE: npm11 + npm11},
        {RESPONSE: 'invalid JSON', ERROR_RESPONSE: npm12Stderr},
        {RESPONSE: '', ERROR_RESPONSE: ''},
        {RESPONSE: '', ERROR_RESPONSE: 'npm error 500 message mentioning code E404\n'},
        {RESPONSE: '', ERROR_RESPONSE: npm12Stderr + 'npm error code E500\n'},
        {ERROR_RESPONSE: 'npm error code ECONNRESET\n'},
        {ERROR_RESPONSE: '{"error":{"code":"E500"}}'},
        {STATUS: '127'},
        {STATUS: '0'},
    ]) check(1, `fuigo@${version}`, env);
}, {skip: !posixOnly});

// audit S8-F7: the job graph above checks the real-release condition because the event clause
// alone inherits skipped ancestors. Check the audit command and its platform here.
test('verify-meta runs npm audit signatures on the installed packages', () => {
    const job = jobs['verify-meta'];
    const steps = job.split(/\n(?= {6}- )/).filter(st => /^\s+(?:if )?npm audit signatures(?:\s|$)/m.test(st));
    assert.equal(steps.length, 1, 'expected exactly one npm audit signatures step in verify-meta');
    assert(!/^ {8}if:/m.test(steps[0]) || !/dry_run/.test(steps[0]), 'the step carries its own dry-run condition');
    assert(/npm install[^\n]*--ignore-scripts[^\n]*fuigo@/.test(steps[0]), 'it must install the just-published meta package without running scripts');
    assert(!/npm publish|npm dist-tag/.test(steps[0]), 'the audit step must not publish or tag');
    // audit review L1: one check covers the published packages; the other platforms (unrehearsed on Windows) skip it.
    assert(/^ {8}if: matrix\.platform == 'linux-x64'\s*$/m.test(steps[0]), 'the audit step must run on the linux-x64 entry only');
    for (const [n, body] of Object.entries(jobs)) {
        if (n !== 'verify-meta') assert(!/^\s+(?:if )?npm audit signatures(?:\s|$)/m.test(body), `${n} runs npm audit signatures`);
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
