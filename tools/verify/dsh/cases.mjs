// Offline contract tests. No account, external model, tool, agent or operating-system worker.
import assert from 'node:assert/strict'
import { PassThrough } from 'node:stream'
import { Engine, MemoryRepositories } from './superagent/src/core/index.js'
import { idleWatchdog, timeoutOf } from './harness/packages/util/timeout/src/index.js'
import { JsonRpcLineTransport } from './harness/packages/sdk/protocol/src/transport.js'

const repo = new MemoryRepositories()
const requests = [], starts = [], stops = [], deliveries = []
const notifications = new Map()
let time = 0
const router = new Engine({
  repo, now: () => new Date(++time * 1000).toISOString(),
  scope: { scope: () => ({ listened: true, observed: false }) },
  policy: () => ({
    version: 'fixture', paused: false, evalTimeoutMs: 60000,
    gate: t => t.actor.id === 'owner' && t.human
      ? { admissible: true, strength: 'explicit', basis: { via: 'listed' } }
      : { admissible: false, reason: 'no grant' },
    revalidate: () => true, admitsInferred: () => false,
  }),
  assessor: { request: c => requests.push(c), release() {} },
  executor: {
    start: (ticket, attempt) => starts.push([ticket.id, attempt.id]),
    stop: ticket => stops.push(ticket.id),
    deliver: ticket => deliveries.push(ticket.id),
  },
  outbox: {
    send: m => notifications.set(m.id, m),
    status: id => notifications.has(id) ? 'pending' : undefined,
    withdraw: id => notifications.delete(id),
  },
})
function event(id, thread, actor = 'owner') {
  return { id, source: 'chat', threads: [{ source: 'chat', id: thread }],
    actor: { source: 'chat', id: actor }, human: true,
    at: new Date(++time * 1000).toISOString(), text: 'Check fixture',
    channel: { source: 'chat', thread, address: { message: id } }, meta: {} }
}
function route(id) {
  const msg = event(id, id)
  assert.equal(router.receive(msg), 'stored')
  assert.equal(router.receive(msg), 'duplicate')
  router.evaluateDue()
  assert.equal(requests.length, 1)
  const input = requests.shift()
  const decision = router.decide(input.triggers[0].id, { evalId: input.evalId,
    kind: 'accept', title: id, scope: 'fixture', reason: 'requested', acknowledgement: 'ok' })
  assert.equal(starts.at(-1)[0], decision.ticketId)
  router.assignmentStarted(...starts.at(-1))
  return starts.at(-1)
}
router.receive(event('unauthorized', 'unbound', 'other'))
router.evaluateDue()
assert.equal(requests.length + starts.length, 0)
const a = route('first'), b = route('second')
assert.notEqual(a[0], b[0])
assert.equal(starts.length, 2)
router.report(b[0], { state: 'waiting', summary: 'waiting for input' })
router.receive(event('followup', 'second'))
router.assignmentInterrupted(...a)
router.assignmentInterrupted(...a)
router.assignmentInterrupted(...b)
assert.equal(starts.length, 3)
assert.equal(starts[2][0], a[0])
assert.notEqual(starts[2][1], a[1])
assert.equal(repo.tickets.get(b[0]).assignments.length, 1)
assert.ok(deliveries.includes(b[0]))
assert.equal(repo.tickets.get(a[0]).assignments.length, 2)
router.assignmentStarted(...starts[2])
router.stopTicket(a[0], 'explicit stop')
router.assignmentInterrupted(...starts[2])
assert.equal(starts.length, 3)
assert.equal(stops.length, 1)
assert.throws(() => router.report(a[0], {state: 'ready', summary: 'late'}))
console.log('PASS Superagent: admission, deduplication, routing, interrupted attempt, follow-up, stop')

const timeout = idleWatchdog(undefined, 20, 'IDLE')
try {
  const progress = await timeout.next({ next: async () => ({ value: 'progress', done: false }) })
  assert.equal(progress.value, 'progress')
  const pending = timeout.next({ next: () => new Promise(() => {}) })
  await assert.rejects(timeout.next({ next: async () => ({ done: true }) }), /outstanding/)
  timeout.pulse()
  await assert.rejects(pending, error => error === timeoutOf(timeout.signal, 'IDLE'))
  assert.equal(timeout.signal.aborted, true)
} finally { timeout[Symbol.dispose]() }
console.log('PASS Harness: progress, duplicate demand, idle classification')
const tx=new PassThrough(),rx=new PassThrough();
const client=new JsonRpcLineTransport(rx,tx);
const outgoing=[],events=[];
tx.on('data',x=>outgoing.push(JSON.parse(x.toString())));
client.onNotification((event,params)=>events.push([event,params]));
client.start();
const wire=(frame)=>Buffer.from(JSON.stringify({jsonrpc:'2.0',...frame})+'\n');
const pass=t=>console.log('PASS',t);
const replyA=client.request('testA',{}), replyB=client.request('testB',{});
rx.write(Buffer.concat([wire({id:outgoing[1].id,result:'b'}),wire({id:outgoing[0].id,result:'a'})]));
assert.deepEqual(await Promise.all([replyA,replyB]),['a','b']);pass('concurrent request IDs and out-of-order replies');
const split=wire({method:'sample',params:{text:'贝壳'}});
for(const byte of split)rx.write(Buffer.from([byte]));
await new Promise(resolve => setImmediate(resolve));assert.deepEqual(events,[['sample',{text:'贝壳'}]]);pass('UTF-8 split into single bytes');
const ctrl=new AbortController();
const c=client.request('sampleCancel',{},ctrl.signal);
const old=outgoing.at(-1).id, len=outgoing.length;
ctrl.abort();await assert.rejects(c);assert.equal(outgoing.length,len);pass('abort rejects local wait without remote cancellation');
rx.write(wire({id:old,result:'late'}));
const d=client.request('sampleD',{});rx.write(wire({id:outgoing.at(-1).id,result:'current'}));
assert.equal(await d,'current');pass('late reply not matched to next request');
const e=client.request('sampleE',{});const expect=assert.rejects(e);rx.end();await expect;pass('EOF rejects outstanding request');
await assert.rejects(client.request('sampleF',{}));pass('closed input refuses new request');
client.close();
