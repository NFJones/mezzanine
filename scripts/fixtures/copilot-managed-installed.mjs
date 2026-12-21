// Installed candidate qualification. Run only inside the disposable offline
// namespace created by test-copilot-managed-installed.sh.
import { spawn } from 'node:child_process';
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdir, readdir, readFile, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createInterface } from 'node:readline';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as delay } from 'node:timers/promises';

function launchCopilot(binary) {
  const child = spawn(binary, ['--server', '--port', '0', '--managed-server',
    '--no-auto-update', '--disable-client-telemetry'], { stdio: ['ignore', 'pipe', 'pipe'] });
  child.stderr.resume();
  return child;
}

async function listeningPort(child) {
  const lines = createInterface({ input: child.stdout });
  try {
    for await (const line of lines) {
      const match = /^CLI server listening on port (\d+)$/.exec(line);
      if (match) return Number(match[1]);
    }
    throw new Error('no listening port');
  } finally {
    lines.close();
    child.stdout.resume();
  }
}

if (process.argv[2] === '--pane-launch') {
  // Spawn from the real pane so the daemon inherits Mez's association, but
  // keep vendor stdio pipe-backed just like the outside-Mez fixture.
  await writeFile('/fixture/pane.phase', process.env.MEZ_PAIRING ? 'association-present' : 'association-missing', { mode: 0o600 });
  const child = launchCopilot('/fixture/copilot');
  const closed = once(child, 'close');
  try {
    const port = await listeningPort(child);
    await writeFile('/fixture/pane.ready', `${child.pid} ${port}\n`, { flag: 'wx', mode: 0o600 });
    await closed;
  } catch {
    await writeFile('/fixture/pane.phase', 'daemon-failed-before-ready', { mode: 0o600 });
  } finally {
    child.kill();
    await closed;
  }
  process.exit(0);
}

