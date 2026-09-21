// The built client bundle carries no key material and no signing code: it
// only renders status and sends bounded commands. Run after `npm run build`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";

function files(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? files(path) : [path];
  });
}

const FORBIDDEN: [string, RegExp][] = [
  ["a 64-byte array (keypair file format)", /\[\s*(\d{1,3}\s*,\s*){63}\d{1,3}\s*\]/],
  ["a PEM private key", /BEGIN [A-Z ]*PRIVATE KEY/],
  ["signing vocabulary", /\b(secretKey|privateKey|keypair|signTransaction|fromSeed)\b/i],
  ["a keystore passphrase variable", /KEYSTORE_PASSPHRASE/],
];

test("the built bundle holds no key material or signing code", () => {
  const dist = new URL("../dist/", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1");
  const built = files(dist).filter((f) => f.endsWith(".js"));
  assert.ok(built.length > 0, "run `npm run build` first");
  for (const file of built) {
    const text = readFileSync(file, "utf8");
    for (const [what, pattern] of FORBIDDEN) {
      assert.ok(!pattern.test(text), `${what} in ${file}`);
    }
  }
});
