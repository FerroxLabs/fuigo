#!/usr/bin/env node
'use strict';

const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {ASSET_PLATFORM} = require('./verify-release-digests');

const REPO = 'FerroxLabs/fuigo';
const HOME = `https://github.com/${REPO}`;
const DESCRIPTION = 'Terminal-based AI coding assistant';
const LICENSE = 'Apache-2.0';
const REVIEW = ['action.yml', 'run.sh', 'post.sh', 'schema.json', 'README.md', 'LICENSE', 'NOTICE'];
const DESTINATIONS = {
    homebrew: {remote: 'git@github.com:FerroxLabs/homebrew-fuigo.git', branch: 'main', files: ['Formula/fuigo.rb']},
    scoop: {remote: 'git@github.com:FerroxLabs/scoop-fuigo.git', branch: 'main', files: ['bucket/fuigo.json']},
    aur: {remote: 'ssh://aur@aur.archlinux.org/fuigo-bin.git', branch: 'master', files: ['PKGBUILD', '.SRCINFO']},
    review: {remote: 'git@github.com:FerroxLabs/fuigo-review-action.git', branch: 'main', files: REVIEW},
};
const TRIPLE = '(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)';
const STABLE_TAG = new RegExp(`^v${TRIPLE}$`);
const VERSION = new RegExp(`^${TRIPLE}$`);
const DIGEST = /^sha256:[0-9a-f]{64}$/;
const SHA = /^[0-9a-f]{40}$/;
const regular = mode => mode === '100644' || mode === '100755';
const file = (bytes, mode = '100644') => ({bytes: Buffer.from(bytes), mode});

function requireThat(condition, message) {
    if (!condition) throw new Error(message);
}

function versionOf(tag) {
    requireThat(STABLE_TAG.test(tag) && tag.trim() === tag, 'expected a canonical stable tag vX.Y.Z');
    return tag.slice(1);
}

function compareVersions(left, right) {
    const a = left.split('.').map(BigInt), b = right.split('.').map(BigInt);
    for (let i = 0; i < a.length; i++) {
        if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1;
    }
    return 0;
}

// The job's read-only token goes to api.github.com only (anonymous calls from shared runner addresses can hit the limit).
function withToken(token, get = fetch) {
    return (url, options) => get(url, token && url.startsWith('https://api.github.com/') ?
        {...options, headers: {Authorization: `Bearer ${token}`}} : options);
}

async function releaseInputs(tag, digest, get = fetch) {
    const version = versionOf(tag);
    requireThat(DIGEST.test(digest), 'missing or malformed verified SHA256SUMS digest');
    const base = `${HOME}/releases/download/${tag}`;
    const fetchPublic = async url => {
        const response = await get(url, {signal: AbortSignal.timeout(60_000)});
        requireThat(response.ok, `public release request failed (HTTP ${response.status})`);
        return response;
    };
    const release = await (await fetchPublic(`https://api.github.com/repos/${REPO}/releases/tags/${tag}`)).json();
    requireThat(release.tag_name === tag && release.draft === false && release.prerelease === false &&
        typeof release.published_at === 'string' && Number.isFinite(Date.parse(release.published_at)),
    'release must be published, stable and match the requested tag');
    const assets = new Map();
    for (const asset of release.assets) {
        requireThat(!assets.has(asset.name), 'duplicate uploaded asset name');
        assets.set(asset.name, asset);
    }
    const uploaded = (name, want) => {
        const asset = assets.get(name);
        requireThat(asset?.state === 'uploaded' && asset.digest === want, `uploaded digest mismatch for ${name}`);
    };
    uploaded('SHA256SUMS', digest);
    const sums = Buffer.from(await (await fetchPublic(`${base}/SHA256SUMS`)).arrayBuffer());
    requireThat('sha256:' + createHash('sha256').update(sums).digest('hex') === digest,
        'SHA256SUMS bytes differ from the verified digest');
    const raw = suffix => `fuigo-${version}-${suffix}`;
    const expected = new Set([
        ...Object.values(ASSET_PLATFORM).map(raw),
        ...Object.keys(ASSET_PLATFORM).map(platform => `fuigo-${platform}-${version}.tgz`),
        `fuigo-${version}.tgz`, 'release-manifest.json',
    ]);
    const hashes = new Map();
    for (const line of sums.toString('utf8').replace(/\n$/, '').split('\n')) {
        const record = /^([0-9a-f]{64}) {2}([^\s/\\]+)$/.exec(line);
        requireThat(record && expected.delete(record[2]), 'invalid or duplicate SHA256SUMS record');
        uploaded(record[2], `sha256:${record[1]}`);
        hashes.set(record[2], record[1]);
    }
    requireThat(!expected.size, 'SHA256SUMS is missing release assets');
    return suffix => ({url: `${base}/${raw(suffix)}`, hash: hashes.get(raw(suffix))});
}

