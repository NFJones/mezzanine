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
async function route(pid, socket, generation, noOriginal) {
  const prefix = `${uid}-${pid}-`;
  const deadline = performance.now() + 8000;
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
async function control(socket, requests) {
  const peer = createConnection(socket);
  const deadline = setTimeout(() => peer.destroy(new Error('fixture control deadline')), 5000);
  try {
    for (const [index, [method, params]] of requests.entries()) {
      const body = JSON.stringify({ jsonrpc: '2.0', id: index + 1, method, params });
      peer.write(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n${body}`);
    }
    const replies = [];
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
        assert.equal(reply.id, replies.length + 1);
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
async function createSession(client) {
  const session = await client.createSession({ requestExtensions: true });
  assert(session.sessionId, 'no isolated session');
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

async function startSession(port, { CopilotClient, RuntimeConnection }) {
  const client = new CopilotClient({ connection: RuntimeConnection.forUri(`127.0.0.1:${port}`) });
  try {
    await client.start();
    return { client, session: await createSession(client) };
  } catch (error) {
    await client.stop();
    throw error;
  }
}
// This independent control request checks the shipped refusal, not the
// extension's socket traffic. Route state witnesses resolver activity only.
async function assertDirectAttachRefused(socket, session, generation) {
  const [reply] = await control(socket, [['agent/external/copilot-paired-attach', {
    pairing_generation: generation, external_session_id: session.sessionId,
  }]]);
  assert.equal(reply.error?.code, -32601);
  assert.equal(reply.error?.message, 'paired Copilot callback requires bounded async native admission');
  assert.equal(reply.result, undefined);
  const [init, list] = await control(socket, [initialize, ['agent/list', {}]]);
  assert.equal(init.result?.granted_role, 'primary');
  assert(list.result.agents.every(agent => agent.harness === undefined));
  assert.deepEqual(list.result.external_token_usage, []);
}
let client;
let paneClient;
try {
  const install = own(spawn(installer, ['install', process.env.HOME], { stdio: 'ignore' }));
  assert.deepEqual(await install.exited, [0, null], 'candidate installation failed');
  await mkdir(runtime, { recursive: true, mode: 0o700 });
  const sdkApi = await import(pathToFileURL(sdk).href);
  const { process: daemon } = own(launchCopilot(copilot));
  const outside = await startSession(await listeningPort(daemon), sdkApi);
  client = outside.client;
  await route(daemon.pid, null, 1, true);
  console.log('extension resolver reached waiting');
  const first = serve('first');
  await route(daemon.pid, first.socket, 1, true);
  console.log('extension resolver selected first real Mez server');
  const second = serve('second');
  await delay(1800);
  await route(daemon.pid, first.socket, 1, true);
  first.process.kill();
  await first.exited;
  await route(daemon.pid, second.socket, 2, true);
  await assertDirectAttachRefused(second.socket, outside.session, 2);
  console.log('extension resolver stayed sticky and rehomed after confirmed loss');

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
  await assertDirectAttachRefused(original.socket, inside.session, 1);
  await sibling.disconnect();
  await inside.session.disconnect();
  await outside.session.disconnect();
  console.log('two live daemons kept separate routes; two installed session hosts shared the receipt-backed daemon');
  console.log('direct managed attach RPC refused');
} finally {
  try { await Promise.all([client?.stop(), paneClient?.stop()]); }
  finally {
    // The pane launcher belongs to its Mez server and the disposable PID
    // namespace. Direct children are all explicitly signaled and reaped.
    for (const child of children) child.process.kill();
    await Promise.all(children.map(child => child.exited));
  }
}
