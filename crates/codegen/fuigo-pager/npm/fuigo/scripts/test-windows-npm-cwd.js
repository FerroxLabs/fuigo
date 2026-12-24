#!/usr/bin/env node
// Windows: the launcher's `npm root -g` lookup runs npm.cmd through cmd.exe, which looks in the
// current directory before PATH. A project copy launched from a folder holding its own npm.cmd must
// not run it. Run by .github/workflows/windows-process-check.yml; elsewhere it only reports a skip.
//
//   node scripts/test-windows-npm-cwd.js
'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');
const assert = require('assert');

if (process.platform !== 'win32') {
    console.log('skip: Windows only');
    process.exit(0);
}

const { globalInstallKind } = require('../bin/fuigo-replace.js');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fuigo-npm-cwd-'));
const start = process.cwd();
try {
    // A project-local copy: package.json beside node_modules and no known npm prefix, so the
    // launcher asks npm whether this node_modules is the global one.
    const pkgBin = path.join(dir, 'proj', 'node_modules', 'fuigo', 'bin');
    fs.mkdirSync(pkgBin, { recursive: true });
    fs.writeFileSync(path.join(dir, 'proj', 'package.json'), '{}');
    fs.writeFileSync(path.join(pkgBin, '..', 'package.json'), '{"name":"fuigo","version":"9.9.9"}');
    // The launch folder holds a planted npm.cmd that leaves a marker if it ever runs.
    const launch = path.join(dir, 'launch');
    fs.mkdirSync(launch);
    const marker = path.join(dir, 'planted-npm-ran');
    fs.writeFileSync(path.join(launch, 'npm.cmd'), `@echo off\r\necho ran> "${marker}"\r\n`);
    // The npm.cmd first on PATH also leaves a marker, which proves the lookup really ran npm.
    const onPath = path.join(dir, 'path-npm');
    fs.mkdirSync(onPath);
    const pathMarker = path.join(dir, 'path-npm-ran');
    fs.writeFileSync(path.join(onPath, 'npm.cmd'), `@echo off\r\necho ran> "${pathMarker}"\r\necho C:\\nonexistent\\node_modules\r\n`);
    const pathKey = Object.keys(process.env).find((k) => k.toUpperCase() === 'PATH') || 'Path';
    process.env[pathKey] = `${onPath};${process.env[pathKey]}`;
    process.chdir(launch);
    for (const k of ['FUIGO_NPM_PREFIX', 'npm_config_prefix', 'NPM_CONFIG_PREFIX', 'PREFIX']) delete process.env[k];
    globalInstallKind(pkgBin);
    assert.ok(fs.existsSync(pathMarker), 'the lookup did not run npm at all, so this test proves nothing');
    assert.ok(!fs.existsSync(marker), 'the npm.cmd in the launch folder ran');
    console.log('ok: npm from PATH ran, the npm.cmd in the launch folder did not');
} finally {
    process.chdir(start);
    fs.rmSync(dir, { recursive: true, force: true });
}