function homebrew(version, asset) {
    const platform = (cpu, suffix) => {
        const {url, hash} = asset(suffix);
        return `    on_${cpu} do
      url "${url}", using: :nounzip
      sha256 "${hash}"
    end`;
    };
    return `class Fuigo < Formula
  desc "${DESCRIPTION}"
  homepage "${HOME}"
  version "${version}"
  license "${LICENSE}"

  on_macos do
${platform('intel', 'macos-x86_64')}
${platform('arm', 'macos-aarch64')}
  end

  on_linux do
${platform('intel', 'linux-x86_64')}
${platform('arm', 'linux-aarch64')}
  end

  def install
    os = OS.mac? ? "macos" : "linux"
    arch = Hardware::CPU.arm? ? "aarch64" : "x86_64"
    bin.install "fuigo-#{version}-#{os}-#{arch}" => "fuigo"
    chmod 0755, bin/"fuigo"
  end

  test do
    assert_match "fuigo #{version}", shell_output("#{bin}/fuigo --version")
  end
end
`;
}

function winget(version, asset) {
    const identifier = 'FerroxLabs.Fuigo';
    const prefix = `manifests/f/FerroxLabs/Fuigo/${version}/${identifier}`;
    const manifest = (suffix, type, body) => [prefix + suffix + '.yaml', file(
        `# yaml-language-server: $schema=https://aka.ms/winget-manifest.${type}.1.28.0.schema.json\n\n` +
        `PackageIdentifier: ${identifier}\nPackageVersion: ${version}\n${body}\nManifestType: ${type}\nManifestVersion: 1.28.0\n`)];
    const installers = [['x64', 'windows-x86_64'], ['arm64', 'windows-aarch64']].map(([arch, suffix]) => {
        const {url, hash} = asset(suffix);
        return `  - Architecture: ${arch}\n    InstallerUrl: ${url}\n    InstallerSha256: ${hash.toUpperCase()}`;
    }).join('\n');
    return new Map([
        manifest('', 'version', 'DefaultLocale: en-US'),
        manifest('.installer', 'installer', `InstallerType: portable\nCommands: [fuigo]\nInstallers:\n${installers}`),
        manifest('.locale.en-US', 'defaultLocale', `PackageLocale: en-US
Publisher: FerroxLabs
PackageName: Fuigo
License: ${LICENSE}
LicenseUrl: ${HOME}/blob/v${version}/LICENSE
PackageUrl: ${HOME}
ShortDescription: ${DESCRIPTION}`),
    ]);
}

function aur(version, asset) {
    const sources = ['x86_64', 'aarch64'].map(arch => {
        const {url, hash} = asset(`linux-${arch}`);
        return `source_${arch}=('${url}')\nsha256sums_${arch}=('${hash}')`;
    }).join('\n');
    return `pkgname=fuigo-bin
pkgver=${version}
pkgrel=1
pkgdesc='${DESCRIPTION}'
arch=(x86_64 aarch64)
url='${HOME}'
license=(Apache-2.0)
depends=(glibc gcc-libs)
provides=("fuigo=$pkgver")
conflicts=(fuigo)
options=(!strip)
${sources}

package() {
    install -Dm755 "$srcdir/fuigo-$pkgver-linux-$CARCH" "$pkgdir/usr/bin/fuigo"
}
`;
}

function readFile(root, name) {
    let dir = root;
    const parents = name.split('/');
    const base = parents.pop();
    for (const component of parents) {
        dir = path.join(dir, component);
        requireThat(fs.lstatSync(dir).isDirectory(), `unexpected directory type for ${name}`);
    }
    const target = path.join(dir, base);
    const stat = fs.lstatSync(target);
    requireThat(stat.isFile(), `expected a regular file for ${name}`);
    return file(fs.readFileSync(target), stat.mode & 0o111 ? '100755' : '100644');
}

