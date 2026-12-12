import { spawn } from 'node:child_process';
import net from 'node:net';

// The app the browser scripts (test-e2e.mjs, test-rendered-accessibility.mjs) run against.
//
// Without SERVER_CMD the app is already running: CPI_LOG_LENS_URL (default http://127.0.0.1:8080) says where, as
// before (the CI job for the Python image starts a container and then runs the scripts).
//
// With SERVER_CMD the script starts the server itself, on a free port, and stops it at the end. `{port}` in the
// command is replaced by the port; the command is split at white space (no shell, no quotes), the environment is the
// script's own, the working directory is the current one. The Rust server in CI:
//   SERVER_CMD="rust/target/release/cpi-log-lens serve --port {port}" DB_PATH=... node scripts/test-e2e.mjs
const START_TIMEOUT_MS = 60_000;
const STOP_TIMEOUT_MS = 15_000;

function freePort() {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address();
      probe.close(() => resolve(port));
    });
  });
}

async function waitUntilHealthy(baseUrl, child, exited) {
  const deadline = Date.now() + START_TIMEOUT_MS;
  while (Date.now() < deadline) {
    if (exited.done) throw new Error(`the server stopped while starting (${exited.reason})`);
    try {
      if ((await fetch(`${baseUrl}/healthz`)).ok) return;
    } catch {
      // not listening yet
    }
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  child.kill('SIGKILL');
  throw new Error(`the server did not answer ${baseUrl}/healthz within ${START_TIMEOUT_MS / 1000} s`);
}

/** Returns `{ baseUrl, stop }`; `stop()` is safe to call always and waits for the server to exit. */
export async function startServer() {
  const command = process.env.SERVER_CMD;
  if (!command) {
    return { baseUrl: process.env.CPI_LOG_LENS_URL || 'http://127.0.0.1:8080', stop: async () => {} };
  }
  const port = await freePort();
  const [program, ...args] = command.trim().split(/\s+/).map(part => part.replaceAll('{port}', String(port)));
  const baseUrl = `http://127.0.0.1:${port}`;
  const child = spawn(program, args, { stdio: ['ignore', 'inherit', 'inherit'] });
  const exited = { done: false, reason: '' };
  const exit = new Promise(resolve => {
    child.once('error', error => {
      exited.done = true;
      exited.reason = error.message;
      resolve();
    });
    child.once('exit', (code, signal) => {
      exited.done = true;
      exited.reason = `exit code ${code}, signal ${signal}`;
      resolve();
    });
  });
  // A script that dies on an error must not leave the server behind.
  process.once('exit', () => child.kill('SIGKILL'));
  const stop = async () => {
    if (exited.done) return;
    child.kill('SIGTERM');
    const timer = setTimeout(() => child.kill('SIGKILL'), STOP_TIMEOUT_MS);
    await exit;
    clearTimeout(timer);
  };
  try {
    await waitUntilHealthy(baseUrl, child, exited);
  } catch (error) {
    await stop();
    throw error;
  }
  console.log(`Started the server under test on ${baseUrl}: ${command}`);
  return { baseUrl, stop };
}
