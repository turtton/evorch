import { spawn } from 'node:child_process';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';

// CDP has no notification for the combined startup/settling predicates in profile.mjs.
// The deadline diagnoses a broken fixture or browser; it is not a performance threshold.
export async function until(probe, reason, watchdogMs = 60_000) {
  const deadline = performance.now() + watchdogMs;
  while (performance.now() < deadline) {
    const result = await probe();
    if (result) return result;
    await sleep(100);
  }
  throw new Error(reason);
}

class CDP extends EventEmitter {
  #nextId = 0;
  #pending = new Map();

  constructor(socket) {
    super();
    this.socket = socket;
    socket.addEventListener('message', ({ data }) => {
      const { id, result, error, method, params, sessionId } = JSON.parse(data);
      if (method) this.emit(method, params, sessionId);
      if (id !== undefined) {
        const callback = this.#pending.get(id);
        this.#pending.delete(id);
        callback?.(result, error);
      }
    });
    socket.addEventListener('close', () => {
      for (const callback of this.#pending.values()) callback(undefined, { message: 'CDP disconnected' });
      this.#pending.clear();
    });
  }

  call(method, params = {}, sessionId) {
    return new Promise((resolve, reject) => {
      const id = ++this.#nextId;
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new Error(`No CDP reply to ${method}`));
      }, 60_000);
      const done = (result, error) => {
        clearTimeout(timer);
        if (error) reject(new Error(`${method}: ${error.message}`));
        else resolve(result);
      };
      this.#pending.set(id, done);
      try {
        this.socket.send(JSON.stringify({ id, method, params, sessionId }));
      } catch (error) {
        this.#pending.delete(id);
        done(undefined, error);
      }
    });
  }

  async freshPage() {
    const { browserContextId } = await this.call('Target.createBrowserContext');
    const { targetId } = await this.call('Target.createTarget', { url: 'about:blank', browserContextId });
    const { sessionId } = await this.call('Target.attachToTarget', { targetId, flatten: true });
    const call = (method, params) => this.call(method, params, sessionId);
    return {
      call,
      on: (method, callback) => {
        const listener = (params, session) => { if (session === sessionId) callback(params); };
        this.on(method, listener);
        return () => this.off(method, listener);
      },
      async js(expression) {
        const result = await call('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
        if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
        return result.result.value;
      },
      close: () => this.call('Target.disposeBrowserContext', { browserContextId }),
    };
  }
}

export async function withChromium({ chromium, noSandbox }, run) {
  const dir = await mkdtemp(join(tmpdir(), 'web-perf.'));
  const child = spawn(chromium, [
    '--headless', '--no-first-run', '--no-default-browser-check', '--disable-background-networking',
    '--disable-dev-shm-usage', '--enable-unsafe-swiftshader', '--remote-debugging-port=0',
    '--user-data-dir=profile', ...(noSandbox ? ['--no-sandbox'] : []), 'about:blank',
  ], { cwd: dir, env: { ...process.env, TMPDIR: '.' }, stdio: ['ignore', 'ignore', 'pipe'] });
  const exited = new Promise(resolve => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  const lines = createInterface({ input: child.stderr });
  let socket, cdp;
  try {
    let ws;
    const stderr = [];
    lines.on('line', line => {
      if (line.startsWith('DevTools listening on ')) ws = line.split(' ').at(-1);
      stderr.push(line);
      if (stderr.length > 15) stderr.shift();
    });
    let exit;
    exited.then(value => { exit = value ?? 'signal'; });
    await until(() => {
      if (exit !== undefined) throw new Error(`Chromium exited (${exit}): ${stderr.join('\n')}`);
      return ws;
    }, 'Chromium did not expose its local CDP endpoint');
    socket = new WebSocket(ws);
    await once(socket, 'open', { signal: AbortSignal.timeout(60_000) });
    cdp = new CDP(socket);
    return await run(cdp);
  } finally {
    if (socket?.readyState === WebSocket.OPEN) await cdp?.call('Browser.close').catch(() => {});
    socket?.close();
    if (child.exitCode === null) child.kill();
    await exited;
    lines.close();
    await rm(dir, { recursive: true, force: true });
  }
}