function review(tag, root) {
    const dir = 'github-action/review';
    requireThat(fs.lstatSync(path.join(root, 'github-action')).isDirectory() &&
        fs.lstatSync(path.join(root, dir)).isDirectory(), 'expected a regular review Action directory');
    const metadata = fs.readdirSync(path.join(root, dir)).filter(name => /^action\.ya?ml$/i.test(name));
    requireThat(metadata.length === 1 && metadata[0] === 'action.yml', 'expected exactly one Action metadata file');
    const files = new Map(REVIEW.map(name => [
        name, readFile(root, ['LICENSE', 'NOTICE'].includes(name) ? name : `${dir}/${name}`),
    ]));
    const readme = files.get('README.md');
    const original = readme.bytes.toString('utf8');
    const example = /(?<=uses: )FerroxLabs\/fuigo\/github-action\/review@v[\w.-]+/g;
    const auth = '../../crates/codegen/fuigo-pager/docs/user-guide/02-authentication.md';
    requireThat([...original.matchAll(example)].length === 4 && original.includes(`(${auth})`),
        'unexpected review README examples or authentication link');
    readme.bytes = Buffer.from(original.replace(example, `FerroxLabs/fuigo-review-action@${tag}`)
        .replace(`(${auth})`, `(${HOME}/blob/${tag}/${auth.slice(6)})`));
    return files;
}

function render(channel, tag, asset, source) {
    const version = versionOf(tag);
    switch (channel) {
    case 'homebrew':
        return new Map([['Formula/fuigo.rb', file(homebrew(version, asset))]]);
    case 'scoop': {
        const architecture = Object.fromEntries([['64bit', 'windows-x86_64'], ['arm64', 'windows-aarch64']]
            .map(([arch, suffix]) => {
                const {url, hash} = asset(suffix);
                return [arch, {url: url + '#/fuigo.exe', hash}];
            }));
        const manifest = {version, description: DESCRIPTION, homepage: HOME, license: LICENSE, architecture, bin: 'fuigo.exe'};
        return new Map([['bucket/fuigo.json', file(JSON.stringify(manifest, null, 2) + '\n')]]);
    }
    case 'winget':
        return winget(version, asset);
    case 'aur':
        return new Map([['PKGBUILD', file(aur(version, asset))]]);
    case 'review':
        return review(tag, source);
    default:
        throw new Error('unknown distribution channel');
    }
}

function tree(git, ref) {
    return new Map(git(['ls-tree', '-r', '-z', ref]).toString().split('\0').filter(Boolean).map(entry => {
        const [, mode, oid, name] = /^(\d+) \w+ ([0-9a-f]+)\t([\s\S]+)$/.exec(entry);
        requireThat(regular(mode), 'destination contains a symlink or non-file entry');
        return [name, {mode, oid}];
    }));
}

function recipeVersion(channel, bytes) {
    const text = bytes.toString();
    const version = channel === 'scoop' ? JSON.parse(text).version :
        (channel === 'homebrew' ? /^  version "([^"]+)"$/m : /^pkgver=(.+)$/m).exec(text)?.[1];
    requireThat(typeof version === 'string' && VERSION.test(version) && version.trim() === version,
        'destination has an invalid package version');
    return version;
}

