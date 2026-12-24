#!/usr/bin/env node
// Prints the highest release tag among the lines on stdin, ranked by semver precedence as the updater
// ranks versions: a pre-release (v1.2.3-rc.1) sorts below its release (v1.2.3). Non-version lines are ignored.
//
//   gh release list ... --json tagName --jq '.[].tagName' | node scripts/release/highest-release.js
'use strict';

function parse(tag) {
    const m = /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(tag);
    return m && { tag, core: [m[1], m[2], m[3]].map(BigInt), pre: m[4] ? m[4].split('.') : [] };
}

function compare(a, b) {
    for (let i = 0; i < 3; i++) if (a.core[i] !== b.core[i]) return a.core[i] < b.core[i] ? -1 : 1;
    // No pre-release ranks above any pre-release of the same version.
    if (!a.pre.length || !b.pre.length) return (a.pre.length === 0) - (b.pre.length === 0);
    for (let i = 0; i < Math.max(a.pre.length, b.pre.length); i++) {
        const x = a.pre[i];
        const y = b.pre[i];
        if (x === undefined) return -1;
        if (y === undefined) return 1;
        const nx = /^\d+$/.test(x);
        const ny = /^\d+$/.test(y);
        if (nx && ny && BigInt(x) !== BigInt(y)) return BigInt(x) < BigInt(y) ? -1 : 1;
        if (nx !== ny) return nx ? -1 : 1;
        if (!nx && x !== y) return x < y ? -1 : 1;
    }
    return 0;
}

function highest(tags) {
    return tags.map((t) => parse(t.trim())).filter(Boolean).reduce((best, v) => (!best || compare(v, best) > 0 ? v : best), null)?.tag ?? '';
}

module.exports = { compare, parse, highest };

if (require.main === module) {
    process.stdout.write(`${highest(require('fs').readFileSync(0, 'utf8').split('\n'))}\n`);
}
