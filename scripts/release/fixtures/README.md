# npm missing-version fixtures

- `npm-11-e404.json` retains the JSON error envelope and fields identified
  in the npm 11.19.0 source review. The version in the message is a fixture.
  [npm 11.19.0 display](https://github.com/npm/cli/blob/v11.19.0/lib/utils/display.js)
  [npm 11.19.0 error formatting](https://github.com/npm/cli/blob/v11.19.0/lib/utils/error-message.js)
- `npm-12-e404.json` and `npm-12-e404.stderr` are stdout and the first two
  stderr lines from `npx npm@12.2.3 view --json fuigo@0.0.0-nope version`
  on 2026-12-14 (exit 1). Both streams report E404. The remaining stderr
  contained more `npm error 404` lines.