// Destination trees stay in Git's object database. No attributes, hooks, filters or recipes are checked out.
function push(channel, tag, sourceSha, files, temp, {remote, ssh} = {}) {
    const version = versionOf(tag);
    const destination = DESTINATIONS[channel];
    requireThat(destination && SHA.test(sourceSha), 'invalid destination or source SHA');
    const mirror = channel === 'review';
    const allowed = destination.files;
    requireThat(files.size === allowed.length && allowed.every(name => files.has(name)), 'unexpected output paths');
    if (!mirror) {
        requireThat(recipeVersion(channel, files.get(allowed[0]).bytes) === version, 'rendered recipe does not match the tag');
    }
    const gitDir = fs.mkdtempSync(path.join(temp, 'gtm-git-'));
    const env = {
        PATH: process.env.PATH, HOME: gitDir, LC_ALL: 'C', GIT_CONFIG_NOSYSTEM: '1',
        GIT_AUTHOR_NAME: 'FerroxLabs', GIT_AUTHOR_EMAIL: '282419864+FerroxLabs@users.noreply.github.com',
        GIT_COMMITTER_NAME: 'FerroxLabs', GIT_COMMITTER_EMAIL: '282419864+FerroxLabs@users.noreply.github.com',
        GIT_TERMINAL_PROMPT: '0',
        ...(ssh && {GIT_SSH_COMMAND: ssh, GIT_SSH_VARIANT: 'ssh'}),
    };
    const git = (args, input) => execFileSync('git', [`--git-dir=${gitDir}`, ...args],
        {env, cwd: gitDir, input, stdio: ['pipe', 'pipe', 'pipe']});
    const branch = `refs/heads/${destination.branch}`;
    const tracking = `refs/remotes/destination/${destination.branch}`;
    const ref = `refs/tags/${tag}`;
    const message = mirror ? `Fuigo review ${tag}\n\nSource: ${REPO}@${sourceSha}\n` : `Fuigo ${tag}\n`;
    try {
        git(['init', '--bare', '--template=']);
        git(['fetch', '--no-tags', remote || destination.remote,
            '+refs/heads/*:refs/remotes/destination/*', '+refs/tags/*:refs/tags/*']);
        const refs = new Map(git(['for-each-ref', '--format=%(refname) %(objectname)']).toString().trim()
            .split('\n').filter(Boolean).map(line => line.split(' ')));
        const tip = refs.get(tracking);
        requireThat(tip || !refs.size, 'destination has refs but no expected branch');
        const entries = tip ? tree(git, tip) : new Map();
        const matches = entries => allowed.every(name => {
            const entry = entries.get(name), want = files.get(name);
            return entry?.mode === want.mode && git(['cat-file', 'blob', entry.oid]).equals(want.bytes);
        });
        if (mirror && tip) {
            requireThat(entries.size === allowed.length && allowed.every(name => entries.has(name)),
                'mirror main has unexpected files');
            const tags = [...refs.keys()].filter(name => name.startsWith('refs/tags/'));
            let newest;
            for (const name of tags) {
                const candidate = versionOf(name.slice('refs/tags/'.length));
                if (!newest || compareVersions(candidate, newest) > 0) newest = candidate;
            }
            requireThat(newest && git(['rev-parse', `refs/tags/v${newest}^{commit}`]).toString().trim() === tip,
                'mirror main is not the newest version tag');
            if (refs.has(ref)) {
                const tagged = tree(git, ref);
                requireThat(tagged.size === allowed.length && matches(tagged) &&
                    git(['show', '-s', '--format=%B', `${ref}^{commit}`]).toString().trim() === message.trim(),
                'mirror same version has a different tree or source SHA');
                git(['merge-base', '--is-ancestor', `${ref}^{commit}`, tip]);
                return 'unchanged';
            }
            if (compareVersions(version, newest) < 0) return 'unchanged';
        } else if (!mirror) {
            for (const [name, entry] of entries) {
                for (const generated of allowed) {
                    const actual = name.toLowerCase(), expected = generated.toLowerCase();
                    requireThat(name === generated ? entry.mode === '100644' :
                        actual !== expected && !actual.startsWith(expected + '/') && !expected.startsWith(actual + '/'),
                    'destination has a conflicting output path or mode');
                }
            }
            const existing = allowed.filter(name => entries.has(name));
            requireThat(!existing.length || existing.length === allowed.length, 'destination recipe is incomplete');
            if (existing.length) {
                const previous = recipeVersion(channel, git(['cat-file', 'blob', entries.get(allowed[0]).oid]));
                const order = compareVersions(version, previous);
                if (order < 0) return 'unchanged';
                if (order === 0) {
                    requireThat(matches(entries), 'destination same version has different bytes');
                    return 'unchanged';
                }
            }
        }
        if (tip) git(['read-tree', tip]);
        for (const name of allowed) {
            const {bytes, mode} = files.get(name);
            const oid = git(['hash-object', '-w', '--stdin'], bytes).toString().trim();
            git(['update-index', '--add', '--cacheinfo', mode, oid, name]);
        }
        const output = git(['write-tree']).toString().trim();
        const commit = git(['commit-tree', output, ...(tip ? ['-p', tip] : [])], message).toString().trim();
        git(['push', ...(mirror ? ['--atomic'] : []), remote || destination.remote,
            `${commit}:${branch}`, ...(mirror ? [`${commit}:${ref}`] : [])]);
        return 'updated';
    } catch (error) {
        if (error.stderr?.length) throw new Error(error.stderr.toString().trim());
        throw error;
    } finally {
        fs.rmSync(gitDir, {recursive: true, force: true});
    }
}

