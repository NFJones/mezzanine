// Disposable SDK wrapper: use the real vendor join. Inject one synthetic SDK
// event, then drop the first generation's terminal reply after it reaches the
// actual extension process. All requests still use the unmodified adapter.
import { joinSession as joinVendorSession } from '/sdk/copilot-sdk/extension.js';
import { existsSync, writeFileSync } from 'node:fs';
import { Socket } from 'node:net';

const first = /^\/fixture\/mez-\d+\/first\.sock$/;
const candidates = new WeakSet();
const pending = new WeakMap();
let originalDropped = false;
const connect = Socket.prototype.connect;
const write = Socket.prototype.write;
const emit = Socket.prototype.emit;

Socket.prototype.connect = function (...args) {
  // Node's createConnection can pass its normalized [options, callback] pair.
  const options = Array.isArray(args[0]) ? args[0][0] : args[0];
  if (first.test(options?.path ?? '')) candidates.add(this);
  return Reflect.apply(connect, this, args);
};
Socket.prototype.write = function (chunk, ...args) {
  if (candidates.has(this) && typeof chunk === 'string'
      && chunk.includes('"method":"agent/external/copilot-paired-terminal"')) {
    pending.set(this, Buffer.alloc(0));
  }
  return Reflect.apply(write, this, [chunk, ...args]);
};
Socket.prototype.emit = function (event, ...args) {
  if (event === 'data' && pending.has(this)) {
    const bytes = Buffer.concat([pending.get(this), args[0]]);
    if (bytes.length > 8448) throw new Error('fixture terminal reply exceeds bound');
    const split = bytes.indexOf('\r\n\r\n');
    const length = split < 0 ? undefined : Number(/^Content-Length: (\d+)/.exec(bytes.subarray(0, split).toString())?.[1]);
    if (length > 0 && bytes.length === split + 4 + length) {
      const { result } = JSON.parse(bytes.subarray(split + 4).toString());
      if (result?.durable !== true || result.applied !== !originalDropped || result.pairing_generation !== 1) {
        throw new Error('fixture did not receive the expected durable terminal reply');
      }
      if (!originalDropped) {
        writeFileSync('/fixture/terminal-reply-dropped', '', { flag: 'wx', mode: 0o600 });
        originalDropped = true;
      }
      pending.delete(this);
      // Never let a same-receiver retry consume the queued report before handoff.
    } else pending.set(this, bytes);
    return true;
  }
  return Reflect.apply(emit, this, [event, ...args]);
};

export async function joinSession(options) {
  const session = await joinVendorSession(options);
  let poll;
  session.on('session.shutdown', () => clearInterval(poll));
  return {
    sessionId: session.sessionId,
    on(name, callback) {
      const unsubscribe = session.on(name, callback);
      if (name === 'assistant.usage') {
        poll = setInterval(() => {
          if (!existsSync('/fixture/submit-usage')) return;
          clearInterval(poll);
          callback({ type: name, data: {
            accounting: { sourceSessionId: 'fixture-source', sequence: 1, usageId: 'fixture-call' },
            model: 'installed-fixture', inputTokens: 10, outputTokens: 4, cacheReadTokens: 3,
          } });
          writeFileSync('/fixture/usage-submitted', '', { flag: 'wx', mode: 0o600 });
        }, 25);
        poll.unref();
      }
      return unsubscribe;
    },
  };
}
