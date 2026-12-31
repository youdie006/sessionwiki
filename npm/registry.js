// Whether the registry has what an install needs. `npm publish` returning means
// that the write was accepted, and `npm view` shows a version some minutes before
// its file can be had. The packages do not appear in the order they were
// published in either.
const REGISTRY = "https://registry.npmjs.org";

async function isServed(spec, get = fetch) {
  const at = spec.lastIndexOf("@");
  const name = spec.slice(0, at);
  const version = spec.slice(at + 1);
  try {
    const listed = await get(`${REGISTRY}/${name.replace("/", "%2f")}`);
    if (!listed.ok) return false;
    const tarball = (await listed.json()).versions?.[version]?.dist?.tarball;
    if (!tarball) return false;
    return (await get(tarball, { method: "HEAD" })).ok;
  } catch {
    return false;
  }
}

// Wait for all of `specs`, and return those that are not served after `patience`.
async function waitUntilServed(
  specs,
  {
    patience = 15 * 60_000,
    pause = 5_000,
    served = isServed,
    now = Date.now,
    sleep = (ms) => new Promise((done) => setTimeout(done, ms)),
  } = {}
) {
  const deadline = now() + patience;
  let left = specs;
  for (;;) {
    const here = await Promise.all(left.map((spec) => served(spec)));
    left = left.filter((_, i) => !here[i]);
    if (left.length === 0 || now() >= deadline) return left;
    await sleep(pause);
  }
}

module.exports = { isServed, waitUntilServed };
