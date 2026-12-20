import {execFileSync} from "node:child_process";
import {createHash} from "node:crypto";
import {cpSync, mkdirSync, readFileSync, readdirSync, writeFileSync} from "node:fs";
import {stripTypeScriptTypes} from "node:module";
import {join, resolve} from "node:path";
import {fileURLToPath, pathToFileURL} from "node:url";

const root = fileURLToPath(new URL(".", import.meta.url));
// R-388: verified Auth settings and the released relay are added after their witnesses.
// W-XPEER: the machine recovery control stays off until X3 turns machine peers on.
const production = {authOrigin: "", issuer: "", audience: "", publicClientKey: "", relayURL: "", machinePeers: false};
const scripts = ["index.html", "remote.css", "manifest.webmanifest"];

export function build(output, version, pageOrigin, pins = production) {
  const page = new URL(pageOrigin);
  if (page.origin !== pageOrigin || page.protocol !== "https:" && page.hostname !== "localhost" ||
    pins === production && (page.protocol !== "https:" || page.port)) throw Error("Set the exact Remote page origin.");
  if (!/^[\w.-]+$/.test(version)) throw Error("Set the release version.");
  const site = join(resolve(output), "site");
  mkdirSync(site, {recursive: true});
  if (readdirSync(site).length) throw Error("Use an empty build directory.");
  for (const file of scripts) cpSync(join(root, file), join(site, file));
  writeFileSync(join(site, "icon.png"), Buffer.from(readFileSync(join(root, "icon.png.b64"), "ascii"), "base64"));
  const compile = (directory, file) => {
    const source = readFileSync(join(root, directory, file), "utf8");
    const target = directory === "vendor" ? join(site, "vendor") : site;
    mkdirSync(target, {recursive: true});
    writeFileSync(join(target, file.replace(/\.ts$/, ".js")), stripTypeScriptTypes(source, {mode: "transform"}));
  };
  const expected = readFileSync(join(root, "vendor/qr.sha256"), "utf8").split(" ")[0];
  const actual = createHash("sha256").update(readFileSync(join(root, "vendor/qr.ts"))).digest("hex");
  if (actual !== expected) throw Error("QR source does not match its pin.");
  compile("vendor", "qr.ts");
  for (const file of readdirSync(join(root, "src")).filter(file => file.endsWith(".ts") && !file.endsWith(".d.ts"))) compile("src", file);
  writeFileSync(join(site, "config.js"), Object.entries({...pins, machinePeers: pins.machinePeers === true, pageOrigin, version})
    .map(([name, value]) => `export const ${name} = ${JSON.stringify(value)};\n`).join(""));
  const relay = pins.relayURL ? new URL(pins.relayURL) : undefined;
  const connect = ["'self'", relay?.origin, relay && "https://" + relay.host, pins.authOrigin].filter(Boolean).join(" ");
  writeFileSync(join(site, "_headers"), [
    "/*", "  Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; " +
      "manifest-src 'self'; connect-src " + connect + "; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    "  X-Frame-Options: DENY", "  Referrer-Policy: no-referrer", "  Cache-Control: no-cache", ""
  ].join("\n"));
  const archive = "fuigo-remote-" + version + ".tar.gz";
  const tar = execFileSync("tar", ["--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner",
    "--mode=u+rw,go+rX,go-w", "--format=ustar", "-C", site, "-cf", "-", "."]);
  const bundle = execFileSync("gzip", ["-n", "-9"], {input: tar});
  const digest = createHash("sha256").update(bundle).digest("hex");
  writeFileSync(join(output, archive), bundle);
  writeFileSync(join(output, archive + ".sha256"), digest + "  " + archive + "\n");
  writeFileSync(join(site, "bundle.sha256"), digest + "\n");
  return {site, archive, digest};
}

if (import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const [, , output, version] = process.argv;
  build(output, version, process.env.FUIGO_REMOTE_PAGE_ORIGIN);
}
