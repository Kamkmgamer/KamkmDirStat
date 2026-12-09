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
})();
// The home page's buttons show a feature in the demo: a search, Clean up or Activity.
window.demoShow=async what=>{
  const wait=ms=>new Promise(r=>setTimeout(r,ms));
  if(what==='activity'){setTab('activity');return}
  setTab('storage');
  for(let i=0;i<100&&!lastView;i++)await wait(100);
  if(target!=='local'||!lastView)return;
  if(what==='search'){
    const box=$('search');box.value='model';box.dispatchEvent(new Event('input'));
  }else if(what==='cleanup'){
    if(filesMode){$('search').value='';exitFiles()}
    if(!Clean.on())await Clean.enter();
    for(let i=0;i<40&&$('cleanAll').disabled;i++)await wait(100);
    for(let i=0;i<40&&!document.querySelector('#listing input[type=checkbox]');i++)await wait(100);
    $('cleanAll').click();
  }
};`;
const out = path.join(repo, 'site/demo/index.html');
fs.mkdirSync(path.dirname(out), {recursive: true});
// The app is laid out for a computer's window, so a phone shows it at that width, zoomed out.
const page = appPage({title: 'KamkmDirStat demo', tail})
  .replace('<meta name="viewport" content="width=device-width,initial-scale=1">', '<meta name="viewport" content="width=1280">');
if (!page.includes('content="width=1280"')) throw new Error('ui/index.html no longer has the viewport tag this expects.');
fs.writeFileSync(out, page);
// The home page paints itself with the app's theme engine too.
fs.copyFileSync(path.join(repo, 'ui/theme.js'), path.join(path.dirname(out), 'theme.js'));
console.log('wrote', path.relative(repo, out), 'and theme.js');
