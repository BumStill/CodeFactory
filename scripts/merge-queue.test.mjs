// M147b: the PR body is rewritable, so the merge queue falls back to the commit
// message trailer. #818 merged with `release_urgency=immediate` and a body that
// carried no `Release-Urgency:` -> no release was cut.
import { squashMessage as m147bSquash } from './merge-queue.mjs';

test('m147b: a body without the trailer still yields the commit trailer', () => {
  const { body, trailers } = m147bSquash(
    'fix: keep the urgency',
    '## Summary\n\nRewritten prose with no trailer.',
    ['fix: keep the urgency\n\nRelease-Urgency: immediate'],
  );
  assert.ok(trailers.includes('Release-Urgency: immediate'), JSON.stringify(trailers));
  assert.match(body, /Release-Urgency: immediate/);
});

test('m147b: a body that kept the trailer still wins over the commit', () => {
  const { body } = m147bSquash(
    'fix: keep the urgency',
    'Prose.\n\nRelease-Urgency: hold',
    ['fix: keep the urgency\n\nRelease-Urgency: immediate'],
  );
  assert.match(body, /Release-Urgency: hold/);
  assert.doesNotMatch(body, /Release-Urgency: immediate/);
});

function catchUpFixture(kind) {
  const candidate = pr({ mergeStateStatus: 'BEHIND' });
  const calls = { updates: [], blocks: [], merges: [], guards: 0 };
  const open = [candidate];
  const adapter = {
    ...fakeAdapter([]),
    rulesetGuard: async () => { calls.guards++; },
    listOpenPrs: async () => structuredClone(open),
    updateBranch: async (number, sha) => {
      calls.updates.push([number, sha]);
      candidate.headSha = SHA_B;
      candidate.mergeStateStatus = 'BLOCKED';
      candidate.checks = greenChecks(kind === 'stale' ? SHA_A : SHA_B);
      if (kind === 'missing') candidate.checks.shift();
      if (kind === 'queued') Object.assign(candidate.checks[0], { status: 'queued', conclusion: null });
      if (kind === 'failure') candidate.checks[0].conclusion = 'failure';
    },
    refreshPr: async () => structuredClone(candidate),
    markBlocked: async (number, reason, details) => calls.blocks.push({ number, reason, details }),
    merge: async (number, { expectedHead }) => {
      calls.merges.push([number, expectedHead]);
      open.splice(open.findIndex(p => p.number === number), 1);
      return { merged: true, sha: expectedHead };
    },
  };
  return { adapter, calls, candidate, open };
}

for (const kind of ['missing', 'queued', 'stale', 'stop', 'withdraw', 'hold', 'drift', 'rules']) {
  test(`U31 catch-up: ${kind}`, async () => {
    const { adapter, calls, candidate } = catchUpFixture(['queued', 'stale'].includes(kind) ? kind : 'missing');
    const sleeps = [];
    let stopped = false;
    const run = watchQueue(adapter, {
      maxPasses: 2, stopRequested: () => stopped,
      sleep: async ms => {
        sleeps.push(ms);
        assert.deepEqual(calls.merges, []);
        candidate.checks = greenChecks(SHA_B);
        candidate.mergeStateStatus = 'CLEAN';
        if (kind === 'stop') stopped = true;
        if (kind === 'withdraw') candidate.labels = [];
        if (kind === 'hold') candidate.labels.push(HOLD_LABEL);
        if (kind === 'drift') candidate.headSha = 'c'.repeat(40);
        if (kind === 'rules') adapter.rulesetGuard = async () => { throw new Error('rules changed'); };
      },
    });
    if (kind === 'rules') await assert.rejects(run, /rules changed/);
    else await run;
    assert.deepEqual(calls.blocks, []);
    assert.deepEqual(sleeps, [180000]);
    assert.deepEqual(calls.updates, [[1, SHA_A]]);
    assert.deepEqual(calls.merges, ['missing', 'queued', 'stale'].includes(kind) ? [[1, SHA_B]] : []);
    assert.equal(calls.guards, ['stop', 'rules'].includes(kind) ? 1 : 2);
  });
}

// 036S-QH: GitHub can accept update-branch before a read observes its result.
for (const snapshot of ['old-behind', 'old-clean', 'new-behind', 'unknown']) {
  test(`U31: ${snapshot} does not certify the combined head`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('success');
    adapter.updateBranch = async (number, sha) => {
      calls.updates.push([number, sha]);
      if (!snapshot.startsWith('old')) candidate.headSha = SHA_B;
      candidate.checks = greenChecks(candidate.headSha);
      candidate.mergeStateStatus = snapshot === 'old-clean' ? 'CLEAN'
        : snapshot === 'unknown' ? 'UNKNOWN' : 'BEHIND';
    };
    const result = await watchQueue(adapter, {
      maxPasses: 3,
      sleep: async () => {
        assert.deepEqual(calls.merges, []);
        assert.deepEqual(calls.blocks, []);
        assert.deepEqual(calls.updates, [[1, SHA_A]]);
        if (calls.guards === 2) {
          candidate.headSha = SHA_B;
          candidate.mergeStateStatus = 'CLEAN';
          candidate.checks = greenChecks(SHA_B);
        }
      },
    });
    assert.equal(result.passes, 3);
    assert.equal(calls.guards, 3);
    assert.deepEqual(calls.updates, [[1, SHA_A]]);
    assert.deepEqual(calls.merges, [[1, SHA_B]]);
  });
}

for (const action of ['timeout', 'green', 'failure', 'replaced', 'withdraw', 'hold', 'draft', 'stop']) {
  test(`U31: cached old head followed by ${action}`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('success');
    const cached = structuredClone(candidate);
    adapter.refreshPr = async () => cached;
    let stopped = false;
    const result = await watchQueue(adapter, {
      maxPasses: 3, stopRequested: () => stopped,
      sleep: async () => {
        assert.deepEqual(calls.merges, []);
        assert.deepEqual(calls.updates, [[1, SHA_A]]);
        if (action === 'timeout') {
          Object.assign(candidate, cached);
          return;
        }
        candidate.mergeStateStatus = 'CLEAN';
        if (calls.guards === 1) {
          candidate.checks = greenChecks(SHA_A); // even green checks from A cannot prove B
          return;
        }
        if (action === 'stop') stopped = true;
        if (action === 'hold') candidate.labels.push(HOLD_LABEL);
        if (action === 'draft') candidate.isDraft = true;
        if (action === 'withdraw') candidate.labels = [];
        if (action === 'replaced') candidate.headSha = SHA_C;
        candidate.checks = greenChecks(candidate.headSha);
        if (action === 'failure') candidate.checks[0].conclusion = 'failure';
      },
    });
    assert.equal(calls.guards, action === 'stop' ? 2 : 3);
    assert.deepEqual(calls.updates, [[1, SHA_A]]);
    assert.deepEqual(calls.merges, action === 'green' ? [[1, SHA_B]] : []);
    assert.deepEqual(calls.blocks.map(b => b.details.headSha), action === 'failure' ? [SHA_B] : []);
    assert.equal(Boolean(result.exhausted), action === 'timeout');
  });
}

for (const outcome of ['caught-up', 'success', 'failure', 'withdraw', 'replaced']) {
  test(`U31: another merge advances main while combined checks run (${outcome})`, async () => {
    const { adapter, calls, candidate, open } = catchUpFixture('missing');
    open.push(pr({ number: 2, readyAt: 2000 }));
    const update = adapter.updateBranch;
    const merge = adapter.merge;
    adapter.merge = async (number, options) => {
      const result = await merge(number, options);
      if (number === 2) candidate.mergeStateStatus = 'BEHIND';
      return result;
    };
    adapter.updateBranch = async (number, sha) => {
      await update(number, sha);
      if (sha === SHA_B) {
        candidate.headSha = SHA_C;
        candidate.checks = greenChecks(SHA_B); // B cannot certify C
      }
    };
    const result = await watchQueue(adapter, {
      maxPasses: 5,
      sleep: async () => {
        assert.deepEqual(calls.merges, [[2, SHA_A]]);
        if (calls.guards === 1 || outcome === 'caught-up') {
          candidate.checks = greenChecks(candidate.headSha);
          if (candidate.headSha === SHA_C) candidate.mergeStateStatus = 'CLEAN';
        } else if (calls.guards === 2) {
          // A stale listing must not resubmit A, even after B has been updated.
          Object.assign(candidate, pr({ mergeStateStatus: 'BEHIND' }));
        } else {
          const headSha = outcome === 'replaced' ? 'd'.repeat(40) : SHA_C;
          Object.assign(candidate, pr({ headSha }));
          if (outcome === 'withdraw') candidate.labels = [];
          if (outcome === 'failure') candidate.checks[0].conclusion = 'failure';
        }
      },
    });
    assert.ok(!result.exhausted, 'another merge must not strand a now-behind replacement');
    assert.deepEqual(calls.updates, [[1, SHA_A], [1, SHA_B]]);
    assert.deepEqual(calls.merges, ['caught-up', 'success'].includes(outcome) ? [[2, SHA_A], [1, SHA_C]] : [[2, SHA_A]]);
    assert.deepEqual(calls.blocks.map(b => b.details.headSha), outcome === 'failure' ? [SHA_C] : []);
    assert.equal(result.passes, outcome === 'caught-up' ? 3 : 4);
  });
}

for (const status of ['BEHIND', 'UNKNOWN']) {
  test(`U31: a failed combined check is conclusive while merge status is ${status}`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('failure');
    const update = adapter.updateBranch;
    adapter.updateBranch = async (...args) => {
      await update(...args);
      candidate.mergeStateStatus = status;
    };
    await watchQueue(adapter, { maxPasses: 2, sleep: async () => {} });
    assert.deepEqual(calls.blocks.map((b) => b.details.headSha), [SHA_B]);
    assert.deepEqual(calls.updates, [[1, SHA_A]]);
    assert.deepEqual(calls.merges, []);
  });
}

for (const status of [422, 503]) {
  test(`U31: a rejected update (${status}) is not an accepted sync`, async () => {
    const { adapter, calls, candidate, open } = catchUpFixture('success');
    // Another pending PR keeps the existing, bounded watcher alive.
    open.push(pr({ number: 2, checks: [] }));
    adapter.updateBranch = async (number, head) => {
      calls.updates.push([number, head]);
      if (calls.updates.length === 1) throw new Error(`update-branch HTTP ${status}`);
      Object.assign(candidate, pr({ headSha: SHA_C }));
    };
    const result = await watchQueue(adapter, {
      maxPasses: 3,
      sleep: async () => {
        open.splice(1);
        if (status === 422) {
          candidate.headSha = SHA_B;
          candidate.checks = greenChecks(SHA_B);
        }
      },
    });
    assert.deepEqual(calls.updates, [[1, SHA_A], [1, status === 422 ? SHA_B : SHA_A]]);
    assert.deepEqual(calls.merges, [[1, SHA_C]]);
    assert.equal(result.passes, 2);
  });
}

test('U31: a confirmed external base advance can require a second catch-up', async () => {
  const { adapter, calls, candidate } = catchUpFixture('success');
  candidate.baseRefName = 'main';
  candidate.baseRefOid = 'e'.repeat(40);
  adapter.updateBranch = async (number, head) => {
    calls.updates.push([number, head]);
    if (head === SHA_B) Object.assign(candidate, pr({ headSha: SHA_C }));
    else Object.assign(candidate, pr({ headSha: SHA_B, mergeStateStatus: 'BEHIND' }));
  };
  await watchQueue(adapter, {
    maxPasses: 3,
    sleep: async () => {
      assert.deepEqual(calls.merges, []);
      candidate.baseRefOid = 'f'.repeat(40);
    },
  });
  assert.deepEqual(calls.updates, [[1, SHA_A], [1, SHA_B]]);
  assert.deepEqual(calls.merges, [[1, SHA_C]]);
});

