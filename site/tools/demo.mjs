// Builds the website's live demo, site/demo/index.html: the app's real interface running in the
// browser on the made-up drive in stub.js. The Pages workflow builds it before publishing, so it
// always matches ui/; build it yourself to try the site locally.
//
//   node site/tools/demo.mjs
import fs from 'node:fs';
import path from 'node:path';
import {appPage, repo} from './app-page.mjs';

// The charts start with a minute of samples, as if the app had been open a while. With
// ?autoscan, as the home page opens it, the demo also scans the made-up drive straight away.
const tail = `(async()=>{
  const m=monitorSessions.local;
  for(let i=0;i<50&&m.lastSeq<0;i++)await new Promise(r=>setTimeout(r,100));
  for(let i=0;i<60;i++)record(window.__sample(),m.hist);
  if(tab==='activity')renderActivity();
})();
if(/[?&]autoscan\\b/.test(location.search))(async()=>{
  for(let i=0;i<50&&!drives.length;i++)await new Promise(r=>setTimeout(r,100));
  if(target==='local')$('connect').requestSubmit();
})();`;
const out = path.join(repo, 'site/demo/index.html');
fs.mkdirSync(path.dirname(out), {recursive: true});
// The app is laid out for a computer's window, so a phone shows it at that width, zoomed out.
const page = appPage({title: 'KamkmDirStat demo', tail})
  .replace('<meta name="viewport" content="width=device-width,initial-scale=1">', '<meta name="viewport" content="width=1280">');
if (!page.includes('content="width=1280"')) throw new Error('ui/index.html no longer has the viewport tag this expects.');
fs.writeFileSync(out, page);
console.log('wrote', path.relative(repo, out));
