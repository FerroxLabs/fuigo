import {build} from "../build.mjs";
const output = process.argv[2];
const origin = process.argv[3] ?? "http://localhost:8765";
const pins = {
  authOrigin: "https://auth.fixture.invalid", issuer: "https://auth.fixture.invalid/auth/v1",
  audience: "authenticated", publicClientKey: "fixture-public", relayURL: "wss://remote.fixture.invalid/v1/remote/ws",
  machinePeers: true
};
build(output, "test", origin, pins);
