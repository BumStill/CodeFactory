// SPDX-License-Identifier: Apache-2.0
//
// CF-BLD-R9: the repo's own build tooling obeys the same budget as the runtime.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  DEFAULT_STALE_DAYS,
  IN_USE_MARKER,
  IN_USE_STALE_MS,
  clearInUse,
  isInUse,
  enforceBudget,
  markInUse,
  planEviction,
  planStaleReclaim,
  scanCaches,
} from "./build-cache-budget.mjs";
import {
  enforceSharedBudget,
  sharedBuildEnvironment,
  selectTargetDir,
} from "./cargo-shared.mjs";

function tempRoot(label) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `cf-budget-${label}-`));
  return dir;
}

function makeCache(root, name, bytes, { inUse = false, ageMs = 0 } = {}) {
  const dir = path.join(root, name);
  fs.mkdirSync(dir, { recursive: true });
  fs.mkdirSync(path.join(dir, "debug"), { recursive: true });
  fs.writeFileSync(path.join(dir, "debug", "blob"), Buffer.alloc(bytes, 3));
  fs.writeFileSync(path.join(dir, "blob"), Buffer.alloc(bytes, 3));
  if (ageMs > 0) {
    const when = new Date(Date.now() - ageMs);
    fs.utimesSync(path.join(dir, "blob"), when, when);
    fs.utimesSync(dir, when, when);
  }
  if (inUse) markInUse(dir);
  return dir;
}

const DAY = 24 * 60 * 60 * 1000;

test("R1: eviction is least-recently-used first and never touches an in-use cache", () => {
  const entries = [
    { path: "/c/old", bytes: 100, touched: 1_000, in_use: false },
    { path: "/c/new", bytes: 100, touched: 3_000, in_use: false },
    { path: "/c/busy", bytes: 100, touched: 500, in_use: true },
  ];
  const plan = planEviction(entries, 150);
  assert.deepEqual(
    plan.evict.map((e) => e.path),
    ["/c/old", "/c/new"],
  );
  assert.equal(plan.freed_bytes, 200);
  assert.equal(plan.kept_bytes, 100);
  assert.equal(plan.overflow_bytes, 0);
  assert.equal(plan.protected_bytes, 100);

  // Even the least-recently-used cache survives when it is the one building.
  const protectedPlan = planEviction(entries, 50);
  assert.deepEqual(
    protectedPlan.evict.map((e) => e.path),
    ["/c/old", "/c/new"],
  );
  assert.equal(protectedPlan.overflow_bytes, 50);
});

test("R2: anything idle past the stale window is reclaimable regardless of the ceiling", () => {
  const now = Date.now();
  const entries = [
    { path: "/c/legacy", bytes: 400, touched: now - 30 * DAY, in_use: false },
    { path: "/c/fresh", bytes: 400, touched: now - DAY, in_use: false },
    { path: "/c/busy", bytes: 400, touched: now - 30 * DAY, in_use: true },
  ];
  const plan = planStaleReclaim(entries, DEFAULT_STALE_DAYS, now);
  assert.deepEqual(
    plan.evict.map((e) => e.path),
    ["/c/legacy"],
  );
});

