// Run with `node --test npm/**/*.test.mjs`.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

// npm leaves an optional package out without an error when it cannot get it.
test("without its platform package the launcher says to install again", () => {
  const dir = mkdtempSync(join(tmpdir(), "sessionwiki-launcher-"));
  try {
    cpSync(dirname(fileURLToPath(import.meta.url)), join(dir, "bin"), { recursive: true });
    const as = (platform, arch) => {
      const set = `for (const [k, v] of [["platform", "${platform}"], ["arch", "${arch}"]])
        Object.defineProperty(process, k, { value: v });
        require(${JSON.stringify(join(dir, "bin", "sessionwiki.js"))});`;
      return spawnSync(process.execPath, ["-e", set], { encoding: "utf8" });
    };
    const missing = as("darwin", "arm64");
    assert.equal(missing.status, 1);
    assert.match(missing.stderr, /npm install -g @youdie006\/sessionwiki@latest/);
    assert.doesNotMatch(missing.stderr, /no prebuilt binary/);
    const unknown = as("freebsd", "x64");
    assert.equal(unknown.status, 1);
    assert.match(unknown.stderr, /no prebuilt binary for freebsd x64/);
    assert.match(unknown.stderr, /cargo install sessionwiki/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