for (const change of ['green', 'withdraw', 'failed']) {
  test(`U31: already behind on the first refresh requires re-listing (${change})`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('success');
    candidate.baseRefName = 'main';
    candidate.baseRefOid = 'e'.repeat(40);
    adapter.updateBranch = async (number, head) => {
      calls.updates.push([number, head]);
      if (head === SHA_B) Object.assign(candidate, pr({ headSha: SHA_C }));
      else {
        Object.assign(candidate, pr({ headSha: SHA_B, mergeStateStatus: 'BEHIND' }));
        candidate.baseRefOid = 'f'.repeat(40);
      }
    };
    await watchQueue(adapter, {
      maxPasses: 3,
      sleep: async () => {
        assert.deepEqual(calls.merges, []);
        if (change === 'withdraw') candidate.labels = [];
        if (change === 'failed') candidate.checks[0].conclusion = 'failure';
      },
    });
    assert.deepEqual(calls.updates, change === 'green' ? [[1, SHA_A], [1, SHA_B]] : [[1, SHA_A]]);
    assert.deepEqual(calls.merges, change === 'green' ? [[1, SHA_C]] : []);
    assert.deepEqual(calls.blocks.map(b => b.details.headSha), change === 'failed' ? [SHA_B] : []);
  });
}

for (const change of ['removed', 'legacy', 'new-block', 'hold', 'timeout', 'replaced']) {
  test(`U31: allow a just-cleared block to disappear before checking the new head (${change})`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('success');
    candidate.labels.push(BLOCKED_LABEL_PREFIX);
    if (change === 'legacy') Object.assign(candidate, { blockedLabelAt: 100, headCommittedAt: 150 });
    else candidate.blocked = { headSha: SHA_C, at: 100 };
    let cleared = 0;
    adapter.unmarkBlocked = async () => { cleared++; }; // still cached on first read
    const result = await watchQueue(adapter, {
      maxPasses: 3,
      sleep: async () => {
        assert.deepEqual(calls.merges, []);
        candidate.mergeStateStatus = 'CLEAN';
        if (change === 'timeout') return;
        if (change === 'new-block') {
          candidate.blocked = { headSha: SHA_B, at: 200 };
          return;
        }
        if (change === 'replaced') {
          candidate.headSha = SHA_C;
          candidate.checks = greenChecks(SHA_C);
        }
        candidate.labels = change === 'hold' ? [ARM_LABEL, HOLD_LABEL] : [ARM_LABEL];
      },
    });
    assert.equal(cleared, 1);
    assert.deepEqual(calls.updates, [[1, SHA_A]]);
    assert.deepEqual(calls.merges, ['removed', 'legacy'].includes(change) ? [[1, SHA_B]] : []);
    assert.equal(Boolean(result.exhausted), change === 'timeout');
    assert.equal(result.passes, change === 'timeout' ? 3 : 2);
  });
}

for (const action of ['retarget', 'missing-base', 'update-503', 'refresh-503', 'forbidden']) {
  test(`U31: recheck the target and the current head after sync errors (${action})`, async () => {
    const { adapter, calls, candidate, open } = catchUpFixture('success');
    const unrelated = pr({ number: 2, readyAt: 2000 });
    const pending = ['retarget', 'missing-base'].includes(action);
    if (pending) unrelated.checks = [];
    open.push(unrelated);
    adapter.updateBranch = async (number, head) => {
      calls.updates.push([number, head]);
      if (pending) throw new Error('HTTP 422');
      if (action === 'forbidden') throw new Error('HTTP 403');
      if (action === 'update-503' && calls.guards === 1) throw new Error('HTTP 503');
      Object.assign(candidate, pr({ headSha: SHA_B }));
    };
    adapter.refreshPr = async () => {
      if (action === 'refresh-503') throw new Error('check-runs HTTP 503');
      return structuredClone(candidate);
    };
    const result = await watchQueue(adapter, {
      maxPasses: 3,
      sleep: async () => {
        if (pending) {
          unrelated.checks = greenChecks(SHA_A);
          Object.assign(candidate, pr({ headSha: SHA_B, baseRefName: action === 'retarget' ? 'other' : null }));
        }
      },
    });
    assert.equal(result.passes, action === 'forbidden' ? 1 : 2);
    assert.deepEqual(calls.updates, action === 'update-503' ? [[1, SHA_A], [1, SHA_A]] : [[1, SHA_A]]);
    assert.deepEqual(calls.merges, pending || action === 'forbidden' ? [[2, SHA_A]] : [[2, SHA_A], [1, SHA_B]]);
  });
}

for (const status of ['UNSTABLE', 'HAS_HOOKS']) {
  test(`U31: ${status} on the combined head still requires every mandatory check`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('missing');
    const update = adapter.updateBranch;
    adapter.updateBranch = async (...args) => {
      await update(...args);
      candidate.mergeStateStatus = status;
    };
    const result = await watchQueue(adapter, {
      maxPasses: 2,
      sleep: async () => {
        assert.deepEqual(calls.merges, []);
        candidate.checks = greenChecks(SHA_B);
        if (status === 'UNSTABLE') {
          candidate.checks.push({ name: 'optional', status: 'completed', conclusion: 'failure', headSha: SHA_B });
        }
      },
    });
    assert.deepEqual(calls.merges, [[1, SHA_B]]);
    assert.equal(result.passes, 2);
  });
}

test('U31: retargeting a PR cancels an in-flight catch-up', async () => {
  const { adapter, calls, candidate } = catchUpFixture('success');
  candidate.baseRefName = 'main';
  const update = adapter.updateBranch;
  adapter.updateBranch = async (...args) => {
    await update(...args);
    candidate.baseRefName = 'other';
    candidate.mergeStateStatus = 'CLEAN';
  };
  await runQueue(adapter);
  assert.deepEqual(calls.merges, []);
});

test('U31 catch-up: drain records the failed check and continues', async () => {
  const { adapter, calls, candidate, open } = catchUpFixture('failure');
  open.push(pr({ number: 2 }));
  const { outcomes } = await drainQueue(adapter);
  assert.deepEqual(outcomes.map(o => o.status), ['dropped', 'merged']);
  assert.deepEqual(calls.blocks[0].details, { headSha: SHA_B, checkName: candidate.checks[0].name });
  assert.ok(calls.blocks[0].reason.includes(candidate.checks[0].name));
  assert.deepEqual(calls.merges, [[2, SHA_A]]);
});

// M141: a CI completion must not require another webhook to be observed.
for (const pendingKind of ['running', 'missing', 'stale']) {
  test(`M141-R2: ${pendingKind} checks turn green without a new event`, async () => {
    const adapter = fakeAdapter([pr()]);
    adapter.rulesetGuard = async () => ({ ok: true });
    const candidate = adapter._state.get(1);
    candidate.checks = pendingKind === 'missing' ? [] : greenChecks(pendingKind === 'stale' ? SHA_B : SHA_A);
    if (pendingKind === 'running') candidate.checks[0].status = 'in_progress';
    const sleeps = [], passes = [];
    const result = await watchQueue(adapter, {
      sleep: async (ms) => { sleeps.push(ms); candidate.checks = greenChecks(SHA_A); },
      onPass: (pass) => passes.push(pass),
    });
    assert.equal(result.passes, 2);
    assert.deepEqual(sleeps, [180000]);
    assert.equal(passes.length, 2);
    assert.equal(adapter.calls.merge.length, 1);
  });
}

test('M141-R2: pending checks have a bounded budget', async () => {
  const adapter = fakeAdapter([pr({ checks: [] })]);
  adapter.rulesetGuard = async () => ({ ok: true });
  let sleeps = 0;
  const result = await watchQueue(adapter, { maxPasses: 3, sleep: async () => { sleeps++; } });
  assert.equal(result.passes, 3);
  assert.equal(result.exhausted, true);
  assert.equal(sleeps, 2);
  assert.equal(adapter.calls.merge.length, 0);
});

for (const mode of ['hold', 'unarmed', 'failed', 'dry-run', 'stop', 'withdraw']) {
  test(`M141-R2: ${mode} never bypasses the merge gates`, async () => {
    const candidate = pr();
    if (mode === 'hold') candidate.labels.push(HOLD_LABEL);
    if (mode === 'unarmed') candidate.labels = [];
    if (mode === 'failed') candidate.checks[0].conclusion = 'failure';
    if (mode === 'withdraw') candidate.checks = [];
    const adapter = fakeAdapter([candidate]);
    adapter.rulesetGuard = async () => ({ ok: true });
    let sleeps = 0;
    await watchQueue(adapter, {
      dryRun: mode === 'dry-run', stopRequested: () => mode === 'stop',
      sleep: async () => { sleeps++; adapter._state.get(1).labels = []; },
    });
    assert.equal(sleeps, mode === 'withdraw' ? 1 : 0);
    assert.equal(adapter.calls.merge.length, 0);
  });
}

test('M141-R2: trusted workflow enables bounded watch only for non-dry drains', () => {
  const workflow = readFileSync(new URL('../.github/workflows/merge-queue.yml', import.meta.url), 'utf8');
  assert.match(workflow, /drain --repo "\$GITHUB_REPOSITORY" --watch/);
  assert.match(workflow, /cancel-in-progress: false/);
  assert.match(workflow, /ref: \$\{\{ github.event.repository.default_branch \}\}/);
});

// U31 merge queue — requirement tests (CF-MQ-R1 … R7).
//
// These are pure-logic tests over synthetic PR fixtures with an injected fake
// GitHub adapter: no network, no real repository. They pin the queue semantics
// the spec requires.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';
import { createGhAdapter } from './merge-queue.mjs';

import {
  REQUIRED_CHECKS,
  ARM_LABEL,
  HOLD_LABEL,
  BLOCKED_LABEL_PREFIX,
  WAKE_LABELS,
  resolveWake,
  blockedMarker,
  latestCheckOnHead,
  evaluateEligibility,
  orderQueue,
  parseBlockedMarker,
  runQueue,
  drainQueue,
  watchQueue,
  versionBumpHandoff,
  resolveSquashSubject,
  verifyRequiredChecks,
  releaseMergedBatch,
} from './merge-queue.mjs';

// ---------------------------------------------------------------------------
// Synthetic fixtures
// ---------------------------------------------------------------------------

const SHA_A = 'a'.repeat(40);
const SHA_B = 'b'.repeat(40);
const SHA_C = 'c'.repeat(40);

function greenChecks(headSha, names = REQUIRED_CHECKS) {
  return names.map((name) => ({
    name,
    status: 'completed',
    conclusion: 'success',
    headSha,
  }));
}

function pr(overrides = {}) {
  const headSha = overrides.headSha ?? SHA_A;
  return {
    number: 1,
    title: 'fix: something',
    headRefName: 'feature/one',
    baseRefName: 'main',
    headSha,
    isDraft: false,
    labels: [ARM_LABEL],
    checks: greenChecks(headSha),
    mergeStateStatus: 'CLEAN',
    readyAt: 1000,
    commitMessages: ['fix: something'],
    ...overrides,
  };
}