function sshCommand(key, knownHosts) {
    const quote = value => "'" + value.replaceAll("'", "'\\''") + "'";
    return 'ssh -F /dev/null -o StrictHostKeyChecking=yes -o BatchMode=yes -o IdentitiesOnly=yes' +
        ' -o ForwardAgent=no -o GlobalKnownHostsFile=/dev/null -o UpdateHostKeys=no -o HostKeyAlgorithms=ssh-ed25519' +
        ` -o ${quote('UserKnownHostsFile=' + knownHosts)} -i ${quote(key)}`;
}

function generateSrcinfo(dir, image, exec = execFileSync) {
    requireThat(/^docker\.io\/library\/archlinux@sha256:[0-9a-f]{64}$/.test(image || '') && image.trim() === image,
        'set GTM_ARCH_IMAGE to the reviewed docker.io/library/archlinux image digest');
    return exec('docker', ['run', '--rm', '--network', 'none', '--read-only', '--cap-drop=ALL',
        '--security-opt=no-new-privileges', '--user', '65534:65534', '--volume', `${dir}:/recipe:ro`,
        '--workdir', '/recipe', image, 'makepkg', '--printsrcinfo']);
}

async function main() {
    const [operation, channel] = process.argv.slice(2);
    const {REF_NAME: tag, SUMS_DIGEST: digest, RUNNER_TEMP: temp, GITHUB_SHA: eventSha, GITHUB_OUTPUT: output} = process.env;
    const apiToken = process.env.GTM_API_TOKEN;
    delete process.env.GTM_API_TOKEN; // before any child process starts
    const dir = path.join(temp, 'gtm-output');
    const source = path.resolve(__dirname, '../..');
    const destination = Object.hasOwn(DESTINATIONS, channel) ? DESTINATIONS[channel] : null;
    requireThat(destination || channel === 'winget', 'unknown distribution channel');
    if (operation === 'prepare') {
        if (channel === 'review') {
            requireThat(SHA.test(eventSha), 'invalid release source SHA');
            const [head, event] = execFileSync('git', ['-C', source, 'rev-parse', 'HEAD', `${eventSha}^{commit}`],
                {encoding: 'utf8'}).trim().split('\n');
            requireThat(head === event, 'review checkout does not match the release source SHA');
            fs.appendFileSync(output, `source_sha=${head}\n`);
        }
        const files = render(channel, tag, await releaseInputs(tag, digest, withToken(apiToken)), source);
        fs.mkdirSync(dir);
        for (const [name, {bytes, mode}] of files) {
            const target = path.join(dir, name);
            fs.mkdirSync(path.dirname(target), {recursive: true});
            fs.writeFileSync(target, bytes, {flag: 'wx', mode: parseInt(mode.slice(-3), 8)});
        }
        if (channel === 'aur') {
            fs.writeFileSync(path.join(dir, '.SRCINFO'), generateSrcinfo(dir, process.env.GTM_ARCH_IMAGE), {flag: 'wx'});
        }
    } else {
        requireThat(operation === 'push' && destination, 'unknown distribution operation');
        const key = process.env.GTM_SSH_KEY;
        delete process.env.GTM_SSH_KEY;
        requireThat(key, 'missing destination key');
        requireThat(fs.lstatSync(dir).isDirectory(), 'expected a regular output directory');
        const files = new Map(destination.files.map(name => [name, readFile(dir, name)]));
        const keyDir = fs.mkdtempSync(path.join(temp, 'gtm-key-'));
        const keyFile = path.join(keyDir, 'identity');
        try {
            fs.writeFileSync(keyFile, key.trimEnd() + '\n', {mode: 0o600, flag: 'wx'});
            const state = push(channel, tag, channel === 'review' ? process.env.GTM_SOURCE_SHA : eventSha, files, temp,
                {ssh: sshCommand(keyFile, path.join(__dirname, 'gtm_known_hosts'))});
            fs.appendFileSync(output, `state=${state}\n`);
        } finally {
            fs.rmSync(keyDir, {recursive: true, force: true});
        }
    }
}

if (require.main === module) main().catch(error => {
    console.error(error.message);
    process.exitCode = 1;
});
module.exports = {releaseInputs, render, push, sshCommand, generateSrcinfo, withToken};
