// Signs a release for the exe's self-updater. No dependencies, node's own crypto does ed25519.
//   node release.mjs keygen                      once: makes ~/.chatcord/updater.key (BACK IT UP, losing it = installed apps can't update) + updater.pub
//   node release.mjs sign <exe> [outdir]         signs the exe at the version in Cargo.toml; writes outdir/Chatcord.exe + outdir/latest.json (upload both to a GitHub Release)
import { createPrivateKey, createPublicKey, generateKeyPairSync, sign } from "node:crypto";
import { readFileSync, writeFileSync, mkdirSync, existsSync, copyFileSync } from "node:fs";
import { homedir } from "node:os"; import { join, dirname } from "node:path"; import { fileURLToPath } from "node:url";
const here = dirname(fileURLToPath(import.meta.url)), keyFile = join(homedir(), ".chatcord", "updater.key");
const [cmd, exe, out = "release-out"] = process.argv.slice(2);
if (cmd == "keygen") {
  if (existsSync(keyFile)) { console.log("key already exists:", keyFile); process.exit(1) }
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  mkdirSync(dirname(keyFile), { recursive: true }); writeFileSync(keyFile, privateKey.export({ type: "pkcs8", format: "pem" }), { mode: 0o600 });
  writeFileSync(join(here, "updater.pub"), publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("hex"));
  console.log("key written to", keyFile, "- back it up somewhere safe; public half is in updater.pub (rebuild the exe after this)");
} else if (cmd == "sign" && exe) {
  const version = process.env.VERSION || readFileSync(join(here, "Cargo.toml"), "utf8").match(/^version\s*=\s*"([^"]+)"/m)[1], repo = readFileSync(join(here, "updater.repo"), "utf8").trim();
  const bytes = readFileSync(exe), key = createPrivateKey(readFileSync(keyFile));
  const sig = sign(null, Buffer.concat([Buffer.from(`chatcord-update\n${version}\n`), bytes]), key).toString("base64"); // the version is signed too, so an old exe can't be replayed as "new"
  if (createPublicKey(key).export({ type: "spki", format: "der" }).subarray(-32).toString("hex") != readFileSync(join(here, "updater.pub"), "utf8").trim()) throw "updater.pub doesn't match the signing key: this exe would refuse its own updates";
  mkdirSync(out, { recursive: true }); copyFileSync(exe, join(out, "Chatcord.exe"));
  writeFileSync(join(out, "latest.json"), JSON.stringify({ version, size: bytes.length, url: `https://github.com/${repo}/releases/download/v${version}/Chatcord.exe`, sig }, null, 2));
  console.log(`signed v${version} -> ${out}/ . Create a GitHub release tagged v${version} and attach both files.`);
} else console.log("usage: node release.mjs keygen | sign <exe> [outdir]");