// A stateful fake adapter. `behind` seeds which PRs start behind main; a merge
// moves main so the still-queued PRs become behind. `combinedFailures` maps a
// PR number to a check name that fails once the branch is updated onto the
// combined state (the R2 counter-example).
function fakeAdapter(prs, opts = {}) {
  const state = new Map(prs.map((p) => [p.number, structuredClone(p)]));
  const calls = { merge: [], update: [], blocked: [], unblocked: [] };
  const behind = new Set(opts.behind ?? []);
  const combinedFailures = opts.combinedFailures ?? {};

  return {
    calls,
    _state: state,
    async unmarkBlocked(number) {
      calls.unblocked.push(number);
      const p = state.get(number);
      if (p) p.labels = p.labels.filter((label) => label !== BLOCKED_LABEL_PREFIX);
    },
    async listOpenPrs() {
      return [...state.values()].map((p) => structuredClone(p));
    },
    async refreshPr(number) {
      return structuredClone(state.get(number));
    },
    // M120: default merged commits carry no urgency trailer.
    async commitMessage() {
      return 'fix: synthetic change';
    },
    async updateBranch(number) {
      calls.update.push(number);
      const p = state.get(number);
      // A successful catch-up creates a new commit, even for a version bump.
      p.headSha = p.headSha === SHA_A ? SHA_B : SHA_A;
      p.checks = greenChecks(p.headSha);
      const failing = combinedFailures[number];
      if (failing) {
        p.checks = greenChecks(p.headSha).map((c) =>
          c.name === failing ? { ...c, conclusion: 'failure' } : c,
        );
      }
      p.mergeStateStatus = 'CLEAN';
      behind.delete(number);
      return p.headSha;
    },
    async merge(number, { expectedHead } = {}) {
      const p = state.get(number);
      if (!p.labels.includes(ARM_LABEL)) {
        return { merged: false, reason: 'not armed for the queue' };
      }
      if (expectedHead !== p.headSha) {
        return { merged: false, reason: 'head moved since the merge was armed' };
      }
      calls.merge.push({ number, expectedHead });
      state.delete(number);
      for (const other of state.values()) other.mergeStateStatus = 'BEHIND';
      return { merged: true, sha: `merge-${number}` };
    },
    async markBlocked(number, reason, opts = {}) {
      calls.blocked.push({ number, reason, ...opts });
      state.delete(number);
    },
  };
}

// M120 — release decisions use the merged commit, never branch metadata.
for (const [name, messages, plan, expected] of [
  ['immediate', ['fix: one\n\nRelease-Urgency: immediate'], {}, 1],
  ['no trailer', ['fix: one'], {}, 0],
  ['hold batch', ['fix: one\n\nRelease-Urgency: immediate'], { hold: 1 }, 0],
  ['two immediate', ['fix: one\n\nRelease-Urgency: immediate', 'fix: two\n\nRelease-Urgency: immediate'], {}, 1],
  ['prose is not a trailer', ['fix: one\n\nRelease-Urgency: immediate\n\nNot a footer'], {}, 0],
  ['invalid urgency guards batch', ['fix: one\n\nRelease-Urgency: immediate'], { invalid_urgency: 1 }, 0],
]) {
  test(`M120-R1: ${name}`, async () => {
    const dispatches = [], comments = [];
    const merged = messages.map((message, i) => ({ number: i + 1, sha: `merged-${i}`, message }));
    const adapter = {
      async commitMessage(sha) { return merged.find((m) => m.sha === sha).message; },
      async releasePlan(sha) { assert.equal(sha, merged.at(-1).sha); return { hold: 0, invalid_urgency: 0, ...plan }; },
      async dispatchRelease(sha) { dispatches.push(sha); },
      async comment(number, body) { comments.push({ number, body }); },
    };
    await releaseMergedBatch(adapter, merged);
    assert.equal(dispatches.length, expected);
    if (expected) assert.equal(dispatches[0], merged.at(-1).sha);
    if (plan.hold || plan.invalid_urgency) assert.match(comments[0].body, /hold|guard/i);
  });
}

test('M120-R2: dispatch error comments on the PR and rejects the queue run', async () => {
  const adapter = fakeAdapter([pr()]);
  const comments = [];
  adapter.commitMessage = async () => 'fix: one\n\nRelease-Urgency: immediate';
  adapter.releasePlan = async () => ({ hold: 0, invalid_urgency: 0 });
  adapter.dispatchRelease = async () => { throw Error('synthetic dispatch denied'); };
  adapter.comment = async (number, body) => comments.push({ number, body });
  await assert.rejects(runQueue(adapter), /synthetic dispatch denied/);
  assert.equal(comments[0].number, 1);
  assert.match(comments[0].body, /dispatch.*failed.*synthetic dispatch denied/is);
});

test('M120 adapter: fetch newly merged objects before scanning a head-relative tag range', async () => {
  const calls = [];
  const adapter = createGhAdapter({ repo: 'synthetic/queue', run(args) {
    calls.push(args);
    if (args[0] === 'git' && args[1] === 'fetch') return '';
    if (args[0] === 'git' && args[1] === 'describe') {
      assert.equal(args.at(-1), SHA_C);
      return 'v1.0.0\n';
    }
    if (args[0] === 'python3') {
      assert.equal(args.at(-1), `v1.0.0..${SHA_C}`);
      return JSON.stringify({ hold: 1, invalid_urgency: 0 });
    }
    throw Error(`unexpected call ${args.join(' ')}`);
  } });
  assert.equal((await adapter.releasePlan(SHA_C)).hold, 1);
  assert.deepEqual(calls[0], ['git', 'fetch', '--tags', 'origin', 'main']);
});

test('immediate handoff: follow-up non-immediate PR dispatches successor Auto Release when unreleased immediate remains in range', async () => {
  const dispatches = [], comments = [];
  const merged = [{ number: 1350, sha: SHA_B }];
  const adapter = {
    async commitMessage() { return 'docs: archive note without immediate trailer'; },
    async releasePlan(sha) {
      assert.equal(sha, SHA_B);
      return { skip: false, slot: 'patch', immediate: 1, hold: 0, invalid_urgency: 0 };
    },
    async releaseDispatchState(sha) {
      assert.equal(sha, SHA_B);
      return { eligible: true, reason: 'ready' };
    },
    async dispatchRelease(sha) { dispatches.push(sha); },
    async comment(number, body) { comments.push({ number, body }); },
  };
  await releaseMergedBatch(adapter, merged);
  assert.deepEqual(dispatches, [SHA_B]);
  assert.equal(comments.length, 0);
});

test('immediate handoff: follow-up non-immediate PR does not dispatch when range has no unreleased immediate or is skipped/guarded', async () => {
  for (const [label, plan, expectComment] of [
    ['already tagged / no immediate', { skip: true, slot: 'none', immediate: 0, hold: 0, invalid_urgency: 0 }, false],
    ['immediate without feat/fix (skip=true)', { skip: true, slot: 'none', immediate: 1, hold: 0, invalid_urgency: 0 }, false],
    ['unreleased immediate guarded by hold', { skip: true, slot: 'patch', immediate: 1, hold: 1, invalid_urgency: 0 }, true],
    ['unreleased immediate guarded by invalid urgency', { skip: true, slot: 'patch', immediate: 1, hold: 0, invalid_urgency: 1 }, true],
  ]) {
    const dispatches = [], comments = [];
    const adapter = {
      async commitMessage() { return 'chore: follow-up commit'; },
      async releasePlan() { return plan; },
      async releaseDispatchState() { return { eligible: true, reason: 'ready' }; },
      async dispatchRelease(sha) { dispatches.push(sha); },
      async comment(number, body) { comments.push({ number, body }); },
    };
    await releaseMergedBatch(adapter, [{ number: 42, sha: SHA_B }]);
    assert.equal(dispatches.length, 0, `${label}: must not dispatch`);
    assert.equal(comments.length > 0, expectComment, `${label}: comment mismatch`);
  }
});

test('immediate handoff: deduplicates and blocks dispatch when head moved, tagged, or already in-flight for exact head', async () => {
  for (const [reason, expectComment] of [
    ['main_moved', true],
    ['already_tagged', false],
    ['already_in_flight_for_head', false],
  ]) {
    const dispatches = [], comments = [];
    const adapter = {
      async commitMessage() { return 'docs: follow-up'; },
      async releasePlan() { return { skip: false, slot: 'patch', immediate: 1, hold: 0, invalid_urgency: 0 }; },
      async releaseDispatchState() { return { eligible: false, reason, mainHead: SHA_C }; },
      async dispatchRelease(sha) { dispatches.push(sha); },
      async comment(number, body) { comments.push({ number, body }); },
    };
    await releaseMergedBatch(adapter, [{ number: 55, sha: SHA_B }]);
    assert.equal(dispatches.length, 0, `must skip dispatch when ${reason}`);
    assert.equal(comments.length > 0, expectComment, `comment expectation mismatch for ${reason}`);
    if (expectComment) {
      assert.equal(comments[0].number, 55);
      assert.match(comments[0].body, new RegExp(SHA_B));
      assert.match(comments[0].body, new RegExp(SHA_C));
    }
  }
});

test('immediate handoff: direct immediate PR also skips when plan.skip is true and comments on main_moved', async () => {
  const skippedDispatches = [];
  await releaseMergedBatch({
    async commitMessage() { return 'docs: urgent note\n\nRelease-Urgency: immediate'; },
    async releasePlan() { return { skip: true, slot: 'none', immediate: 1, hold: 0, invalid_urgency: 0 }; },
    async releaseDispatchState() { return { eligible: true, reason: 'ready' }; },
    async dispatchRelease(sha) { skippedDispatches.push(sha); },
    async comment() {},
  }, [{ number: 70, sha: SHA_A }]);
  assert.equal(skippedDispatches.length, 0);

  const movedDispatches = [], movedComments = [];
  await releaseMergedBatch({
    async commitMessage() { return 'fix: urgent\n\nRelease-Urgency: immediate'; },
    async releasePlan() { return { skip: false, slot: 'patch', immediate: 1, hold: 0, invalid_urgency: 0 }; },
    async releaseDispatchState() { return { eligible: false, reason: 'main_moved', mainHead: SHA_B }; },
    async dispatchRelease(sha) { movedDispatches.push(sha); },
    async comment(number, body) { movedComments.push({ number, body }); },
  }, [{ number: 71, sha: SHA_A }]);
  assert.equal(movedDispatches.length, 0);
  assert.equal(movedComments.length, 1);
  assert.equal(movedComments[0].number, 71);
  assert.match(movedComments[0].body, new RegExp(`${SHA_A}.*${SHA_B}`));
});

test('immediate handoff: non-immediate follow-up merge fails closed and comments when plan or state check errors', async () => {
  const comments = [];
  await assert.rejects(
    releaseMergedBatch({
      async commitMessage() { return 'docs: archive note'; },
      async releasePlan() { return { skip: false, slot: 'patch', immediate: 1, hold: 0, invalid_urgency: 0 }; },
      async releaseDispatchState() { throw Error('auto-release.yml runs response missing workflow_runs list'); },
      async dispatchRelease() { throw Error('must not dispatch'); },
      async comment(number, body) { comments.push({ number, body }); },
    }, [{ number: 88, sha: SHA_B }]),
    /missing workflow_runs list/,
  );
  assert.equal(comments.length, 1);
  assert.equal(comments[0].number, 88);
  assert.match(comments[0].body, /dispatch\/check failed/i);
});

