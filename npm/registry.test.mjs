// Run with `node --test npm/**/*.test.mjs`.
import assert from "node:assert/strict";
import { test } from "node:test";

import { isServed, waitUntilServed } from "./registry.js";

const SPEC = "@youdie006/sessionwiki-darwin-arm64@0.35.6";
const FILE = "https://registry.npmjs.org/@youdie006/sessionwiki-darwin-arm64/-/file-0.35.6.tgz";

// A registry that lists `versions` and answers the request for a file with `status`.
function registry(versions, status) {
  const asked = [];
  const get = async (url) => {
    asked.push(url);
    if (url === FILE) return { ok: status === 200 };
    const listed = versions.map((v) => [v, { dist: { tarball: FILE } }]);
    return { ok: true, json: async () => ({ versions: Object.fromEntries(listed) }) };
  };
  return { asked, get };
}

test("a version whose file is not there yet is not served, although it is listed", async () => {
  // 0.35.6 was listed for five minutes while its file answered 404. npm left the
  // package out without an error, and the command had no binary.
  assert.equal(await isServed(SPEC, registry(["0.35.6"], 404).get), false);
  assert.equal(await isServed(SPEC, registry(["0.35.5"], 200).get), false);
  const { asked, get } = registry(["0.35.5", "0.35.6"], 200);
  assert.equal(await isServed(SPEC, get), true);
  assert.deepEqual(asked, [
    "https://registry.npmjs.org/@youdie006%2fsessionwiki-darwin-arm64",
    FILE,
  ]);
});

test("a registry that does not answer serves nothing", async () => {
  const broken = async () => {
    throw new Error("no network");
  };
  assert.equal(await isServed(SPEC, broken), false);
  assert.equal(await isServed(SPEC, async () => ({ ok: false })), false);
});

test("it waits for each package, and names those that did not come in time", async () => {
  let clock = 0;
  const comes = { a: 0, b: 40, c: 1_000 };
  const options = {
    served: async (spec) => clock >= comes[spec],
    sleep: async (ms) => {
      clock += ms;
    },
    now: () => clock,
    pause: 10,
  };
  assert.deepEqual(await waitUntilServed(["a", "b"], { ...options, patience: 100 }), []);
  assert.equal(clock, 40);
  assert.deepEqual(await waitUntilServed(["a", "c", "b"], { ...options, patience: 100 }), ["c"]);
  assert.equal(clock, 140);
});
