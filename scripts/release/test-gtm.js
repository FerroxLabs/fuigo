'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {beforeEach, test} = require('node:test');
let releaseInputs, render, push, sshCommand, generateSrcinfo, withToken;
beforeEach(() => {
    ({releaseInputs, render, push, sshCommand, generateSrcinfo, withToken} = require('./gtm'));
});
const [fixture, version, work] = process.argv.slice(2);
const root = path.resolve(__dirname, '../..');
const tag = 'v' + version;
const sha = 'a'.repeat(40);
const home = 'https://github.com/FerroxLabs/fuigo';
const download = `${home}/releases/download/${tag}`;
const sums = fs.readFileSync(path.join(fixture, 'SHA256SUMS'), 'utf8');
const digest = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex');
const release = {
    tag_name: tag, draft: false, prerelease: false, published_at: '2026-01-01T00:00:00Z',
    assets: fs.readdirSync(fixture).map(name => ({
        name, state: 'uploaded', digest: digest(fs.readFileSync(path.join(fixture, name))),
    })),
};
const fetchFixture = (record = release, bytes = sums) => async (url) => {
    if (url === `https://api.github.com/repos/FerroxLabs/fuigo/releases/tags/${tag}`) return Response.json(record);
    assert.equal(url, `${download}/SHA256SUMS`);
    return new Response(bytes);
};
const inputs = () => releaseInputs(tag, digest(sums), fetchFixture());
const git = (repo, ...args) => execFileSync('git', ['-C', repo, '-c', 'user.name=fixture', '-c', 'user.email=fixture@example.invalid', ...args], {encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe']}).trim();
const bare = t => {
    const dir = fs.mkdtempSync(path.join(work, 'destination-'));
    t.after(() => fs.rmSync(dir, {recursive: true, force: true}));
    git(dir, 'init', '--bare', '--template=');
    return dir;
};
const refs = repo => git(repo, 'for-each-ref', '--format=%(objectname) %(refname)');
const write = (channel, ref, files, remote, sourceSha = sha) => push(channel, ref, sourceSha, files, work, {remote});
const text = (files, file) => files.get(file).bytes.toString();

for (const channel of ['homebrew', 'scoop', 'winget', 'aur']) {
    test(`${channel} renders the exact versioned asset URLs and platform digests`, async () => {
        const files = render(channel, tag, await inputs(), root);
        const win = [
            ['64bit', 'x64', 'windows-x86_64'], ['arm64', 'arm64', 'windows-aarch64'],
        ];
        const raw = suffix => `fuigo-${version}-${suffix}`;
        const url = suffix => `${download}/${raw(suffix)}`;
        const hash = suffix => release.assets.find(asset => asset.name === raw(suffix)).digest.slice(7);
        switch (channel) {
        case 'homebrew': {
            assert.deepEqual([...files.keys()], ['Formula/fuigo.rb']);
            const rb = text(files, 'Formula/fuigo.rb');
            assert.match(rb, /on_macos[\s\S]*on_linux/);
            for (const suffix of ['macos-x86_64', 'macos-aarch64', 'linux-x86_64', 'linux-aarch64']) {
                assert(rb.includes(`url "${url(suffix)}", using: :nounzip\n      sha256 "${hash(suffix)}"`));
            }
            assert.match(rb, /bin\.install[\s\S]*--version/);
            break;
        }
        case 'scoop': {
            assert.deepEqual([...files.keys()], ['bucket/fuigo.json']);
            const json = JSON.parse(text(files, 'bucket/fuigo.json'));
            assert.equal(json.version, version);
            assert.equal(json.bin, 'fuigo.exe');
            assert.deepEqual(json.architecture, Object.fromEntries(win.map(([arch, , suffix]) =>
                [arch, {url: url(suffix) + '#/fuigo.exe', hash: hash(suffix)}])));
            assert(!('installer' in json));
            break;
        }
        case 'winget': {
            const prefix = `manifests/f/FerroxLabs/Fuigo/${version}/FerroxLabs.Fuigo`;
            assert.deepEqual([...files.keys()].sort(), ['.installer.yaml', '.locale.en-US.yaml', '.yaml'].map(x => prefix + x));
            for (const file of files.keys()) {
                const yaml = text(files, file);
                assert(yaml.includes('PackageIdentifier: FerroxLabs.Fuigo'));
                assert(yaml.includes(`PackageVersion: ${version}`));
                assert(yaml.includes('ManifestVersion: 1.28.0'));
                assert.match(yaml, /# yaml-language-server: \$schema=https:\/\/aka\.ms\/winget-manifest\./);
            }
            const installer = text(files, prefix + '.installer.yaml');
            assert.match(installer, /InstallerType: portable\nCommands: \[fuigo\]/);
            for (const [, arch, suffix] of win) {
                assert(installer.includes(`- Architecture: ${arch}\n    InstallerUrl: ${url(suffix)}\n    InstallerSha256: ${hash(suffix).toUpperCase()}`));
            }
            break;
        }
        case 'aur': {
            assert.deepEqual([...files.keys()], ['PKGBUILD']);
            const recipe = text(files, 'PKGBUILD');
            assert.match(recipe, /pkgname=fuigo-bin\npkgver=1\.2\.3\npkgrel=1/);
            assert.match(recipe, /options=\(!strip\)/);
            for (const arch of ['x86_64', 'aarch64']) {
                assert(recipe.includes(`source_${arch}=('${url('linux-' + arch)}')`));
                assert(recipe.includes(`sha256sums_${arch}=('${hash('linux-' + arch)}')`));
            }
            break;
        }
        }
    });
}

for (const [name, change] of Object.entries({
    draft: r => { r.draft = true; },
    prerelease: r => { r.prerelease = true; },
    unpublished: r => { r.published_at = null; },
    'wrong release tag': r => { r.tag_name = 'v9.9.9'; },
    'incomplete upload': r => { r.assets.find(a => a.name.endsWith('linux-aarch64')).state = 'new'; },
    'wrong architecture digest': r => {
        const arm = r.assets.find(a => a.name.endsWith('windows-aarch64'));
        arm.digest = r.assets.find(a => a.name.endsWith('windows-x86_64')).digest;
    },
    'duplicate release asset': r => { r.assets.push(r.assets[0]); },
})) {
    test(`rejects ${name} before any write`, async t => {
        const remote = bare(t);
        const modified = structuredClone(release);
        change(modified);
        await assert.rejects(async () => write('scoop', tag,
            render('scoop', tag, await releaseInputs(tag, digest(sums), fetchFixture(modified)), root), remote));
        assert.equal(refs(remote), '');
    });
}
for (const [name, bytes] of Object.entries({
    'wrong version': sums.replace(version, '9.9.9'),
    'path-bearing basename': sums.replace('  fuigo-', '  ../fuigo-'),
    'wrong architecture': sums.replace('windows-aarch64', 'windows-arm64'),
    'duplicate checksum': sums + sums.split('\n')[0] + '\n',
    'missing checksum': sums.slice(sums.indexOf('\n') + 1),
    'malformed hex': 'g' + sums.slice(1),
    'wrong separator': sums.replace('  ', ' '),
})) {
    test(`rejects ${name} in even a digest-matching sums file`, async t => {
        const remote = bare(t);
        const modified = structuredClone(release);
        modified.assets.find(a => a.name === 'SHA256SUMS').digest = digest(bytes);
        await assert.rejects(async () => write('scoop', tag,
            render('scoop', tag, await releaseInputs(tag, digest(bytes), fetchFixture(modified, bytes)), root), remote));
        assert.equal(refs(remote), '');
    });
}
test('rejects a changed sums file against the verified digest', async () => {
    await assert.rejects(releaseInputs(tag, digest('changed'), fetchFixture()), /uploaded digest mismatch for SHA256SUMS/);
    await assert.rejects(releaseInputs(tag, digest(sums), fetchFixture(release, sums + 'x')), /SHA256SUMS.*verified digest/);
});
test('rejects a noncanonical, prerelease or injection tag without a network request', async () => {
    for (const ref of ['1.2.3', 'v01.2.3', 'v1.2.3-rc.1', tag + '\n', tag + '/x']) {
        await assert.rejects(releaseInputs(ref, digest(sums), () => assert.fail('unexpected fetch')), /canonical stable tag/);
    }
});
test('fast-forward pushes are idempotent and reject older or conflicting recipes', async t => {
    const remote = bare(t);
    const asset = await inputs();
    const files = render('scoop', tag, asset, root);
    assert.equal(write('scoop', tag, files, remote), 'updated');
    const first = refs(remote);
    assert.equal(write('scoop', tag, files, remote), 'unchanged');
    assert.throws(() => write('scoop', 'v1.2.2', files, remote), /recipe does not match the tag/);
    assert.equal(write('scoop', 'v1.2.2', render('scoop', 'v1.2.2', asset, root), remote), 'unchanged');
    const file = files.get('bucket/fuigo.json');
    files.set('bucket/fuigo.json', {...file, bytes: Buffer.concat([file.bytes, Buffer.from('\n')])});
    assert.throws(() => write('scoop', tag, files, remote), /same version/);
    assert.equal(refs(remote), first);
    for (const newer of ['v1.2.9', 'v1.2.10']) {
        assert.equal(write('scoop', newer, render('scoop', newer, asset, root), remote), 'updated');
    }
    assert.equal(git(remote, 'rev-list', '--count', 'main'), '3');
});

test('Homebrew and AUR only update their recipe paths', async t => {
    const asset = await inputs();
    for (const [channel, branch, names] of [
        ['homebrew', 'main', ['Formula/fuigo.rb']],
        ['aur', 'master', ['.SRCINFO', 'PKGBUILD']],
    ]) {
        const remote = bare(t);
        const recipe = render(channel, tag, asset, root);
        if (channel === 'aur') recipe.set('.SRCINFO', {bytes: Buffer.from('pkgbase = fuigo-bin\n'), mode: '100644'});
        assert.equal(write(channel, tag, recipe, remote), 'updated');
        assert.equal(write(channel, tag, recipe, remote), 'unchanged');
        assert.deepEqual(git(remote, 'ls-tree', '-r', '--name-only', branch).split('\n'), names);
    }
});
test('AUR generates .SRCINFO from the rendered recipe with a pinned, unprivileged Arch container', async () => {
    const dir = path.join(work, 'aur-recipe');
    fs.mkdirSync(dir);
    const files = render('aur', tag, await inputs(), root);
    fs.writeFileSync(path.join(dir, 'PKGBUILD'), text(files, 'PKGBUILD'));
    const image = 'docker.io/library/archlinux@sha256:' + '0'.repeat(64);
    assert.throws(() => generateSrcinfo(dir, 'docker.io/library/archlinux:latest',
        () => assert.fail('must refuse before invoking Docker')), /reviewed.*image digest/);
    const info = 'pkgbase = fuigo-bin\n';
    assert.equal(generateSrcinfo(dir, image, (command, args) => {
        assert.equal(command, 'docker');
        assert.deepEqual(args, ['run', '--rm', '--network', 'none', '--read-only', '--cap-drop=ALL',
            '--security-opt=no-new-privileges', '--user', '65534:65534', '--volume', dir + ':/recipe:ro',
            '--workdir', '/recipe', image, 'makepkg', '--printsrcinfo']);
        assert.equal(fs.readFileSync(path.join(dir, 'PKGBUILD'), 'utf8'), text(files, 'PKGBUILD'));
        return info;
    }), info);
});
test('a symlink or file at a recipe directory prevents a write', async t => {
    const asset = await inputs();
    const files = render('homebrew', tag, asset, root);
    for (const mode of ['120000', '100644']) {
        const remote = bare(t);
        const blob = execFileSync('git', ['-C', remote, 'hash-object', '-w', '--stdin'], {input: 'path', encoding: 'utf8'}).trim();
        git(remote, 'update-index', '--add', '--cacheinfo', mode, blob, 'Formula');
        const tree = git(remote, 'write-tree');
        const commit = git(remote, 'commit-tree', tree, '-m', 'setup');
        git(remote, 'update-ref', 'refs/heads/main', commit);
        assert.throws(() => write('homebrew', tag, files, remote), /symlink|conflicting output path/);
        assert.equal(git(remote, 'rev-parse', 'main'), commit);
    }
});
test('the mirror has exactly seven root files, preserved modes and bytes, and independent history', t => {
    const remote = bare(t);
    const files = render('review', tag, null, root);
    assert.equal(write('review', tag, files, remote), 'updated');
    assert.equal(git(remote, 'show', '-s', '--format=%an <%ae>|%cn <%ce>', tag),
        'FerroxLabs <282419864+FerroxLabs@users.noreply.github.com>|FerroxLabs <282419864+FerroxLabs@users.noreply.github.com>');
    const before = refs(remote);
    assert.equal(git(remote, 'rev-parse', 'main'), git(remote, 'rev-parse', tag));
    assert.equal(git(remote, 'rev-list', '--count', 'main'), '1');
    assert.match(git(remote, 'show', '-s', '--format=%B', tag), new RegExp(`Source: FerroxLabs/fuigo@${sha}$`));
    const expected = ['LICENSE', 'NOTICE', 'README.md', 'action.yml', 'post.sh', 'run.sh', 'schema.json'];
    assert.deepEqual(git(remote, 'ls-tree', '-r', '--name-only', tag).split('\n'), expected);
    for (const name of expected.filter(name => name !== 'README.md')) {
        const source = path.join(root, ['LICENSE', 'NOTICE'].includes(name) ? name : 'github-action/review/' + name);
        const bytes = execFileSync('git', ['-C', remote, 'show', `${tag}:${name}`]);
        assert(bytes.equals(fs.readFileSync(source)), name);
        assert(git(remote, 'ls-tree', tag, name).startsWith(name.endsWith('.sh') ? '100755 ' : '100644 '), name);
    }
    const original = text(files, 'README.md');
    assert.equal(original.split(`uses: FerroxLabs/fuigo-review-action@${tag}`).length - 1, 4);
    assert(original.includes(`${home}/blob/${tag}/crates/codegen/fuigo-pager/docs/user-guide/02-authentication.md`));
    assert.match(original, /pull_request:[\s\S]*pull_request_target:[\s\S]*pin the action by commit sha/);
    assert.equal(original.match(/needs: review/g).length, 2);
    assert.equal(write('review', tag, files, remote), 'unchanged');
    assert.throws(() => write('review', tag, files, remote, 'b'.repeat(40)), /different tree or source SHA/);
    files.get('README.md').bytes = Buffer.from('changed');
    assert.throws(() => write('review', tag, files, remote), /different tree or source SHA/);
    assert.equal(refs(remote), before);
});
for (const mutation of ['missing schema', 'symlink schema', 'extra metadata']) {
    test(`mirror export rejects ${mutation}`, t => {
        const source = fs.mkdtempSync(path.join(work, 'source-'));
        t.after(() => fs.rmSync(source, {recursive: true, force: true}));
        const action = path.join(source, 'github-action/review');
        fs.cpSync(path.join(root, 'github-action/review'), action, {recursive: true});
        for (const name of ['LICENSE', 'NOTICE']) fs.copyFileSync(path.join(root, name), path.join(source, name));
        const schema = path.join(action, 'schema.json');
        if (mutation !== 'extra metadata') fs.unlinkSync(schema);
        if (mutation === 'symlink schema') fs.symlinkSync('action.yml', schema);
        if (mutation === 'extra metadata') fs.copyFileSync(path.join(action, 'action.yml'), path.join(action, 'action.yaml'));
        assert.throws(() => render('review', tag, null, source), /schema\.json|metadata/);
    });
}
for (const race of [false, true]) {
    test(`atomic mirror push protects main during ${race ? 'a tag race' : 'a tag rejection'}`, t => {
        const remote = bare(t);
        const files = render('review', tag, null, root);
        assert.equal(write('review', tag, files, remote), 'updated');
        const tip = git(remote, 'rev-parse', 'main');
        const nextTag = 'v1.2.4';
        const hook = race
            ? `env -u GIT_QUARANTINE_PATH git update-ref refs/tags/${nextTag} ${tip}`
            : `while read -r old new ref; do [ "$ref" != 'refs/tags/${nextTag}' ] || exit 1; done`;
        fs.mkdirSync(path.join(remote, 'hooks'));
        fs.writeFileSync(path.join(remote, 'hooks/pre-receive'), '#!/bin/sh\n' + hook + '\n', {mode: 0o755});
        assert.throws(() => write('review', nextTag, render('review', nextTag, null, root), remote), /failed to push/);
        assert.equal(git(remote, 'rev-parse', 'main'), tip);
        assert.equal(git(remote, 'tag', '--list', nextTag), race ? nextTag : '');
    });
}
test('a rejected push leaves another destination independently updatable', async t => {
    const failed = bare(t), other = bare(t);
    fs.mkdirSync(path.join(failed, 'hooks'));
    fs.writeFileSync(path.join(failed, 'hooks/pre-receive'), '#!/bin/sh\nexit 1\n', {mode: 0o755});
    const asset = await inputs();
    assert.throws(() => write('scoop', tag, render('scoop', tag, asset, root), failed), /failed to push/);
    assert.equal(refs(failed), '');
    assert.equal(write('homebrew', tag, render('homebrew', tag, asset, root), other), 'updated');
});
test('the SSH command enforces the checked-in host file and refuses a stub host mismatch', async () => {
    const knownHosts = path.join(__dirname, 'gtm_known_hosts');
    const transport = sshCommand(path.join(work, "test identity'"), knownHosts);
    const options = execFileSync('sh', ['-c', `${transport} -G git@github.com`], {encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe']});
    for (const entry of ['stricthostkeychecking true', 'batchmode yes', 'identitiesonly yes', 'forwardagent no',
        'globalknownhostsfile /dev/null', 'hostkeyalgorithms ssh-ed25519', `userknownhostsfile ${knownHosts}`]) {
        assert.match(options, new RegExp('^' + entry.replace(/[.]/g, '\\.') + '$', 'm'));
    }
    const stub = path.join(work, 'host-mismatch');
    fs.writeFileSync(stub, '#!/bin/sh\necho "Host key verification failed" >&2\nexit 255\n', {mode: 0o755});
    const files = render('scoop', tag, await inputs(), root);
    assert.throws(() => push('scoop', tag, sha, files, work,
        {ssh: transport.replace(/^ssh /, `"${stub}" `)}), /Host key verification failed/);
});
test('source and exported Action both pass the prepare and post harnesses', () => {
    const source = path.join(root, 'github-action/review');
    const mirror = path.join(work, 'review-fixture');
    fs.mkdirSync(mirror);
    for (const [name, {bytes, mode}] of render('review', tag, null, root)) {
        fs.writeFileSync(path.join(mirror, name), bytes, {mode: parseInt(mode.slice(-3), 8)});
    }
    fs.cpSync(path.join(source, 'test'), path.join(mirror, 'test'), {recursive: true});
    for (const dir of [source, mirror]) {
        for (const script of ['prepare_test.sh', 'post_test.sh']) {
            execFileSync('bash', [path.join(dir, 'test', script)], {stdio: ['ignore', 'inherit', 'inherit']});
        }
    }
});
test('the read-only job token goes to the GitHub API only, never to downloads', async () => {
    const seen = [];
    const get = withToken('tok', async (url, options) => { seen.push([url, options.headers?.Authorization]); return new Response('x'); });
    await get('https://api.github.com/repos/FerroxLabs/fuigo/releases/tags/v1.2.3', {signal: 1});
    await get(`${download}/SHA256SUMS`, {signal: 1});
    assert.deepEqual(seen.map(([, auth]) => auth), ['Bearer tok', undefined]);
    const anonymous = [];
    await withToken(undefined, async (url, options) => { anonymous.push(options.headers); return new Response('x'); })('https://api.github.com/x', {});
    assert.deepEqual(anonymous, [undefined]);
});