const [copilot, sdk, mez, installer] = process.argv.slice(2);
const uid = process.geteuid();
const runtime = join(process.env.MEZ_TMPDIR, `mez-${uid}`);
const state = join(process.env.HOME, '.config/mezzanine/harness-pairing/state');
const children = [];
function own(child) {
  // A failed spawn also emits close. Track it immediately without an
  // unhandled rejection if another startup operation fails first.
  child.on('error', () => {});
  const exited = new Promise(resolve => child.once('close', (...status) => resolve(status)));
  const owned = { process: child, exited };
  children.push(owned);
  return owned;
}
async function route(pid, socket, generation, noOriginal, timeout = 8000) {
  const prefix = `${uid}-${pid}-`;
  const deadline = performance.now() + timeout;
  while (performance.now() < deadline) {
    const files = await readdir(state).catch(error => {
      if (error.code === 'ENOENT') return [];
      throw error;
    });
    const file = files.find(name => name.startsWith(prefix) && /^\d+-\d+-\d+\.json$/.test(name));
    if (file) {
      const value = JSON.parse(await readFile(join(state, file), 'utf8'));
      if ((value.current_socket ?? null) === socket && value.generation === generation) {
        assert.equal(value.no_original, noOriginal);
        return;
      }
    }
    await delay(50);
  }
  throw new Error(`no matching daemon pairing state at generation ${generation}`);
}
function serve(name) {
  const socket = join(runtime, `${name}.sock`);
  return { socket, ...own(spawn(mez, ['-S', socket, 'serve', '--no-aux-sockets'], { stdio: 'ignore' })) };
}
async function ready(socket) {
  const deadline = performance.now() + 8000;
  for (;;) {
    try {
      const [reply] = await control(socket, [initialize]);
      assert.equal(reply.result?.granted_role, 'primary');
      return;
    } catch (error) {
      if (!['ENOENT', 'ECONNREFUSED'].includes(error.code) || performance.now() >= deadline) throw error;
      await delay(50);
    }
  }
}
const initialize = ['control/initialize', {
  client_name: 'mez-test', requested_version: 2, requested_role: 'primary',
  client: { name: 'mez-test', interactive: true, terminal: { columns: 80, rows: 24, term: 'xterm-256color' } },
}];
async function control(socket, requests, pollList) {
  const peer = createConnection(socket);
  const deadline = setTimeout(() => peer.destroy(new Error('fixture control deadline')), pollList ? 19000 : 5000);
  try {
    const write = (index, [method, params]) => {
      const body = JSON.stringify({ jsonrpc: '2.0', id: `fixture-${index}`, method, params });
      peer.write(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n${body}`);
    };
    for (const [index, request] of requests.entries()) write(index, request);
    const replies = [];
    let next = 0;
    let buffer = Buffer.alloc(0);
    for await (const chunk of peer) {
      buffer = Buffer.concat([buffer, chunk]);
      assert(buffer.length <= 65536, 'fixture reply exceeds bound');
      while (true) {
        const end = buffer.indexOf('\r\n\r\n');
        if (end < 0) break;
        const length = Number(/^Content-Length: (\d+)$/im.exec(buffer.subarray(0, end).toString())?.[1]);
        assert(Number.isSafeInteger(length) && length > 0);
        if (buffer.length < end + 4 + length) break;
        const reply = JSON.parse(buffer.subarray(end + 4, end + 4 + length));
        buffer = buffer.subarray(end + 4 + length);
        assert.equal(reply.id, `fixture-${next++}`);
        if (pollList) {
          if (next === 1) {
            assert.equal(reply.result?.granted_role, 'primary', JSON.stringify(reply.error));
          } else {
            assert(reply.result, JSON.stringify(reply.error));
            const match = pollList(reply.result);
            if (match) return match;
            await delay(100);
          }
          write(next, ['agent/list', {}]);
          continue;
        }
        replies.push(reply);
        if (replies.length === requests.length) return replies;
      }
    }
    assert.fail('fixture peer closed without a complete reply');
  } finally {
    clearTimeout(deadline);
    peer.destroy();
  }
}
async function createSession(client, usage = false) {
  const approval = process.env.MEZ_FIXTURE_EXTENSION_APPROVAL;
  const session = await client.createSession({
    ...(usage ? { extensions: { enabled: true, sdkPath: '/usage-sdk' } } : { requestExtensions: true }),
    enableConfigDiscovery: true,
    hookDirectories: [join(process.env.HOME, '.copilot/hooks')],
    ...(approval === 'once' ? { permissions: { onRequest(request, invocation) {
      if (request.kind !== 'extension-launch' || request.extensionName !== 'user:mezzanine'
          || request.capabilities?.length || request.managedApprovalRequired === true
          || invocation.hostAutoApprovalAllowed !== true || invocation.requiresHumanApproval === true) {
        if (request.kind === 'extension-launch') console.log('fixture declined an extension launch request');
        return { kind: 'reject' };
      }
      console.log('fixture granted one-time approval to the installed Mezzanine extension');
      return { kind: 'approve-once' };
    } } } : {}),
  });
  assert(session.sessionId, 'no isolated session');
  if (process.env.MEZ_FIXTURE_FIRST_TURN === '1') {
    // Diagnostic only: a synthetic first turn in the offline namespace.
    // Do not print vendor errors or inspect the conversation.
    void session.send({ prompt: 'Offline lifecycle probe' }).then(
      () => console.log('fixture first turn submitted'),
      () => console.log('fixture first turn rejected'),
    );
  }
  return session;
}

// Check the live vendor-launched bootstrap processes, not just successful
// SDK session creation. Startup selectors are test evidence, not admission.
async function waitForSessionHosts(daemonPid, sessions) {
  const deadline = performance.now() + 8000;
  async function procFile(pid, name) {
    return readFile(`/proc/${pid}/${name}`, 'utf8').catch(error => {
      if (['ENOENT', 'ESRCH', 'EACCES'].includes(error.code)) return '';
      throw error;
    });
  }
  while (performance.now() < deadline) {
    const witnessed = new Set();
    for (const pid of (await readdir('/proc')).filter(name => /^\d+$/.test(name))) {
      const status = await procFile(pid, 'status');
      if (Number(/^PPid:\s+(\d+)$/m.exec(status)?.[1]) !== daemonPid) continue;
      const args = (await procFile(pid, 'cmdline')).split('\0');
      if (args.length !== 3 || !args[1].endsWith('/preloads/extension_bootstrap.mjs')) continue;
      const env = (await procFile(pid, 'environ')).split('\0');
      for (const session of sessions) {
        if (env.includes(`SESSION_ID=${session.sessionId}`)
            && env.includes(`EXTENSION_PATH=${join(process.env.HOME, '.copilot/extensions/mezzanine/extension.mjs')}`)) {
          witnessed.add(session);
        }
      }
    }
    if (witnessed.size === sessions.length) return;
    await delay(50);
  }
  assert.fail('not all SDK sessions launched the installed extension under their daemon');
}

async function startSession(port, { CopilotClient, RuntimeConnection }, usage = false) {
  const client = new CopilotClient(typeof RuntimeConnection.forTcp === 'function'
    ? { mode: 'coding-agent', runtime: RuntimeConnection.forTcp('127.0.0.1', port) }
    : { connection: RuntimeConnection.forUri(`127.0.0.1:${port}`) });
  try {
    await client.start();
    return { client, session: await createSession(client, usage) };
  } catch (error) {
    await client.stop();
    throw error;
  }
}
// This process has no native extension-host ancestry. A real SDK session ID
// and its current pairing generation cannot stand in for the Unix writer.
async function assertDirectAttachRefused(socket, session, generation) {
  const [reply] = await control(socket, [['agent/external/copilot-paired-attach', {
    pairing_generation: generation, external_session_id: session.sessionId,
  }]]);
  const refusal = reply.error;
  assert(
    (refusal?.code === -32002 && refusal.data?.mezzanine_code === 'forbidden')
      || (refusal?.code === -32004 && refusal.message === 'Copilot extension native evidence unavailable'),
    JSON.stringify(refusal),
  );
  assert.equal(reply.result, undefined);
}

async function waitForObserver(socket, session, generation, noOriginal, usage = false) {
  return control(socket, [initialize], list => {
    const row = list.agents.find(agent => agent.harness === 'copilot'
      && agent.external_session_id === session.sessionId);
    if (row?.pairing_generation === generation) {
      assert.equal(row.source_scope, 'server');
      assert.equal(row.pane_id, null);
      assert.equal(row.window_id, null);
      assert.equal(row.no_original, noOriginal);
      assert.equal(row.telemetry_health, 'paired');
      assert.deepEqual(row.controls, []);
      if (usage && list.external_token_usage.length === 0) return;
      assert.deepEqual(list.external_token_usage.map(({ model, input_tokens, output_tokens, cached_input_tokens }) =>
        ({ model, input_tokens, output_tokens, cached_input_tokens })), usage
        ? [{ model: 'installed-fixture', input_tokens: 10, output_tokens: 4, cached_input_tokens: 3 }]
        : []);
      return row;
    }
  });
}

// Route publication proves the resolver ran, not that the vendor invoked a
// classic hook. Diagnose the missing boundary before polling observer status.
async function waitForClassic(pid, session, ended = false) {
  const deadline = performance.now() + 8000;
  do {
    const record = (await readdir(state)).find(name => name.startsWith(`${uid}-${pid}-`)
      && /-copilot-[0-9a-f-]+\.json$/.test(name));
    if (record) {
      const lifecycle = JSON.parse(await readFile(join(state, record), 'utf8'));
      const run = lifecycle.sessions[session.sessionId];
      if (run?.run > 0 && (run.phase === 'ended') === ended) return;
    }
    await delay(100);
  } while (performance.now() < deadline);
  assert.fail(`no durable classic ${ended ? 'SessionEnd' : 'SessionStart'} for the SDK session`);
}

function ifMissing(error) {
  if (error.code !== 'ENOENT') throw error;
}

// Confirm that the original worker really exited and left the same Start
// queued before a receiver can accept it. A diagnostic alone is not exit proof.
async function waitForRelinkerExpiry(pid, session) {
  const pairing = join(state, '..');
  const spool = join(pairing, 'spool');
  const deadline = performance.now() + 22000;
  let start;
  let identity;
  while (performance.now() < deadline) {
    const owner = (await readdir(spool).catch(ifMissing))?.find(name => name.startsWith(`${uid}-${pid}-`));
    if (owner) {
      const directory = join(spool, owner);
      if (!start) {
        for (const name of await readdir(directory)) {
          if (!name.endsWith('.json')) continue;
          const path = join(directory, name);
          const bytes = await readFile(path, 'utf8');
          const record = JSON.parse(bytes);
          if (record.event === 'sessionStart' && record.external_session_id === session.sessionId) {
            start = { path, bytes };
            break;
          }
        }
      }
      const marker = await readFile(join(pairing, 'workers', `${owner}.lock`), 'utf8').catch(ifMissing);
      identity ??= /^([1-9]\d*):([1-9]\d*)$/.exec(marker?.trim() ?? '') ?? undefined;
      const diagnostic = await readFile(join(pairing, 'diagnostics', `${owner}.txt`), 'utf8').catch(ifMissing);
      if (start && identity && diagnostic?.split('\n').includes('spool-delivery-window-exhausted')) {
        const [, worker, birth] = identity;
        const stat = await readFile(`/proc/${worker}/stat`, 'utf8').catch(ifMissing);
        const fields = stat?.slice(stat.lastIndexOf(')') + 1).trim().split(/\s+/);
        if (fields) assert(fields[19], 'worker stat lacks a birth token');
        if (!fields || fields[19] !== birth || ['Z', 'X'].includes(fields[0])) {
          assert.equal(await readFile(start.path, 'utf8'), start.bytes);
          assert.equal(await readFile('/fixture/terminal-reply-dropped', 'utf8').catch(ifMissing), undefined);
          return start.path;
        }
      }
    }
    await delay(50);
  }
  assert.fail('no expired classic relinker with a retained Start');
}

async function waitForMarker(path) {
  for (let attempt = 0; attempt < 200; attempt++) {
    const result = await readFile(path, 'utf8').catch(error => {
      if (error.code === 'ENOENT') return undefined;
      throw error;
    });
    if (result !== undefined) return;
    await delay(25);
  }
  assert.fail(`fixture marker unavailable: ${path}`);
}

function assertCanonicalExpense() {
  const db = new DatabaseSync(join(process.env.HOME, '.config/mezzanine/token-usage.sqlite'), { readOnly: true });
  try {
    assert.equal(db.prepare('SELECT count(*) AS count FROM external_copilot_calls').get().count, 1);
    assert.deepEqual(db.prepare('SELECT input_tokens, output_tokens, cached_input_tokens, project_id FROM token_usage_events')
      .all().map(row => ({ ...row })), [{ input_tokens: 10, output_tokens: 4, cached_input_tokens: 3, project_id: null }]);
  } finally { db.close(); }
}
let client;
let paneClient;
try {
  await mkdir(process.env.HOME, { mode: 0o700 });
  const install = own(spawn(installer ?? mez, installer ? ['install', process.env.HOME] : ['bootstrap', 'copilot'],
    { stdio: ['ignore', 'ignore', 'inherit'] }));
  assert.deepEqual(await install.exited, [0, null], 'candidate installation failed');
  const hooks = JSON.parse(await readFile(join(process.env.HOME, '.copilot/hooks/mezzanine.json'), 'utf8'));
  assert.deepEqual(hooks.hooks.sessionStart[0].args, ['copilot-route-hook', 'sessionStart'],
    'fixture requires the revision-8 candidate install');
  await mkdir(runtime, { recursive: true, mode: 0o700 });
  const sdkApi = await import(pathToFileURL(sdk).href);
  const { process: daemon } = own(launchCopilot(copilot));
  const testUsage = process.env.MEZ_FIXTURE_EXTENSION_APPROVAL === 'once';
  const outside = await startSession(await listeningPort(daemon), sdkApi, testUsage);
  client = outside.client;
  await route(daemon.pid, null, 1, true);
  console.log('Copilot pairing reached waiting');
  let retainedStart;
  if (testUsage) {
    await waitForSessionHosts(daemon.pid, [outside.session]);
    await writeFile('/fixture/submit-usage', '', { flag: 'wx', mode: 0o600 });
    await waitForMarker('/fixture/usage-submitted');
    retainedStart = await waitForRelinkerExpiry(daemon.pid, outside.session);
  }
  const first = serve('first');
  await route(daemon.pid, first.socket, 1, true);
  await waitForClassic(daemon.pid, outside.session);
  const discovered = await outside.session.rpc?.extensions?.list?.().catch(() => undefined);
  const installed = discovered?.extensions?.find(row => row.id === 'user:mezzanine');
  if (process.env.MEZ_FIXTURE_EXTENSION_APPROVAL === 'control') {
    assert.equal(installed?.status, 'failed', 'no-approval control must observe a failed launch');
    const [, list] = await control(first.socket, [initialize, ['agent/list', {}]]);
    assert(Array.isArray(list.result?.agents), 'expected agent list from the control receiver');
    assert(!list.result.agents.some(row => row.external_session_id === outside.session.sessionId));
    await outside.session.disconnect();
    await waitForClassic(daemon.pid, outside.session, true);
    console.log('no-approval control: classic Start settled, extension launch failed, no observer row');
  } else {
  assert(installed?.status !== 'failed' && installed?.status !== 'disabled',
    'Copilot did not launch the installed Mezzanine extension; check the fixture’s Copilot approval and extension policy');
  const firstRow = await waitForObserver(first.socket, outside.session, 1, true, testUsage);
  console.log('installed extension proved its observer on the first Mez server');
  if (testUsage) {
    await waitForMarker('/fixture/terminal-reply-dropped');
    // Close the original transport before any successor startup or sticky-route dwell.
    first.process.kill();
    await first.exited;
    assert.equal(await readFile(retainedStart, 'utf8').catch(ifMissing), undefined);
    assertCanonicalExpense();
    console.log('late receiver settled retained Start and queued synthetic usage without another callback');
  }
  const second = serve('second');
  await ready(second.socket);
  if (!testUsage) {
    await delay(1800);
    await route(daemon.pid, first.socket, 1, true);
    first.process.kill();
    await first.exited;
  }
  // The healthy observer checks its route every 10s, then retries when unavailable.
  await route(daemon.pid, second.socket, 2, true, 18000);
  const rehomed = await waitForObserver(second.socket, outside.session, 2, true, testUsage);
  assert.equal(rehomed.agent_id, firstRow.agent_id);
  assert(rehomed.observer_epoch > firstRow.observer_epoch);
  if (testUsage) {
    assertCanonicalExpense();
    console.log('one durable unattributed expense and one successor projection after a lost terminal reply');
  }
  await assertDirectAttachRefused(second.socket, outside.session, 2);
  console.log('extension resolver rehomed after confirmed loss');

  // Keep the outside daemon on second while a separate daemon launches
  // under a real receipt from another receiver.
  const original = serve('original');
  await ready(original.socket);
  const [init, pane] = await control(original.socket, [initialize, ['window/create', {
    name: 'copilot-fixture', select: false, idempotency_key: 'copilot-fixture',
    start_directory: '/fixture',
    shell_command: ['/node', '/probe.mjs', '--pane-launch'],
  }]]);
  assert.equal(init.result?.granted_role, 'primary');
  assert(pane.result?.pane, `fixture pane was not created: ${pane.error?.code ?? 'missing pane'} ${pane.error?.message ?? ''}`);
  async function paneReady() {
    for (let attempt = 0; attempt < 160; attempt++) {
      const text = await readFile('/fixture/pane.ready', 'utf8').catch(error => {
        if (error.code === 'ENOENT') return '';
        throw error;
      });
      const match = /^(\d+) (\d+)\n$/.exec(text);
      if (match) return [Number(match[1]), Number(match[2])];
      await delay(50);
    }
    const phase = await readFile('/fixture/pane.phase', 'utf8').catch(() => 'launcher-not-started');
    throw new Error(`pane launcher did not report daemon readiness (${phase})`);
  }
  const [panePid, panePort] = await paneReady();
  const newer = serve('newer');
  await ready(newer.socket);
  const inside = await startSession(panePort, sdkApi);
  paneClient = inside.client;
  await route(panePid, original.socket, 1, false);
  const sibling = await createSession(paneClient);
  assert.notEqual(sibling.sessionId, inside.session.sessionId);
  await waitForSessionHosts(panePid, [inside.session, sibling]);
  await route(panePid, original.socket, 1, false);
  await route(daemon.pid, second.socket, 2, true);
  await waitForClassic(panePid, inside.session);
  await waitForClassic(panePid, sibling);
  const originalRow = await waitForObserver(original.socket, inside.session, 1, false);
  const siblingRow = await waitForObserver(original.socket, sibling, 1, false);
  assert.notEqual(originalRow.agent_id, siblingRow.agent_id);
  assert.notEqual(originalRow.agent_id, firstRow.agent_id);
  await assertDirectAttachRefused(original.socket, inside.session, 1);
  await sibling.disconnect();
  await inside.session.disconnect();
  await outside.session.disconnect();
  await waitForClassic(panePid, sibling, true);
  await waitForClassic(panePid, inside.session, true);
  await waitForClassic(daemon.pid, outside.session, true);
  for (const [receiver, retired] of [[original, [inside.session, sibling]], [second, [outside.session]]]) {
    await control(receiver.socket, [initialize], list =>
      retired.every(session => !list.agents.some(row => row.external_session_id === session.sessionId)));
  }
  console.log('two live daemons kept separate routes; two installed session hosts shared the receipt-backed daemon');
  console.log('direct managed attach RPC refused');
  }
} catch (error) {
  const files = await readdir(state).catch(() => []);
  console.error('fixture state categories:', {
    routes: files.filter(file => /^\d+-\d+-\d+\.json$/.test(file)).length,
    lifecycle: files.filter(file => /-copilot-[0-9a-f-]+\.json$/.test(file)).length,
    observer: files.filter(file => /-copilot-observers-/.test(file)).length,
  });
  throw error;
} finally {
  try { await Promise.all([client?.stop(), paneClient?.stop()]); }
  finally {
    // The pane launcher belongs to its Mez server and the disposable PID
    // namespace. Direct children are all explicitly signaled and reaped.
    for (const child of children) child.process.kill();
    await Promise.all(children.map(child => child.exited));
  }
}