test('immediate handoff adapter: releaseDispatchState reads live main ref, fetches tags, and deduplicates exact-head runs', async () => {
  function makeAdapter({
    refDoc = { object: { sha: SHA_B } },
    tags = '',
    runsDoc = { workflow_runs: [] },
    calls = [],
  }) {
    return createGhAdapter({
      repo: 'synthetic/queue',
      run(args) {
        calls.push(args);
        if (args[0] === 'gh' && args[1] === 'api' && args[2].endsWith('/git/ref/heads/main')) {
          return JSON.stringify(refDoc);
        }
        if (args[0] === 'git' && args[1] === 'fetch') return '';
        if (args[0] === 'git' && args[1] === 'tag') return tags;
        if (args[0] === 'gh' && args[1] === 'api' && args[2].includes('auto-release.yml/runs')) {
          return JSON.stringify(runsDoc);
        }
        throw Error(`unexpected call ${args.join(' ')}`);
      },
    });
  }

  // 1. Old head (live GitHub main already moved ahead) -> forbidden
  const moved = await makeAdapter({ refDoc: { object: { sha: SHA_C } } }).releaseDispatchState(SHA_B);
  assert.equal(moved.eligible, false);
  assert.equal(moved.reason, 'main_moved');
  assert.equal(moved.mainHead, SHA_C);

  // 2. Already has a semver tag at head (after refreshing tags) -> skip
  const tagCalls = [];
  const tagged = await makeAdapter({ tags: 'v1.221.3\n', calls: tagCalls }).releaseDispatchState(SHA_B);
  assert.equal(tagged.eligible, false);
  assert.equal(tagged.reason, 'already_tagged');
  assert.ok(tagCalls.some((c) => c[0] === 'git' && c[1] === 'fetch' && c[2] === '--tags'));

  // 3. Active Auto Release already queued/in-progress for THIS exact head -> dedup
  const dedup = await makeAdapter({
    runsDoc: { workflow_runs: [{ id: 101, head_sha: SHA_B, status: 'queued' }] },
  }).releaseDispatchState(SHA_B);
  assert.equal(dedup.eligible, false);
  assert.equal(dedup.reason, 'already_in_flight_for_head');

  // 4. Active Auto Release is for an OLDER head (SHA_A), none for SHA_B -> eligible to queue successor!
  const successor = await makeAdapter({
    runsDoc: { workflow_runs: [{ id: 100, head_sha: SHA_A, status: 'in_progress' }] },
  }).releaseDispatchState(SHA_B);
  assert.equal(successor.eligible, true);
  assert.equal(successor.reason, 'ready');

  // 5. Already-completed Auto Release on SHA_B with no tag -> eligible
  const exited = await makeAdapter({
    runsDoc: { workflow_runs: [{ id: 102, head_sha: SHA_B, status: 'completed', conclusion: 'failure' }] },
  }).releaseDispatchState(SHA_B);
  assert.equal(exited.eligible, true);

  // 6. Malformed GitHub API responses fail closed
  await assert.rejects(
    makeAdapter({ refDoc: { object: {} } }).releaseDispatchState(SHA_B),
    /missing 40-hex commit sha/,
  );
  await assert.rejects(
    makeAdapter({ runsDoc: {} }).releaseDispatchState(SHA_B),
    /missing workflow_runs list/,
  );
});

test('immediate handoff real-git: plan_release.py drives successor dispatch before tagging and suppresses after tagging', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'queue-handoff-'));
  const git = (...args) => execFileSync('git', ['-C', dir, ...args], { encoding: 'utf8' });
  const planScript = decodeURIComponent(new URL('../tools/release/plan_release.py', import.meta.url).pathname)
    .replace(/^\/([A-Za-z]:\/)/, '$1');
  try {
    git('init', '-q');
    git('config', 'user.name', 'Synthetic');
    git('config', 'user.email', 'synthetic@example.invalid');
    git('commit', '--allow-empty', '-qm', 'chore: base');
    git('tag', 'v1.0.0');
    git('commit', '--allow-empty', '-qm', 'fix: urgent fix\n\nRelease-Urgency: immediate');
    const shaA = git('rev-parse', 'HEAD').trim();
    git('commit', '--allow-empty', '-qm', 'docs: archive follow-up');
    const shaB = git('rev-parse', 'HEAD').trim();

    const makeRealAdapter = (dispatches) => ({
      async commitMessage(sha) { return git('log', '-1', '--format=%B', sha); },
      async releasePlan(sha) {
        const lastTag = git('describe', '--tags', '--abbrev=0', sha).trim();
        return JSON.parse(execFileSync('python3', [planScript, '--repo', dir, '--range', `${lastTag}..${sha}`], { encoding: 'utf8' }));
      },
      async releaseDispatchState() { return { eligible: true, reason: 'ready' }; },
      async dispatchRelease(sha) { dispatches.push(sha); },
      async comment() {},
    });

    // Before shaA is tagged: docs follow-up shaB sees unreleased immediate -> dispatches shaB.
    const beforeTag = [];
    await releaseMergedBatch(makeRealAdapter(beforeTag), [{ number: 201, sha: shaB }]);
    assert.deepEqual(beforeTag, [shaB]);

    // Once shaA is tagged v1.0.1: v1.0.1..shaB contains only docs -> must NOT dispatch shaB.
    git('tag', 'v1.0.1', shaA);
    const afterTag = [];
    await releaseMergedBatch(makeRealAdapter(afterTag), [{ number: 202, sha: shaB }]);
    assert.deepEqual(afterTag, []);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});


// ---------------------------------------------------------------------------
// CF-MQ-R1 / R2 — eligibility and ordering
// ---------------------------------------------------------------------------

test('R1: two green, armed PRs are both eligible and ordered FIFO by readiness', () => {
  const a = pr({ number: 11, readyAt: 2000 });
  const b = pr({ number: 12, readyAt: 1000 });
  const ordered = orderQueue([a, b].filter((p) => evaluateEligibility(p).eligible));
  assert.deepEqual(
    ordered.map((p) => p.number),
    [12, 11],
  );
});

test('R2/R3: a check that ran on an older base does not certify the current head', () => {
  // The GREEN checks are bound to SHA_A but the PR head already moved to SHA_B.
  const stale = pr({ headSha: SHA_B, checks: greenChecks(SHA_A) });
  const verdict = evaluateEligibility(stale);
  assert.equal(verdict.eligible, false);
  assert.match(verdict.reason, /current head/);
});

test('R1: a PR without the delivery arm marker does not enter the queue', () => {
  const verdict = evaluateEligibility(pr({ labels: [] }));
  assert.equal(verdict.eligible, false);
  assert.match(verdict.reason, /armed/);
});

test('R5: a hold label keeps a PR out of the queue without deadlocking', () => {
  const verdict = evaluateEligibility(pr({ labels: [ARM_LABEL, HOLD_LABEL] }));
  assert.equal(verdict.eligible, false);
  assert.match(verdict.reason, /hold/i);
});

// ---------------------------------------------------------------------------
// CF-MQ-R3 — the queue refuses to run on a weakened ruleset (fail closed)
// ---------------------------------------------------------------------------

function rulesetWith(contexts = REQUIRED_CHECKS, strict = true) {
  return {
    rules: [
      { type: 'deletion' },
      {
        type: 'required_status_checks',
        parameters: {
          strict_required_status_checks_policy: strict,
          required_status_checks: contexts.map((context) => ({ context, integration_id: 15368 })),
        },
      },
    ],
  };
}

test('R3: the live ruleset with all six checks and strict mode passes the guard', () => {
  assert.equal(verifyRequiredChecks(rulesetWith()).ok, true);
});

test('R3: a ruleset missing a required check fails the guard (a candidate cannot drop a check)', () => {
  const weakened = REQUIRED_CHECKS.filter((c) => c !== 'check-rust');
  const verdict = verifyRequiredChecks(rulesetWith(weakened));
  assert.equal(verdict.ok, false);
  assert.deepEqual(verdict.missing, ['check-rust']);
});

test('R3: only the owner-waivable scenario gate may be absent from the live ruleset', () => {
  const withoutGate = REQUIRED_CHECKS.filter((c) => c !== 'scenario-gate-pr');
  const verdict = verifyRequiredChecks(rulesetWith(withoutGate));
  assert.equal(verdict.ok, true);
  assert.deepEqual(verdict.missing, []);
  assert.deepEqual(verdict.waived, ['scenario-gate-pr']);
  const alsoWithoutRust = withoutGate.filter((c) => c !== 'check-rust');
  const weakened = verifyRequiredChecks(rulesetWith(alsoWithoutRust));
  assert.equal(weakened.ok, false);
  assert.deepEqual(weakened.missing, ['check-rust']);
  assert.equal(verifyRequiredChecks(rulesetWith(withoutGate, false)).ok, false);
});

test('R3: a waived check is still required on every PR the queue merges', () => {
  const checks = greenChecks(SHA_A).map((c) =>
    c.name === 'scenario-gate-pr' ? { ...c, conclusion: 'failure' } : c,
  );
  const verdict = evaluateEligibility(pr({ number: 77, checks }));
  assert.equal(verdict.eligible, false);
});

test('R3: disabling the strict up-to-date policy fails the guard (R2 would be weakened)', () => {
  const verdict = verifyRequiredChecks(rulesetWith(REQUIRED_CHECKS, false));
  assert.equal(verdict.ok, false);
  assert.equal(verdict.strict, false);
});

test('R2: a PR that conflicts with the PR ahead is dropped, not merged', async () => {
  const conflicting = pr({ number: 91, readyAt: 1, mergeStateStatus: 'DIRTY' });
  const adapter = fakeAdapter([conflicting, pr({ number: 92, readyAt: 2 })]);
  const outcomes = await runQueue(adapter, {});
  assert.equal(outcomes.find((o) => o.number === 91).status, 'dropped');
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [92],
  );
});

// ---------------------------------------------------------------------------
// CF-MQ-R1 — end-to-end ordering (two PRs green at the same time)
// ---------------------------------------------------------------------------

test('R1: two green PRs merge in order with zero manual catch-up', async () => {
  const adapter = fakeAdapter(
    [pr({ number: 21, readyAt: 1 }), pr({ number: 22, readyAt: 2 })],
    { behind: [22] }, // 22 is behind main; the queue must catch it up itself
  );
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [21, 22],
  );
  // 22 required a catch-up the queue performed itself, with no human step.
  assert.deepEqual(adapter.calls.update, [22]);
});

test('R1: three PRs in a row all merge in order', async () => {
  const adapter = fakeAdapter([
    pr({ number: 31, readyAt: 1 }),
    pr({ number: 32, readyAt: 2 }),
    pr({ number: 33, readyAt: 3 }),
  ]);
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [31, 32, 33],
  );
});

// ---------------------------------------------------------------------------
// CF-MQ-R2 — counter-example: the PR behind fails on the combined state
// ---------------------------------------------------------------------------

test('R2: the PR behind is verified on the combined state and is not merged when it fails', async () => {
  const adapter = fakeAdapter(
    [pr({ number: 41, readyAt: 1 }), pr({ number: 42, readyAt: 2 })],
    { behind: [42], combinedFailures: { 42: 'check-rust' } },
  );
  const outcomes = await runQueue(adapter, {});
  const merged = outcomes.filter((o) => o.status === 'merged').map((o) => o.number);
  assert.deepEqual(merged, [41]); // 42 never merged
  const dropped = outcomes.find((o) => o.number === 42 && o.status === 'dropped');
  assert.ok(dropped, '42 must be dropped');
  assert.match(dropped.reason, /check-rust/);
});

// ---------------------------------------------------------------------------
// CF-MQ-R4 — a failing PR leaves with a plain reason; the rest continue
// ---------------------------------------------------------------------------

test('R4: a PR with a failing required check is dropped with a plain reason and the queue continues', async () => {
  const failing = pr({ number: 51, readyAt: 1 });
  failing.checks = failing.checks.map((c) =>
    c.name === 'scenario-gate-pr' ? { ...c, conclusion: 'failure' } : c,
  );
  const adapter = fakeAdapter([failing, pr({ number: 52, readyAt: 2 })]);
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [52],
  );
  const dropped = outcomes.find((o) => o.number === 51);
  assert.equal(dropped.status, 'dropped');
  assert.match(dropped.reason, /scenario-gate-pr/);
});

// ---------------------------------------------------------------------------
// CF-MQ-R5 — release-flow compatibility
// ---------------------------------------------------------------------------

test('R5: the auto-release version-bump PR goes through the queue with no deadlock', async () => {
  const bump = pr({
    number: 61,
    title: 'chore: bump version to 1.82.11',
    readyAt: 2,
    commitMessages: ['chore: bump version to 1.82.11'],
  });
  const adapter = fakeAdapter([pr({ number: 60, readyAt: 1 }), bump], {
    behind: [61],
  });
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [60, 61],
  );
  // The merge is bound to the exact head at merge time (expected_head_sha).
  const bumpMerge = adapter.calls.merge.find((m) => m.number === 61);
  assert.equal(bumpMerge.expectedHead, SHA_B);
});

