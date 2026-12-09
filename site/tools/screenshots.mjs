// Makes the website's screenshots from the app itself: a debug build of rune-app draws its
// demo scenes headless (--snap), with KAMKM_THEME and KAMKM_MODE choosing the look, and
// headless Chrome or Edge turns the pictures into WebP. It takes a few minutes, most of it the
// build.
//
//   node site/tools/screenshots.mjs
//
// Set KAMKM_EXE to use an app build that already has the headless tools (any debug build), and
// CHROME to the browser's path if it is not found.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {execFileSync, spawn} from 'node:child_process';
import {fileURLToPath} from 'node:url';

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const out = path.join(repo, 'site/img');

let exe = process.env.KAMKM_EXE;
if (!exe) {
  const manifest = path.join(repo, 'rune-app/Cargo.toml');
  execFileSync('cargo', ['build', '--manifest-path', manifest], {stdio: 'inherit'});
  const meta = JSON.parse(execFileSync('cargo', ['metadata', '--format-version', '1', '--no-deps', '--manifest-path', manifest], {encoding: 'utf8', maxBuffer: 1 << 26}));
  exe = path.join(meta.target_directory, 'debug', process.platform === 'win32' ? 'kamkmdirstat.exe' : 'kamkmdirstat');
}

const browsers = [process.env.CHROME,
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser'].filter(Boolean);
const browser = browsers.find(b => fs.existsSync(b));
if (!browser) throw new Error('No Chrome or Edge found; set CHROME to its path.');

// The site's pictures and the app's scenes they come from (see the scenes in rune-app/src/main.rs).
const scenes = {storage: 'storage', search: 'storage-search', cleanup: 'storage-cleanup', activity: 'activity'};
const shots = [];
for (const mode of ['dark', 'light']) {
  for (const [name, scene] of Object.entries(scenes)) shots.push({name: `${name}-${mode}`, scene, mode, theme: 'graphite', scale: 2});
  // The themes are shown small, side by side, so they are taken at half the size.
  for (const theme of ['graphite', 'mono', 'grove', 'ocean', 'ember', 'iris']) shots.push({name: `theme-${theme}-${mode}`, scene: 'activity', mode, theme, scale: 1});
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kamkm-shots-'));
for (const shot of shots) {
  shot.png = path.join(tmp, shot.name + '.png');
  execFileSync(exe, ['--snap', shot.png, '--scene', shot.scene, '--scale', String(shot.scale)], {
    stdio: ['ignore', 'ignore', 'pipe'],
    env: {...process.env, KAMKM_THEME: shot.theme, KAMKM_MODE: shot.mode},
  });
}

// Chrome encodes WebP: each picture is drawn on a canvas in a blank page and read back.
const fileUrl = file => 'file:///' + file.replace(/\\/g, '/');
const blank = path.join(tmp, 'blank.html');
fs.writeFileSync(blank, '<!doctype html>');
const chrome = spawn(browser, ['--headless=new', '--disable-gpu', '--remote-debugging-port=0',
  `--user-data-dir=${path.join(tmp, 'profile')}`, fileUrl(blank)], {stdio: ['ignore', 'ignore', 'pipe']});
const wsUrl = await new Promise((resolve, reject) => {
  let err = '';
  chrome.stderr.on('data', d => { err += d; const m = err.match(/DevTools listening on (ws:\S+)/); if (m) resolve(m[1]); });
  chrome.on('exit', () => reject(new Error('The browser exited: ' + err)));
});
const targets = await (await fetch(wsUrl.replace(/^ws/, 'http').replace(/\/devtools\/.*/, '/json/list'))).json();
const ws = new WebSocket(targets.find(t => t.type === 'page').webSocketDebuggerUrl);
await new Promise(r => ws.addEventListener('open', r, {once: true}));
let nextId = 0;
const waiting = new Map();
ws.addEventListener('message', e => {
  const m = JSON.parse(e.data);
  if (m.id && waiting.has(m.id)) { const {resolve, reject} = waiting.get(m.id); waiting.delete(m.id); m.error ? reject(new Error(m.error.message)) : resolve(m.result); }
});
const send = (method, params = {}) => new Promise((resolve, reject) => { const id = ++nextId; waiting.set(id, {resolve, reject}); ws.send(JSON.stringify({id, method, params})); });

fs.mkdirSync(out, {recursive: true});
for (const shot of shots) {
  const png = fs.readFileSync(shot.png).toString('base64');
  const {result, exceptionDetails} = await send('Runtime.evaluate', {awaitPromise: true, returnByValue: true, expression: `(async()=>{
    const img=new Image();img.src='data:image/png;base64,${png}';await img.decode();
    const c=document.createElement('canvas');c.width=img.naturalWidth;c.height=img.naturalHeight;
    c.getContext('2d').drawImage(img,0,0);
    return {url:c.toDataURL('image/webp',0.86),w:c.width,h:c.height};
  })()`});
  if (exceptionDetails || !result.value.url.startsWith('data:image/webp')) throw new Error('Could not encode ' + shot.name);
  const img = path.join(out, shot.name + '.webp');
  fs.writeFileSync(img, Buffer.from(result.value.url.split(',')[1], 'base64'));
  console.log('wrote', path.relative(repo, img), `${result.value.w}x${result.value.h}`);
}
ws.close();
const closed = new Promise(r => chrome.once('exit', r));
chrome.kill();
await closed;
fs.rmSync(tmp, {recursive: true, force: true, maxRetries: 5});