test("R8/R1/R2: a real sweep reclaims stale caches, honours the ceiling, protects in-use ones", () => {
  const root = tempRoot("sweep");
  const stale = makeCache(root, "cargo-target-legacy", 64 * 1024, { ageMs: 40 * DAY });
  const recent = makeCache(root, "cargo-target-recent", 64 * 1024, { ageMs: DAY });
  const busy = makeCache(root, "cargo-target-busy", 64 * 1024, { inUse: true, ageMs: 40 * DAY });
  const untouched = path.join(root, "src");
  fs.mkdirSync(untouched, { recursive: true });
  fs.writeFileSync(path.join(untouched, "main.rs"), "fn main() {}");

  const logFile = path.join(root, "audit", "build-cache.jsonl");
  const result = enforceBudget({
    roots: [root],
    limitBytes: 10 * 1024 ** 3,
    staleDays: 14,
    logFile,
    trigger: "test_sweep",
  });

  assert.equal(fs.existsSync(stale), false, "stale cache must be reclaimed");
  assert.equal(fs.existsSync(busy), true, "in-use cache must never be reclaimed");
  assert.equal(fs.existsSync(recent), true, "recent cache inside budget must survive");
  assert.equal(fs.existsSync(untouched), true, "the user's own source must be untouched");
  assert.ok(result.before_bytes >= 3 * 64 * 1024);

  const records = fs
    .readFileSync(logFile, "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  const record = records.find((r) => r.path === stale);
  assert.ok(record, `expected an audit record for ${stale}; got ${JSON.stringify(records)}`);
  assert.equal(record.reason, "task_ended");
  assert.equal(record.trigger, "test_sweep");
  assert.ok(record.bytes > 0);
  assert.ok(record.at_unix > 0);
  assert.equal(record.owner, path.basename(root));
});

test("R1: when only in-use caches remain the sweep reports the shortfall instead of deleting them", () => {
  const root = tempRoot("short");
  const busy = makeCache(root, "cargo-target-busy-a", 32 * 1024, { inUse: true });
  const alsoBusy = makeCache(root, "cargo-target-busy-b", 32 * 1024, { inUse: true });
  const result = enforceBudget({ roots: [root], limitBytes: 1024, staleDays: DEFAULT_STALE_DAYS, trigger: "test" });
  assert.equal(fs.existsSync(busy), true);
  assert.equal(fs.existsSync(alsoBusy), true);
  assert.ok(result.overflow_bytes > 0, "a real shortfall must be reported, not hidden");
  assert.ok(result.protected_bytes > 0);
});

test("R9: the shared cargo command enforces the budget and stops writing incremental ballast", () => {
  const env = sharedBuildEnvironment({ targetDir: "/tmp/shared-target", baseEnv: { PATH: "/bin" } });
  assert.equal(env.CARGO_TARGET_DIR, "/tmp/shared-target");
  // Incremental artifacts are keyed by worktree path, so in a cache shared by
  // many worktrees they are write-only ballast (201 GB of the 410 GB).
  assert.equal(env.CARGO_INCREMENTAL, "0");
  assert.equal(env.PATH, "/bin");

  const repoRoot = tempRoot("repo");
  const cacheRoot = path.join(repoRoot, ".codefactory-cache");
  const legacy = makeCache(cacheRoot, "cargo-target-legacy", 32 * 1024, { ageMs: 40 * DAY });
  const active = path.join(cacheRoot, "cargo-target");
  makeCache(cacheRoot, "cargo-target", 32 * 1024, { ageMs: 40 * DAY });
  const result = enforceSharedBudget({
    repoRoot,
    targetDir: active,
    env: {},
    logFile: path.join(cacheRoot, "build-cache-audit.jsonl"),
  });
  assert.equal(fs.existsSync(legacy), false, "the idle legacy cache must be reclaimed");
  assert.equal(
    fs.existsSync(active),
    true,
    "the cache this build is about to use must be kept even though it looks idle",
  );
  assert.ok(result.before_bytes > 0);
});

test("scanCaches only ever considers directories our own tooling created", () => {
  const root = tempRoot("scan");
  makeCache(root, "cargo-target-one", 4096);
  makeCache(root, ".codefactory-cache", 4096);
  fs.mkdirSync(path.join(root, "target"), { recursive: true });
  fs.mkdirSync(path.join(root, "node_modules"), { recursive: true });
  const scanned = scanCaches([root]).map((e) => path.basename(e.path)).sort();
  assert.deepEqual(scanned, [".codefactory-cache", "cargo-target-one"]);
});

test("R1: another builder finishing cannot release this process's cache", (t) => {
  const root = tempRoot("holders");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const cache = makeCache(root, "cargo-target", 16_384);
  markInUse(cache);
  const module = new URL("./build-cache-budget.mjs", import.meta.url).href;
  execFileSync(process.execPath, ["--input-type=module", "--eval", `
    import { markInUse, clearInUse } from ${JSON.stringify(module)};
    markInUse(process.argv[1]);
    clearInUse(process.argv[1]);
  `, cache], { cwd: root });

  assert.ok(isInUse(cache), "the original builder is still using the cache");
  assert.match(fs.readFileSync(path.join(cache, IN_USE_MARKER), "utf8"), /^\d+$/);
  assert.equal(enforceBudget({ roots: [root], limitBytes: 1 }).evicted_bytes, 0);
  assert.ok(fs.existsSync(path.join(cache, "blob")));
  clearInUse(cache);
  assert.equal(isInUse(cache), false);
  assert.ok(enforceBudget({ roots: [root], limitBytes: 1 }).evicted_bytes > 0);
  assert.equal(fs.existsSync(cache), false);
});

for (const stale of [false, true]) {
  test(`R1/R2: protect a new holder after scanning for ${stale ? "idle reclaim" : "budget eviction"}`, (t) => {
    const root = tempRoot("late-holder");
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const cache = makeCache(root, "cargo-target", 16_384, { ageMs: stale ? 40 * DAY : 0 });
    const logFile = path.join(root, "audit.jsonl");
    // The first root has been measured, but no removal has run yet.
    function* roots() {
      yield root;
      markInUse(cache);
    }
    const result = enforceBudget({ roots: roots(), limitBytes: 1, logFile });
    assert.ok(fs.existsSync(path.join(cache, "blob")), "a new build started after the scan");
    assert.equal(result.reclaimed_bytes + result.evicted_bytes, 0);
    assert.equal(fs.existsSync(logFile), false);
    assert.ok(result.protected_bytes > 0);
    assert.equal(result.after_bytes, result.protected_bytes);
    assert.equal(result.overflow_bytes, result.after_bytes - 1);
    clearInUse(cache);
    const idle = enforceBudget({ roots: [root], limitBytes: 1, logFile });
    assert.ok(idle.evicted_bytes > 0);
    assert.equal(fs.existsSync(cache), false);
    assert.equal(JSON.parse(fs.readFileSync(logFile, "utf8")).path, cache);
  });
}

test("R9: a builder arriving during removal must use the existing task fallback", (t) => {
  const root = tempRoot("evicting");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const cache = makeCache(root, "cargo-target", 16_384);
  const task = path.join(root, "worktree");
  let selected;
  const remove = fs.rmSync;
  t.mock.method(fs, "rmSync", (file, options) => {
    if (file === cache) {
      selected = selectTargetDir({ sharedDir: cache, worktreeRoot: task });
    }
    return remove(file, options);
  });
  const result = enforceBudget({ roots: [root], limitBytes: 1 });
  assert.ok(result.evicted_bytes > 0);
  assert.ok(selected?.degraded, "never start a build inside a directory being removed");
  assert.ok(isInUse(selected.targetDir));
  clearInUse(selected.targetDir);
});

test("R1: simultaneous sweepers remove and audit one victim only once", (t) => {
  const root = tempRoot("sweepers");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const cache = makeCache(root, "cargo-target", 16_384);
  const logFile = path.join(root, "audit.jsonl");
  const options = { roots: [root], limitBytes: 1, logFile };
  const module = new URL("./build-cache-budget.mjs", import.meta.url).href;
  let peer;
  const remove = fs.rmSync;
  t.mock.method(fs, "rmSync", (file, flags) => {
    if (file === cache) {
      peer = JSON.parse(execFileSync(process.execPath, ["--input-type=module", "--eval", `
        import { enforceBudget } from ${JSON.stringify(module)};
        console.log(JSON.stringify(enforceBudget(${JSON.stringify(options)})));
      `], { cwd: root, encoding: "utf8" }));
    }
    return remove(file, flags);
  });
  const owner = enforceBudget(options);
  assert.equal(peer.evicted_bytes, 0);
  assert.equal(owner.evicted_bytes, owner.before_bytes);
  assert.equal(fs.existsSync(cache), false);
  assert.equal(JSON.parse(fs.readFileSync(logFile, "utf8")).path, cache);
});

for (const unit of ["seconds", "milliseconds"]) {
  test(`R1: leave an existing ${unit} heartbeat owned by another builder intact`, (t) => {
    const root = tempRoot("external");
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const cache = makeCache(root, "cargo-target", 16_384);
    const marker = path.join(cache, IN_USE_MARKER);
    const beat = String(Math.floor((Date.now() - 30_000) / (unit === "seconds" ? 1000 : 1)));
    fs.writeFileSync(marker, beat);
    assert.ok(isInUse(cache));
    markInUse(cache);
    assert.equal(fs.readFileSync(marker, "utf8"), beat);
    clearInUse(cache);
    assert.equal(fs.readFileSync(marker, "utf8"), beat);
    assert.equal(enforceBudget({ roots: [root], limitBytes: 1 }).evicted_bytes, 0);
    fs.unlinkSync(marker);
    markInUse(cache);
    fs.writeFileSync(marker, beat);
    clearInUse(cache);
    assert.equal(fs.readFileSync(marker, "utf8"), beat);
  });
}

test("R1: a live wrapper outlasts its heartbeat, an exited wrapper does not", (t) => {
  const root = tempRoot("expiry");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const live = makeCache(root, "cargo-target-live", 16_384);
  const exited = makeCache(root, "cargo-target-exited", 16_384);
  markInUse(live);
  const module = new URL("./build-cache-budget.mjs", import.meta.url).href;
  execFileSync(process.execPath, ["--input-type=module", "--eval", `
    import { markInUse } from ${JSON.stringify(module)};
    markInUse(process.argv[1]);
  `, exited], { cwd: root });
  for (const cache of [live, exited]) {
    fs.writeFileSync(path.join(cache, IN_USE_MARKER), String(Date.now() - DAY));
  }
  const result = enforceBudget({ roots: [root], limitBytes: 1 });
  assert.ok(result.evicted_bytes > 0);
  assert.equal(fs.existsSync(exited), false);
  assert.ok(fs.existsSync(path.join(live, "blob")));
  clearInUse(live);
});

test("R9: refreshing an expired heartbeat never overwrites a linked file", (t) => {
  const root = tempRoot("linked-marker");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const cache = makeCache(root, "cargo-target", 16_384);
  const original = path.join(root, "fixture");
  fs.writeFileSync(original, "1");
  fs.linkSync(original, path.join(cache, IN_USE_MARKER));
  markInUse(cache);
  clearInUse(cache);
  assert.equal(fs.readFileSync(original, "utf8"), "1");
});

test("R9: ENOENT while clearing a replaced target must not hide the failure", (t) => {
  const root = tempRoot("replaced");
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const cache = makeCache(root, "cargo-target", 4096, { inUse: true });
  fs.renameSync(cache, cache + "-moved");
  fs.writeFileSync(cache, "not a directory");
  // Windows may report a missing child instead of ENOTDIR for its parent.
  t.mock.method(fs, "unlinkSync", () => {
    throw Object.assign(new Error("missing child"), { code: "ENOENT" });
  });
  assert.throws(() => clearInUse(cache));
  assert.equal(fs.readFileSync(cache, "utf8"), "not a directory");
  const intact = makeCache(root, "cargo-target-intact", 4096);
  assert.doesNotThrow(() => clearInUse(intact), "an absent pin in an intact directory is harmless");
});

for (const stale of [false, true]) {
  test(`R1/R2: use the scan clock again before ${stale ? "idle reclaim" : "budget eviction"}`, (t) => {
    const root = tempRoot("clock");
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const cache = makeCache(root, "cargo-target", 16_384);
    const beat = Date.now();
    fs.writeFileSync(path.join(cache, IN_USE_MARKER), String(beat));
    const options = { roots: [root], limitBytes: stale ? Number.MAX_SAFE_INTEGER : 1 };
    enforceBudget({ ...options, now: beat + IN_USE_STALE_MS });
    assert.ok(fs.existsSync(cache));
    const now = beat + (stale ? 40 * DAY : IN_USE_STALE_MS + 1);
    const result = enforceBudget({ ...options, now });
    assert.equal(fs.existsSync(cache), false);
    assert.ok((stale ? result.reclaimed_bytes : result.evicted_bytes) > 0);
  });
}