test('R5: versionBumpHandoff identifies an auto-release bump PR without a deadlock judgement', () => {
  assert.equal(versionBumpHandoff('chore: bump version to 1.82.11'), true);
  assert.equal(versionBumpHandoff('fix: a real fix'), false);
});

// ---------------------------------------------------------------------------
// CF-MQ-R6 — a stopped task must not keep merging in the background
// ---------------------------------------------------------------------------

test('R6: a stop request halts the queue before the next merge', async () => {
  let merged = 0;
  const adapter = fakeAdapter([
    pr({ number: 71, readyAt: 1 }),
    pr({ number: 72, readyAt: 2 }),
    pr({ number: 73, readyAt: 3 }),
  ]);
  const realMerge = adapter.merge.bind(adapter);
  adapter.merge = async (n, o) => {
    const r = await realMerge(n, o);
    if (r.merged) merged += 1;
    return r;
  };
  const outcomes = await runQueue(adapter, { stopRequested: () => merged >= 1 });
  assert.equal(merged, 1);
  assert.equal(outcomes.at(-1).status, 'stopped');
});

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// M94 / M78 / squash trailer regressions (synthetic GitHub client only).
// ---------------------------------------------------------------------------
function ghFixture({
  failure,
  messages = ['fix: synthetic change'],
  prBody = '',
  mergedMessage,
  blockedNumbers = [],
  commentsFor = () => [],
  eventsFor = () => [],
  headOverrides = {},
  headCommittedAt = '2026-10-17T00:00:00Z',
} = {}) {
  const calls = [];
  const postedComments = [];
  const open = new Map([1, 2].map((number) => [number, {
    number, title: 'fix: synthetic change', headRefName: `synthetic-${number}`,
    baseRefName: 'main', headRefOid: headOverrides[number] ?? String(number).repeat(40), isDraft: false,
    labels: [
      { name: ARM_LABEL },
      ...(blockedNumbers.includes(number) ? [{ name: BLOCKED_LABEL_PREFIX }] : []),
    ],
    mergeStateStatus: 'CLEAN',
  }]));
  const run = (args) => {
    calls.push(args);
    const number = Number(args[3]);
    if (args[1] === 'label') return '';
    if (args[2] === 'list') return JSON.stringify([...open.values()]);
    if (args[1] === 'api' && args[2].endsWith('/check-runs')) {
      const sha = args[2].split('/').at(-2);
      if (failure === 'checks' && sha === '1'.repeat(40)) throw Error('synthetic checks error');
      return JSON.stringify({ check_runs: greenChecks(sha).map((c) => ({
        ...c, head_sha: sha, conclusion: failure === 'label' && sha === '1'.repeat(40) ? 'failure' : 'success',
      })) });
    }
    if (args[1] === 'api' && args[2].endsWith('/comments')) {
      return JSON.stringify(commentsFor(Number(args[2].split('/')[4])).map((body, i) => ({
        body, created_at: `2026-10-17T00:0${i}:00Z`,
      })));
    }
    if (args[1] === 'api' && args[2].endsWith('/events')) {
      const n = Number(args[2].split('/')[4]);
      return JSON.stringify(eventsFor(n).map((at, i) => ({
        event: 'labeled', label: { name: BLOCKED_LABEL_PREFIX }, created_at: at, id: i,
      })));
    }
    if (args[1] === 'api' && /\/commits\/[0-9a-f]{40}$/.test(args[2])) {
      const merge = calls.findLast((a) => a[2] === 'merge');
      const message = mergedMessage ?? (merge
        ? `${merge[merge.indexOf('--subject') + 1]}\n\n${merge[merge.indexOf('--body') + 1]}`
        : 'fix: synthetic change');
      return JSON.stringify({ commit: { message, committer: { date: headCommittedAt } } });
    }
    if (args[1] === 'api' && args[2].includes('/commits')) {
      return JSON.stringify(messages.map((message) => ({ commit: { message } })));
    }
    if (args[2] === 'edit' && number === 1 && failure === 'label') throw Error('synthetic label error');
    if (args[2] === 'edit' || args[2] === 'comment') {
      if (args[2] === 'comment') postedComments.push(args.at(-1));
      return '';
    }
    if (args[2] === 'merge') {
      if (number === 1 && failure === 'merge') throw Error('synthetic merge error');
      open.delete(number);
      return '';
    }
    if (args[2] === 'view' && /^(title|title,body)$/.test(args.at(-1))) {
      return JSON.stringify({ title: 'fix: synthetic change', body: prBody });
    }
    if (args[2] === 'view') return JSON.stringify({ state: 'MERGED', mergeCommit: { oid: SHA_C } });
    if (args[0] === 'git' && args[1] === 'fetch') return '';
    if (args[0] === 'git' && args[1] === 'describe') return 'v1.0.0\n';
    if (args[0] === 'git' && args[1] === 'tag') return '';
    if (args[1] === 'api' && args[2].endsWith('/git/ref/heads/main')) {
      return JSON.stringify({ object: { sha: SHA_C } });
    }
    if (args[1] === 'api' && args[2].includes('auto-release.yml/runs')) {
      return JSON.stringify({ workflow_runs: [] });
    }
    if (args[0] === 'python3' && args[1] === 'tools/release/plan_release.py') {
      return JSON.stringify({ skip: true, slot: 'none', immediate: 0, hold: 0, invalid_urgency: 0 });
    }
    throw Error(`Unexpected synthetic gh call: ${args.join(' ')}`);
  };
  return { calls, postedComments, adapter: createGhAdapter({ repo: 'synthetic/queue', run }) };
}

for (const [name, prBody, messages, expected] of [
  ['body immediate', 'Release-Urgency: immediate', ['fix: synthetic change'], 'immediate'],
  ['body hold', 'Release-Urgency: hold', ['fix: synthetic change\n\nRelease-Urgency: immediate'], 'hold'],
  ['commit hold', 'Release-Urgency: immediate', ['fix: synthetic change\n\nRelease-Urgency: hold'], 'hold'],
  ['body conflict wins', 'Release-Urgency: invalid', ['fix: synthetic change\n\nRelease-Urgency: immediate'], 'invalid'],
  ['no urgency', '', ['fix: synthetic change'], null],
]) {
  test(`M122 R1/R4: ${name}`, async () => {
    const { adapter, calls } = ghFixture({ prBody, messages });
    await adapter.merge(1, { expectedHead: SHA_A, title: 'fix: synthetic change' });
    const merge = calls.find((a) => a[2] === 'merge');
    const body = merge[merge.indexOf('--body') + 1];
    const footer = body.trim().split(/\n\s*\n/).at(-1);
    if (expected) assert.match(footer, new RegExp(`^Release-Urgency: ${expected}$`, 'm'));
    else assert.doesNotMatch(body, /Release-Urgency:/);
    if (expected === 'immediate') {
      const dispatched = [];
      adapter.releasePlan = async () => ({ hold: 0, invalid_urgency: 0 });
      adapter.dispatchRelease = async (sha) => dispatched.push(sha);
      await releaseMergedBatch(adapter, [{ number: 1, sha: SHA_C }]);
      assert.deepEqual(dispatched, [SHA_C]);
    }
  });
}

test('M122 R2/R3: clean prose and one final footer', async () => {
  const { adapter, calls } = ghFixture({
    prBody: 'Release-Urgency: immediate',
    messages: ["fix: synthetic change\n\nfix: synthetic change\n\nMerge branch 'main' into synthetic\n\nUseful detail\n\nCo-Authored-By: Synthetic <synthetic@example.invalid>"],
  });
  await adapter.merge(1, { expectedHead: SHA_A });
  const merge = calls.find((a) => a[2] === 'merge');
  const body = merge[merge.indexOf('--body') + 1];
  assert.doesNotMatch(body, /fix: synthetic change|Merge branch/);
  assert.match(body, /Useful detail/);
  const footer = body.trim().split(/\n\s*\n/).at(-1);
  assert.match(footer, /^Release-Urgency: immediate$/m);
  assert.match(footer, /^Co-Authored-By: Synthetic/m);
});

test('M122 R2: lost merged footer comments and fails the queue run', async () => {
  const { adapter, postedComments } = ghFixture({
    prBody: 'Release-Urgency: immediate', mergedMessage: 'fix: synthetic change',
  });
  await assert.rejects(runQueue(adapter), /trailer/i);
  assert.ok(postedComments.some((body) => /trailer/i.test(body)));
});

for (const failure of ['label', 'merge', 'checks']) {
  test(`M94: synthetic gh ${failure} error on first PR does not stop second PR`, async () => {
    const { adapter, calls } = ghFixture({ failure });
    const outcomes = await runQueue(adapter, { maxIterations: 4 });
    assert.ok(outcomes.some((o) => o.number === 2 && o.status === 'merged'));
    assert.ok(outcomes.some((o) => o.number === 1 && o.status === 'error' && /synthetic/.test(o.reason)));
    assert.ok(calls.filter((a) => a[2] === 'merge' && a[3] === '1').length <= 1);
  });
}

test('M94: fixed blocked label is ensured and detailed reason is commented', async () => {
  const { adapter, calls } = ghFixture();
  await adapter.markBlocked(1, 'required check synthetic failed');
  assert.ok(calls.some((a) => a[1] === 'label' && a.includes('merge-queue: blocked')));
  const edit = calls.find((a) => a[2] === 'edit');
  assert.equal(edit.at(-1), 'merge-queue: blocked');
  assert.match(calls.find((a) => a[2] === 'comment').at(-1), /required check synthetic failed/);
});

