// Static server for the pages, on this computer only: node tools/serve.mjs [--open] [port]
// (`python -m http.server` takes .js types from the Windows registry, which are often wrong.)

import { spawn } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
// Only what the pages load, not the whole checkout.
const served = [join(root, 'web') + sep, join(root, 'firmware') + sep];
const types = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.mjs': 'text/javascript',
  '.wasm': 'application/wasm', '.png': 'image/png', '.primeskin': 'application/xml',
};
const args = process.argv.slice(2);
let port = Number(args.find((a) => /^\d+$/.test(a)) ?? 8000);
const lastPort = port + 20;

const server = createServer(async (request, response) => {
  try {
    const { pathname } = new URL(request.url, 'http://localhost');
    if (pathname === '/' || pathname === '/web') {
      response.writeHead(302, { location: '/web/' }).end();
      return;
    }
    const path = join(root, decodeURIComponent(pathname), pathname.endsWith('/') ? 'index.html' : '');
    if (!served.some((folder) => path.startsWith(folder))) throw new Error('not served');
    const body = await readFile(path);
    response.writeHead(200, {
      'content-type': types[extname(path)] ?? 'application/octet-stream',
      'cache-control': 'no-cache',
    }).end(body);
  } catch {
    response.writeHead(404).end('Not found');
  }
});

server.on('error', (error) => {
  if (error.code !== 'EADDRINUSE' || port >= lastPort) throw error;
  port += 1;
  server.listen(port, '127.0.0.1');
});
server.on('listening', () => {
  const url = `http://127.0.0.1:${port}/web/`;
  console.log(`HP Prime: ${url}\nPress Ctrl+C to stop.`);
  if (!args.includes('--open')) return;
  const [command, ...rest] = { win32: ['explorer.exe'], darwin: ['open'] }[process.platform] ?? ['xdg-open'];
  spawn(command, [...rest, url], { stdio: 'ignore', detached: true }).on('error', () => {}).unref();
});
server.listen(port, '127.0.0.1');