test('M78: arming triggers only trusted default-branch queue tooling', () => {
  const workflow = readFileSync(new URL('../.github/workflows/merge-queue.yml', import.meta.url), 'utf8');
  // M126: `unlabeled` is part of the trigger because lifting `merge-queue:
  // blocked` is what makes a blocked, green PR mergeable again (2026-10-20 #768
  // sat idle 20+ min on exactly that event). Which labels drain is decided by
  // the unit-tested `wake` predicate below, not by an untested workflow `if:`.
  assert.match(workflow, /pull_request_target:\s*\n\s*types: \[labeled, unlabeled\]/);
  assert.match(workflow, /node scripts\/merge-queue\.mjs wake/);
  assert.match(workflow, /QUEUE_WAKE_LABEL: \$\{\{ github\.event\.label\.name \}\}/);
  assert.match(workflow, /--label "\$QUEUE_WAKE_LABEL"/);
  assert.doesNotMatch(workflow, /--label "\$\{\{ github\.event\.label\.name/);
  assert.match(workflow, /if: steps\.wake\.outputs\.run == 'true'/);
  assert.match(workflow, /ref: \$\{\{ github.event.repository.default_branch \}\}/);
  assert.doesNotMatch(workflow, /ref:.*(?:head|pull_request)/);
  assert.match(workflow, /schedule:/);
  assert.match(workflow, /workflow_run:/);
});

for (const [name, messages] of [
  ['single', ['fix: single\n\nRelease-Urgency: immediate\nCo-Authored-By: Synthetic <synthetic@example.invalid>']],
  ['multiple', ['fix: first\n\nRelease-Urgency: immediate', 'fix: next\n\nCo-Authored-By: Synthetic <synthetic@example.invalid>']],
  ['non-final paragraph', ['fix: footer misplaced\n\nRelease-Urgency: immediate\nCo-Authored-By: Synthetic <synthetic@example.invalid>\n\nLater prose']],
]) {
  test(`squash: ${name} trailers are final and recognized by plan_release`, async () => {
    const { adapter, calls } = ghFixture({ messages });
    await adapter.merge(1, { expectedHead: SHA_A });
    const merge = calls.find((a) => a[2] === 'merge');
    assert.ok(merge.includes('--body'));
    assert.equal(merge[merge.indexOf('--subject') + 1], 'fix: synthetic change');
    const body = merge[merge.indexOf('--body') + 1];
    const footer = body.trim().split(/\n\s*\n/).at(-1);
    assert.match(footer, /^Release-Urgency: immediate/m);
    assert.match(footer, /^Co-Authored-By: Synthetic/m);
    const dir = mkdtempSync(join(tmpdir(), 'queue-trailers-'));
    const git = (...args) => execFileSync('git', ['-C', dir, ...args], { encoding: 'utf8' });
    try {
      git('init', '-q');
      git('config', 'user.name', 'Synthetic');
      git('config', 'user.email', 'synthetic@example.invalid');
      git('commit', '--allow-empty', '-qm', 'chore: initial');
      git('commit', '--allow-empty', '-qm', `fix: synthetic change\n\n${body}`);
      const plan = JSON.parse(execFileSync('python3', [
        decodeURIComponent(new URL('../tools/release/plan_release.py', import.meta.url).pathname),
        '--repo', dir, '--range', 'HEAD~1..HEAD',
      ], { encoding: 'utf8' }));
      assert.equal(plan.immediate, 1);
      assert.equal(plan.slot, 'patch');
      assert.equal(plan.skip, false);
    } finally { rmSync(dir, { recursive: true, force: true }); }
  });
}

// Observation — the run is traceable
// ---------------------------------------------------------------------------

test('Observation: the run emits one traceable outcome per PR touched', async () => {
  const adapter = fakeAdapter(
    [pr({ number: 81, readyAt: 1 }), pr({ number: 82, readyAt: 2 })],
    { behind: [82], combinedFailures: { 82: 'check-frontend' } },
  );
  const outcomes = await runQueue(adapter, {});
  assert.equal(outcomes.filter((o) => o.number === 81)[0].status, 'merged');
  assert.equal(outcomes.filter((o) => o.number === 82)[0].status, 'dropped');
});

// ---------------------------------------------------------------------------
// M101 — a blocked PR is re-evaluated once its head moves (2026-10-17: #693
// stayed `not-eligible: already blocked` for 20 minutes after the conflict fix
// pushed a new, fully green head).
// ---------------------------------------------------------------------------

const BLOCKED = BLOCKED_LABEL_PREFIX;

// Lifting an old block never certifies the replacement commit.
for (const kind of ['recorded', 'legacy']) {
  test(`M101: ${kind} block cannot stand in for the new head's checks`, async () => {
    const candidate = pr({
      headSha: SHA_B,
      labels: [ARM_LABEL, BLOCKED],
      ...(kind === 'recorded'
        ? { blocked: { headSha: SHA_A } }
        : { blockedLabelAt: 1000, headCommittedAt: 2000 }),
    });
    for (const state of ['missing', 'stale', 'running', 'failed', 'conflict']) {
      const current = structuredClone(candidate);
      const scenario = current.checks.find((c) => c.name === 'scenario-gate-pr');
      if (state === 'missing') current.checks = current.checks.filter((c) => c !== scenario);
      if (state === 'stale') scenario.headSha = SHA_A;
      if (state === 'running') Object.assign(scenario, { status: 'in_progress', conclusion: null });
      if (state === 'failed') scenario.conclusion = 'failure';
      if (state === 'conflict') current.mergeStateStatus = 'DIRTY';
      const adapter = fakeAdapter([current]);
      const verdict = evaluateEligibility(current);
      assert.equal(verdict.eligible, false, state);
      assert.equal(verdict.terminal, ['failed', 'conflict'].includes(state), state);
      await runQueue(adapter);
      assert.deepEqual(adapter.calls.merge, [], state);
      assert.deepEqual(adapter.calls.update, [], state);
      assert.deepEqual(adapter.calls.unblocked, [], state);
    }
    const adapter = fakeAdapter([candidate]);
    await runQueue(adapter);
    assert.deepEqual(adapter.calls.unblocked, [1]);
    assert.deepEqual(adapter.calls.merge, [{ number: 1, expectedHead: SHA_B }]);
  });
}

test('M101-R2: a new head clears the queue block and the PR is evaluated again', async () => {
  const blocked = pr({
    number: 101,
    headSha: SHA_B,
    labels: [ARM_LABEL, BLOCKED],
    blocked: { headSha: SHA_A, at: 1000 },
  });
  const verdict = evaluateEligibility(blocked);
  assert.equal(verdict.eligible, true);
  assert.equal(verdict.clearedBlock, true);
  assert.match(verdict.reason, /SHA_A|aaaaaaaa|superseded|re-evaluat/i);

  const adapter = fakeAdapter([blocked]);
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(adapter.calls.unblocked, [101], 'the stale block must be removed exactly once');
  assert.ok(outcomes.some((o) => o.number === 101 && o.status === 'unblocked'));
  assert.deepEqual(
    outcomes.filter((o) => o.status === 'merged').map((o) => o.number),
    [101],
  );
});

test('M101-R2: the same blocked head stays blocked and is never retried', async () => {
  const blocked = pr({
    number: 102,
    headSha: SHA_A,
    labels: [ARM_LABEL, BLOCKED],
    blocked: { headSha: SHA_A, at: 1000 },
  });
  const verdict = evaluateEligibility(blocked);
  assert.equal(verdict.eligible, false);
  assert.equal(verdict.clearedBlock ?? false, false);
  assert.match(verdict.reason, /already blocked/i);

  const adapter = fakeAdapter([blocked]);
  const outcomes = await runQueue(adapter, {});
  assert.deepEqual(adapter.calls.merge, [], 'the same failed head must not be retried');
  assert.deepEqual(adapter.calls.blocked, [], 'the queue must not block the same head twice');
  assert.deepEqual(adapter.calls.unblocked, []);
  assert.equal(outcomes.find((o) => o.number === 102).status, 'not-eligible');
});

test('M101-R3: a legacy blocked label without a record is cleared only when the head is newer than the label', () => {
  const legacy = (extra) => pr({
    number: 103,
    headSha: SHA_B,
    labels: [ARM_LABEL, BLOCKED],
    blocked: null,
    ...extra,
  });

  const newer = evaluateEligibility(legacy({ blockedLabelAt: 1000, headCommittedAt: 2000 }));
  assert.equal(newer.eligible, true);
  assert.equal(newer.clearedBlock, true);

  const older = evaluateEligibility(legacy({ blockedLabelAt: 2000, headCommittedAt: 1000 }));
  assert.equal(older.eligible, false);
  assert.match(older.reason, /already blocked/i);

  const unknown = evaluateEligibility(legacy({ blockedLabelAt: null, headCommittedAt: null }));
  assert.equal(unknown.eligible, false, 'no timestamps must stay blocked (conservative)');
});

test('M101-R1: blocking a PR records the exact blocked head in a machine-readable marker', async () => {
  const { adapter, postedComments } = ghFixture();
  await adapter.markBlocked(1, 'conflicts with main', { headSha: SHA_A });
  const body = postedComments.at(-1);
  assert.match(body, /conflicts with main/, 'the human-readable reason is preserved');
  const record = parseBlockedMarker(body);
  assert.ok(record, 'the comment must carry a parseable marker');
  assert.equal(record.headSha, SHA_A);
  assert.equal(typeof record.at, 'number');
});

test('M101-R2: the adapter reads the recorded head back and unblocks a PR whose head moved', async () => {
  const recorded = '1'.repeat(40);
  const current = '2'.repeat(40);
  const { adapter, calls } = ghFixture({
    blockedNumbers: [1],
    headOverrides: { 1: current },
    commentsFor: (n) => (n === 1
      ? [`<!-- merge-queue:blocked head=${recorded} at=2026-10-17T00:00:00Z -->\nMerge queue dropped this PR: conflicts with main`]
      : []),
    eventsFor: () => [],
  });

  const outcomes = await runQueue(adapter, { maxIterations: 4 });
  assert.ok(outcomes.some((o) => o.number === 1 && o.status === 'unblocked'));
  assert.ok(outcomes.some((o) => o.number === 1 && o.status === 'merged'));
  const unblock = calls.find((a) => a[2] === 'edit' && a.includes('--remove-label'));
  assert.ok(unblock, 'the blocked label must be removed');
  assert.equal(unblock.at(-1), BLOCKED);
});

test('M101-R3: a legacy blocked label is unblocked when the head commit is newer than the label event', async () => {
  const { adapter, calls } = ghFixture({
    blockedNumbers: [1],
    commentsFor: () => [],
    eventsFor: () => ['2026-10-16T00:00:00Z'],
    headCommittedAt: '2026-10-17T00:00:00Z',
  });

  const outcomes = await runQueue(adapter, { maxIterations: 4 });
  assert.ok(outcomes.some((o) => o.number === 1 && o.status === 'unblocked'));
  assert.ok(calls.some((a) => a[2] === 'edit' && a.includes('--remove-label')));
});

test('M101-R3: a legacy blocked label stays blocked when the head is not newer than the label', async () => {
  const { adapter, calls } = ghFixture({
    blockedNumbers: [1],
    commentsFor: () => [],
    eventsFor: () => ['2026-10-18T00:00:00Z'],
    headCommittedAt: '2026-10-17T00:00:00Z',
  });

  const outcomes = await runQueue(adapter, { maxIterations: 4 });
  assert.equal(outcomes.find((o) => o.number === 1).status, 'not-eligible');
  assert.ok(!calls.some((a) => a[2] === 'edit' && a.includes('--remove-label')));
  assert.ok(!calls.some((a) => a[2] === 'merge' && a[3] === '1'));
});

// ---------------------------------------------------------------------------
// M114 / R8 — merging must not spend the shared user API budget
// ---------------------------------------------------------------------------

test('M114-R8a: drain exits after ONE listing when no PR is armed', async () => {
  const calls = [];
  const adapter = createGhAdapter({
    repo: 'synthetic/queue',
    run: (args) => {
      calls.push(args.join(' '));
      if (args[1] === 'pr' && args[2] === 'list') return '[]';
      throw new Error(`unexpected call: ${args.join(' ')}`);
    },
  });
  const result = await drainQueue(adapter, {});
  assert.deepEqual(result, { skipped: 'no_armed_pr', plan: [], outcomes: [] });
  assert.equal(calls.length, 1, 'the empty sweep must cost exactly one call');
  assert.ok(calls[0].includes('--label merge-queue: armed'));
});

test('M114-R8c: an unarmed open PR costs no check-runs or blocked-evidence calls', async () => {
  const calls = [];
  const adapter = createGhAdapter({
    repo: 'synthetic/queue',
    run: (args) => {
      calls.push(args.join(' '));
      if (args[1] === 'pr' && args[2] === 'list') {
        return JSON.stringify([
          { number: 1, title: 'plain', headRefName: 'b1', baseRefName: 'main', headRefOid: 's1', isDraft: false, labels: [{ name: 'some-other-label' }], mergeStateStatus: 'CLEAN' },
          { number: 2, title: 'armed', headRefName: 'b2', baseRefName: 'main', headRefOid: 's2', isDraft: false, labels: [{ name: ARM_LABEL }], mergeStateStatus: 'CLEAN' },
        ]);
      }
      if (Array.isArray(args) && args[1] === 'api' && String(args[2]).includes('/check-runs')) {
        return JSON.stringify({ check_runs: [] });
      }
      if (args[1] === 'api' && String(args[2]).includes('/rules/branches/')) {
        throw new Error('synthetic rules are unavailable');
      }
      throw new Error(`unexpected call: ${args.join(' ')}`);
    },
  });
  const prs = await adapter.listOpenPrs();
  assert.equal(prs.length, 2);
  const checkCalls = calls.filter((call) => call.includes('/check-runs'));
  assert.equal(checkCalls.length, 1, 'only the armed PR may cost a check-runs call');
  assert.ok(checkCalls[0].includes('s2'));
  assert.ok(!calls.some((call) => call.includes('/comments') || call.includes('/events')));
});

test('M114-R8b: the merge loop consumes the shared snapshot instead of listing again', async () => {
  let listCalls = 0;
  const adapter = {
    async listOpenPrs() {
      listCalls += 1;
      return [];
    },
  };
  const outcomes = await runQueue(adapter, {
    initialPrs: [
      { number: 3, title: 'draft', headRefName: 'b3', headSha: 's3', isDraft: true, labels: [], checks: [], mergeStateStatus: 'CLEAN' },
    ],
    maxIterations: 2,
  });
  assert.equal(listCalls, 0, 'plan and merge must share one listing');
  assert.equal(outcomes[0].status, 'not-eligible');
});

test('M114-R8b: merging reuses the listed title instead of another gh pr view', async () => {
  const calls = [];
  const adapter = createGhAdapter({
    repo: 'synthetic/queue',
    run: (args) => {
      calls.push(args.join(' '));
      if (args[1] === 'api' && String(args[2]).includes('/pulls/2/commits')) {
        return JSON.stringify([[{ commit: { message: 'fix: synthetic merge' } }]]);
      }
      if (args[1] === 'pr' && args[2] === 'merge') return '';
      if (args[1] === 'pr' && args[2] === 'view') {
        return JSON.stringify({ state: 'MERGED', mergeCommit: { oid: 'synthetic-sha' } });
      }
      throw new Error(`unexpected call: ${args.join(' ')}`);
    },
  });
  const result = await adapter.merge(2, { expectedHead: 's2', title: 'fix: synthetic merge', prBody: '' });
  assert.equal(result.merged, true);
  assert.ok(
    !calls.some((call) => call.includes('--json title')),
    'the title already came from the shared listing',
  );
});

// ---------------------------------------------------------------------------
// M126 — every signal that can make an armed PR mergeable must wake the queue.
// 2026-10-20 (#768): the queue's own `merge-queue: blocked` label was lifted on
// a CLEAN, armed PR and nothing woke the queue for 20+ minutes, because the
// only label trigger was `labeled` filtered to `merge-queue: armed`.
// ---------------------------------------------------------------------------
test('M126: arming wakes the queue', () => {
  assert.deepEqual(resolveWake('pull_request_target', ARM_LABEL), {
    run: true,
    reason: `queue label "${ARM_LABEL}" changed`,
  });
});

test('M126: clearing the queue block wakes the queue', () => {
  assert.equal(resolveWake('pull_request_target', BLOCKED_LABEL_PREFIX).run, true);
  assert.equal(resolveWake('pull_request_target', `${BLOCKED_LABEL_PREFIX} head=abc`).run, true);
  // Removing the block is an `unlabeled` event, the case #768 missed.
  assert.equal(WAKE_LABELS.includes(BLOCKED_LABEL_PREFIX), true);
});

test('M126: unrelated labels do not drain the queue', () => {
  assert.equal(resolveWake('pull_request_target', 'type: chore').run, false);
  assert.equal(resolveWake('pull_request_target', HOLD_LABEL).run, false);
  assert.deepEqual(resolveWake('pull_request_target', ''), {
    run: false,
    reason: 'pull_request_target without a label name',
  });
});

test('M126: scheduled and CI-completion sweeps always drain', () => {
  for (const event of ['schedule', 'workflow_run', 'workflow_dispatch']) {
    assert.equal(resolveWake(event, '').run, true, event);
  }
});

test('M126: the workflow runs the tested predicate instead of its own label filter', async () => {
  const { readFile } = await import('node:fs/promises');
  const workflow = await readFile(
    new URL('../.github/workflows/merge-queue.yml', import.meta.url),
    'utf8',
  );
  assert.match(workflow, /types: \[labeled, unlabeled\]/);
  assert.match(workflow, /node scripts\/merge-queue\.mjs wake/);
  assert.match(workflow, /QUEUE_WAKE_LABEL: \$\{\{ github\.event\.label\.name \}\}/);
  assert.match(workflow, /--label "\$QUEUE_WAKE_LABEL"/);
  assert.doesNotMatch(workflow, /--label "\$\{\{ github\.event\.label\.name/);
  assert.match(workflow, /if: steps\.wake\.outputs\.run == 'true'/);
  const jobGuard = workflow.split('drain-queue:')[1].split('steps:')[0];
  assert.ok(!/label\.name/.test(jobGuard), 'the job guard must not hardcode a label filter');
  // Trust root unchanged: the queue runs default-branch tooling, never PR code.
  assert.match(workflow, /ref: \$\{\{ github\.event\.repository\.default_branch \}\}/);
});

test('M126: the wake CLI publishes the GITHUB_OUTPUT contract', async () => {
  const { mkdtempSync, readFileSync, rmSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const { execFileSync } = await import('node:child_process');
  const dir = mkdtempSync(join(tmpdir(), 'm126-'));
  const out = join(dir, 'github_output');
  const repoRoot = new URL('..', import.meta.url);
  const run = (label) =>
    execFileSync(
      process.execPath,
      ['scripts/merge-queue.mjs', 'wake', '--event', 'pull_request_target', '--label', label],
      { env: { ...process.env, GITHUB_OUTPUT: out }, cwd: repoRoot },
    );
  try {
    run(`${BLOCKED_LABEL_PREFIX} head=abc`);
    assert.match(readFileSync(out, 'utf8'), /^run=true$/m);
    run('docs');
    assert.match(readFileSync(out, 'utf8'), /^run=false$/m);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// ---------------------------------------------------------------------------
// M127 — a re-run on the SAME head, and a block whose cause is gone
// ---------------------------------------------------------------------------
// 2026-10-20 (#769): `check-frontend` failed on the README-Update contract, the
// PR body was fixed (no commit), the same job went green on the identical head
// — and the queue still saw `failure` because it read the oldest run for that
// name. The PR then carried `merge-queue: blocked` bound to a head that was
// green, so nothing could ever clear it.

test('M127 — the newest run for a head decides, not the oldest', () => {
  const checks = [
    { name: 'check-frontend', status: 'completed', conclusion: 'failure', headSha: SHA_A, completedAt: '2026-10-20T05:12:00Z' },
    { name: 'check-frontend', status: 'completed', conclusion: 'failure', headSha: SHA_A, completedAt: '2026-10-20T05:16:00Z' },
    { name: 'check-frontend', status: 'completed', conclusion: 'success', headSha: SHA_A, completedAt: '2026-10-20T05:33:00Z' },
  ];
  assert.equal(latestCheckOnHead(checks, 'check-frontend', SHA_A).conclusion, 'success');
  // Listing order must not matter.
  assert.equal(
    latestCheckOnHead([...checks].reverse(), 'check-frontend', SHA_A).conclusion,
    'success',
  );
  const verdict = evaluateEligibility(
    pr({ checks: [...greenChecks(SHA_A).filter((c) => c.name !== 'check-frontend'), ...checks] }),
  );
  assert.equal(verdict.eligible, true, verdict.reason);
});

test('M127 — a later failure still wins over an earlier success (no wishful reading)', () => {
  const checks = [
    ...greenChecks(SHA_A).filter((c) => c.name !== 'check-frontend'),
    { name: 'check-frontend', status: 'completed', conclusion: 'success', headSha: SHA_A, completedAt: '2026-10-20T05:10:00Z' },
    { name: 'check-frontend', status: 'completed', conclusion: 'failure', headSha: SHA_A, completedAt: '2026-10-20T05:40:00Z' },
  ];
  const verdict = evaluateEligibility(pr({ checks }));
  assert.equal(verdict.eligible, false);
  assert.equal(verdict.terminal, true);
  assert.equal(verdict.failedCheck, 'check-frontend');
});

test('M127: same-head recovery keeps watching the remaining checks', async () => {
  const current = pr({
    labels: [ARM_LABEL, BLOCKED],
    blocked: { headSha: SHA_A, check: 'scenario-gate-pr' },
    checks: greenChecks(SHA_A).filter((check) => check.name !== 'check-rust'),
  });
  const adapter = { ...fakeAdapter([current]), rulesetGuard: async () => {} };
  const result = await watchQueue(adapter, {
    maxPasses: 2,
    sleep: async () => {
      assert.deepEqual(adapter.calls.merge, []);
      assert.deepEqual(adapter.calls.unblocked, []);
      adapter._state.get(1).checks = greenChecks(SHA_A);
    },
  });
  assert.equal(result.passes, 2);
  assert.deepEqual(adapter.calls.unblocked, [1]);
  assert.deepEqual(adapter.calls.merge, [{ number: 1, expectedHead: SHA_A }]);
});

for (const state of ['missing', 'stale', 'running']) {
  test(`U31: ${state} evidence cannot mask a failed check on the combined head`, async () => {
    const { adapter, calls, candidate } = catchUpFixture('success');
    const update = adapter.updateBranch;
    adapter.updateBranch = async (...args) => {
      await update(...args);
      candidate.checks.find((c) => c.name === 'scenario-gate-pr').conclusion = 'failure';
      if (state === 'missing') candidate.checks.shift();
      if (state === 'stale') candidate.checks[0].headSha = SHA_A;
      if (state === 'running') candidate.checks[0].status = 'in_progress';
      candidate.mergeStateStatus = 'UNKNOWN';
    };
    await watchQueue(adapter, { maxPasses: 2, sleep: async () => assert.fail('definitive failure') });
    assert.deepEqual(calls.merges, []);
    assert.deepEqual(calls.blocks.map(({ details }) => details), [
      { headSha: SHA_B, checkName: 'scenario-gate-pr' },
    ]);
  });
}

test('M127 — a block on the same head clears once its recorded check is green again', () => {
  const checks = [
    ...greenChecks(SHA_A).filter((c) => c.name !== 'check-frontend'),
    { name: 'check-frontend', status: 'completed', conclusion: 'failure', headSha: SHA_A, completedAt: '2026-10-20T05:16:00Z' },
    { name: 'check-frontend', status: 'completed', conclusion: 'success', headSha: SHA_A, completedAt: '2026-10-20T05:33:00Z' },
  ];
  const verdict = evaluateEligibility(
    pr({ checks, labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX], blocked: { headSha: SHA_A, at: 1, check: 'check-frontend' } }),
  );
  assert.equal(verdict.eligible, true, verdict.reason);
  assert.equal(verdict.clearedBlock, true);
  assert.match(verdict.reason, /green again on the same head/);
});

test('M127 — the same-head block survives while its check is still red or unnamed', () => {
  const checks = [
    ...greenChecks(SHA_A).filter((c) => c.name !== 'check-frontend'),
    { name: 'check-frontend', status: 'completed', conclusion: 'failure', headSha: SHA_A, completedAt: '2026-10-20T05:40:00Z' },
  ];
  const stillRed = evaluateEligibility(
    pr({ checks, labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX], blocked: { headSha: SHA_A, at: 1, check: 'check-frontend' } }),
  );
  assert.equal(stillRed.eligible, false);
  assert.equal(stillRed.terminal, false);
  const legacy = evaluateEligibility(pr({ labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX], blocked: { headSha: SHA_A, at: 1 } }));
  assert.equal(legacy.eligible, false);
  assert.match(legacy.reason, /already blocked by the queue on this head/);
});

test('M127 — the blocked marker round-trips the failing check name', () => {
  const marker = blockedMarker(SHA_A, new Date('2026-10-20T05:16:47Z'), 'check-frontend');
  const parsed = parseBlockedMarker(`Merge queue dropped this PR: x\n${marker}`);
  assert.equal(parsed.headSha, SHA_A);
  assert.equal(parsed.check, 'check-frontend');
  assert.equal(parseBlockedMarker(blockedMarker(SHA_A)).check, null);
});

test('M126 safety: recovered check cannot bypass another failed required check', () => {
  const checks = greenChecks(SHA_A).map((check) =>
    check.name === 'check-rust' ? { ...check, conclusion: 'failure' } : check,
  );
  const verdict = evaluateEligibility(pr({
    checks,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX],
    blocked: { headSha: SHA_A, check: 'check-frontend' },
  }));
  assert.equal(verdict.eligible, false);
});

test('M127 — runQueue records the failing check so the block can self-heal', async () => {
  const checks = greenChecks(SHA_A).map((c) =>
    c.name === 'check-frontend' ? { ...c, conclusion: 'failure' } : c,
  );
  const adapter = fakeAdapter([pr({ checks })]);
  await runQueue(adapter, {});
  assert.equal(adapter.calls.blocked.length, 1);
  assert.equal(adapter.calls.blocked[0].checkName, 'check-frontend');
});

// ---------------------------------------------------------------------------
// M147: a stale PR title must not relabel the whole release batch
// ---------------------------------------------------------------------------

test('M147: a PR title copied from an already-merged base commit yields to the PR own subject', () => {
  const base = ['chore: bump version to 1.91.15 (#820)', 'fix(chat): 准入栈帧装箱'];
  assert.equal(
    resolveSquashSubject(
      'chore: bump version to 1.91.15 (#820)',
      ['M146: 回退 scenario-registry 改动\n\nbody'],
      base,
    ),
    'M146: 回退 scenario-registry 改动',
  );
});

test('M147: a genuine version-bump title is kept even when the base tip shares it', () => {
  // Corrected expectation: once the PR-number suffix is normalised away the
  // candidate and the newest own subject are both stale, and M147 must keep
  // the candidate rather than substitute the already-merged subject.
  assert.equal(
    resolveSquashSubject('chore: bump version to 1.91.15', ['chore: bump version to 1.91.15'],
      ['chore: bump version to 1.91.15 (#820)']),
    'chore: bump version to 1.91.15',
  );
});

test('M147: an accurate PR title is never rewritten', () => {
  const base = ['chore: bump version to 1.91.15 (#820)'];
  assert.equal(
    resolveSquashSubject('fix(chat): 收尾回填与唤醒准入', ['wip: 中间提交'], base),
    'fix(chat): 收尾回填与唤醒准入',
  );
});

test('M147: several PR commits pick the newest non-stale subject', () => {
  const base = ['chore: bump version to 1.91.15 (#820)'];
  assert.equal(
    resolveSquashSubject(
      'chore: bump version to 1.91.15 (#820)',
      ['docs: 记录规格', 'fix(chat): 真正的修复'],
      base,
    ),
    'fix(chat): 真正的修复',
  );
});

test('M147: with no better subject the candidate is kept instead of inventing one', () => {
  assert.equal(
    resolveSquashSubject('chore: bump version to 1.91.15 (#820)',
      ['chore: bump version to 1.91.15 (#820)'], ['chore: bump version to 1.91.15 (#820)']),
    'chore: bump version to 1.91.15 (#820)',
  );
  assert.equal(resolveSquashSubject('', [], []), 'fix: synthetic change');
});

// ---------------------------------------------------------------------------
// Required-check workflow_run wake coverage & recovery scenarios
// ---------------------------------------------------------------------------

function parseWorkflowRunWorkflows(workflowText) {
  const lines = workflowText.split(/\r?\n/);
  const start = lines.findIndex((line) => /^\s*workflow_run:\s*$/.test(line));
  assert.notEqual(start, -1, 'merge-queue.yml must declare a workflow_run trigger');
  const triggerIndent = lines[start].match(/^(\s*)/)[1].length;
  for (let i = start + 1; i < lines.length; i++) {
    const line = lines[i];
    if (!line.trim() || /^\s*#/.test(line)) continue;
    const indent = line.match(/^(\s*)/)[1].length;
    if (indent <= triggerIndent) break;
    const inline = line.match(/^\s*workflows:\s*\[([^\]]*)\]\s*$/);
    if (inline) {
      return inline[1]
        .split(',')
        .map((item) => item.trim().replace(/^['"]|['"]$/g, ''))
        .filter(Boolean);
    }
    if (/^\s*workflows:\s*$/.test(line)) {
      const listIndent = indent;
      const items = [];
      for (let j = i + 1; j < lines.length; j++) {
        const sub = lines[j];
        if (!sub.trim() || /^\s*#/.test(sub)) continue;
        const subIndent = sub.match(/^(\s*)/)[1].length;
        if (subIndent <= listIndent) break;
        const entry = sub.match(/^\s*-\s*(.+?)\s*$/);
        if (entry) items.push(entry[1].replace(/^['"]|['"]$/g, ''));
      }
      return items;
    }
  }
  return [];
}

test('merge-queue workflow_run subscribes to every workflow producing a required ruleset check', () => {
  const ruleset = JSON.parse(
    readFileSync(new URL('../.github/rulesets/main.json', import.meta.url), 'utf8'),
  );
  const reqRule = ruleset.ruleset.rules.find((r) => r.type === 'required_status_checks');
  assert.equal(reqRule.parameters.strict_required_status_checks_policy, true);
  const requiredContexts = reqRule.parameters.required_status_checks.map((c) => c.context).sort();
  assert.deepEqual(requiredContexts, [...REQUIRED_CHECKS].sort(), 'all six required checks must match ruleset');

  // Map every required check context to the workflow file that defines its job.
  const workflowFiles = [
    '../.github/workflows/ci.yml',
    '../.github/workflows/governance-baseline.yml',
    '../.github/workflows/scenario-gate.yml',
    '../.github/workflows/lock-independent-desktop-acceptance.yml',
  ];
  const expectedWorkflows = new Set();
  for (const context of requiredContexts) {
    let matchedName = null;
    for (const rel of workflowFiles) {
      const text = readFileSync(new URL(rel, import.meta.url), 'utf8');
      const nameMatch = text.match(/^name:\s*(.+?)\s*$/m);
      const jobPattern = new RegExp(`^  ${context.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}:\\s*$`, 'm');
      if (nameMatch && jobPattern.test(text)) {
        matchedName = nameMatch[1].replace(/^['"]|['"]$/g, '');
        break;
      }
    }
    assert.ok(matchedName, `required check "${context}" must map to a known workflow`);
    expectedWorkflows.add(matchedName);
  }

  const mergeQueueYml = readFileSync(new URL('../.github/workflows/merge-queue.yml', import.meta.url), 'utf8');
  const subscribed = new Set(parseWorkflowRunWorkflows(mergeQueueYml));
  for (const wfName of expectedWorkflows) {
    assert.ok(
      subscribed.has(wfName),
      `merge-queue.yml workflow_run.workflows must include "${wfName}" (got: ${[...subscribed].join(', ')})`,
    );
  }
  assert.ok(
    subscribed.has('Lock-independent Desktop Acceptance'),
    'Mac desktop check recovery must wake merge-queue via workflow_run',
  );
  assert.match(mergeQueueYml, /workflow_run:[\s\S]*?types:\s*\[completed\]/);
});

test('desktop check recovery wakes queue: same-head recovery, head-change, real failure, hold, sequential order, and duplicate events', async () => {
  // 1. workflow_run event always wakes the queue.
  assert.equal(resolveWake('workflow_run', '').run, true);

  // 2. Same-head recovery: remote-real-app-gui cancelled then rerun green on SHA_A -> unblock + merge once.
  const recoveredChecks = [
    ...greenChecks(SHA_A).filter((c) => c.name !== 'remote-real-app-gui'),
    { name: 'remote-real-app-gui', status: 'completed', conclusion: 'cancelled', headSha: SHA_A, completedAt: '2026-12-26T06:50:00Z' },
    { name: 'remote-real-app-gui', status: 'completed', conclusion: 'success', headSha: SHA_A, completedAt: '2026-12-26T07:05:54Z' },
  ];
  const sameHeadPr = pr({
    number: 1329,
    headSha: SHA_A,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX],
    blocked: { headSha: SHA_A, at: Date.parse('2026-12-26T06:51:00Z'), check: 'remote-real-app-gui' },
    checks: recoveredChecks,
  });
  const adapter1 = fakeAdapter([sameHeadPr]);
  await runQueue(adapter1, {});
  assert.deepEqual(adapter1.calls.unblocked, [1329]);
  assert.deepEqual(adapter1.calls.merge.map((m) => [m.number, m.expectedHead]), [[1329, SHA_A]]);

  // 3. Duplicate workflow_run event on the same state after merge -> zero extra merges/unblocks/blocks.
  await runQueue(adapter1, {});
  assert.equal(adapter1.calls.merge.length, 1);
  assert.equal(adapter1.calls.unblocked.length, 1);
  assert.equal(adapter1.calls.blocked.length, 0);

  // 4. Sequential merge preserved: recovered #1329 merges first, then #1335 updates onto new main and merges second.
  const followerPr = pr({
    number: 1335,
    headSha: SHA_A,
    labels: [ARM_LABEL],
    checks: greenChecks(SHA_A),
  });
  const adapterSeq = fakeAdapter([sameHeadPr, followerPr]);
  await runQueue(adapterSeq, {});
  assert.deepEqual(adapterSeq.calls.unblocked, [1329]);
  assert.deepEqual(adapterSeq.calls.update, [1335]);
  assert.deepEqual(
    adapterSeq.calls.merge.map((m) => [m.number, m.expectedHead]),
    [[1329, SHA_A], [1335, SHA_B]],
  );

  // 5. Head changed after block: old SHA_A never merged; pending SHA_B waits, green SHA_B unblocks & merges with SHA_B.
  const headChangedPending = pr({
    number: 1330,
    headSha: SHA_B,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX],
    blocked: { headSha: SHA_A, at: Date.parse('2026-12-26T06:51:00Z'), check: 'remote-real-app-gui' },
    checks: greenChecks(SHA_B).map((c) =>
      c.name === 'remote-real-app-gui' ? { ...c, status: 'in_progress', conclusion: null } : c,
    ),
  });
  const adapterHeadPending = fakeAdapter([headChangedPending]);
  await runQueue(adapterHeadPending, {});
  assert.equal(adapterHeadPending.calls.merge.length, 0);
  assert.equal(adapterHeadPending.calls.blocked.length, 0);

  const headChangedGreen = pr({
    number: 1330,
    headSha: SHA_B,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX],
    blocked: { headSha: SHA_A, at: Date.parse('2026-12-26T06:51:00Z'), check: 'remote-real-app-gui' },
    checks: greenChecks(SHA_B),
  });
  const adapterHeadGreen = fakeAdapter([headChangedGreen]);
  await runQueue(adapterHeadGreen, {});
  assert.deepEqual(adapterHeadGreen.calls.unblocked, [1330]);
  assert.deepEqual(adapterHeadGreen.calls.merge.map((m) => [m.number, m.expectedHead]), [[1330, SHA_B]]);

  // 6. Real failure on remote-real-app-gui -> remains blocked and never merges.
  const realFailurePr = pr({
    number: 1331,
    headSha: SHA_A,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX],
    blocked: { headSha: SHA_A, at: Date.parse('2026-12-26T06:51:00Z'), check: 'remote-real-app-gui' },
    checks: greenChecks(SHA_A).map((c) =>
      c.name === 'remote-real-app-gui' ? { ...c, conclusion: 'failure' } : c,
    ),
  });
  const adapterFail = fakeAdapter([realFailurePr]);
  await runQueue(adapterFail, {});
  assert.equal(adapterFail.calls.merge.length, 0);
  assert.equal(adapterFail.calls.unblocked.length, 0);
  assert.equal(adapterFail.calls.blocked.length, 0);

  // 7. Hold label overrides recovery -> never unblocks or merges even when all 6 checks are green.
  const heldPr = pr({
    number: 1332,
    headSha: SHA_A,
    labels: [ARM_LABEL, BLOCKED_LABEL_PREFIX, HOLD_LABEL],
    blocked: { headSha: SHA_A, at: Date.parse('2026-12-26T06:51:00Z'), check: 'remote-real-app-gui' },
    checks: recoveredChecks,
  });
  const adapterHold = fakeAdapter([heldPr]);
  await runQueue(adapterHold, {});
  assert.equal(adapterHold.calls.merge.length, 0);
  assert.equal(adapterHold.calls.unblocked.length, 0);
  assert.equal(adapterHold.calls.blocked.length, 0);
});
