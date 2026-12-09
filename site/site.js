(function(){
  const repo='Kamkmgamer/KamkmDirStat',base=`https://github.com/${repo}/releases/latest/download/`;
  const $=id=>document.getElementById(id);
  const reduce=matchMedia('(prefers-reduced-motion: reduce)').matches;

  // The main download button points at the visitor's system.
  // Linux has a .deb and an .rpm for two processors, so its button goes to the choice instead.
  const files={windows:[base+'KamkmDirStat-windows-x64-setup.exe','Download for Windows'],mac:[base+'KamkmDirStat-macos-universal.dmg','Download for macOS'],linux:['#download','Download for Linux']};
  const ua=navigator.userAgent,platform=(navigator.userAgentData&&navigator.userAgentData.platform)||navigator.platform||'';
  const mobile=/Android|iPhone|iPad|iPod/i.test(ua);
  const os=mobile?null:/Win/i.test(platform)||/Windows/i.test(ua)?'windows':/Mac/i.test(platform)||/Mac OS X/i.test(ua)?'mac':/Linux|X11/i.test(platform+ua)?'linux':null;
  if(os){
    $('heroDownload').href=files[os][0];$('heroDownload').querySelector('span').textContent=files[os][1];
  }else $('heroOther').hidden=true;
  const card=document.querySelector(`.dl[data-os="${os||'windows'}"]`);if(card)card.classList.add('mine');

  // The border under the bar appears once the page is scrolled.
  const nav=document.querySelector('.nav'),onScroll=()=>nav.classList.toggle('scrolled',scrollY>8);
  addEventListener('scroll',onScroll,{passive:true});onScroll();

  // ---- Themes ----
  // The page runs the app's own theme engine (demo/theme.js), so it takes the same themes, T3
  // Code's included. The demo follows the page, and the page follows the demo's Appearance dialog.
  const T=window.Theme||null;
  let frame=null;
  const F=()=>{try{return frame&&frame.contentWindow.Theme||null}catch(e){return null}};
  function useTheme(id){
    if(!T)return;T.setTheme(id);
    const f=F();if(!f)return;
    if(T.isCustom(id))f.save(T.find(id),id);
    f.setTheme(id);
  }
  function useMode(mode){if(!T)return;T.setMode(mode);const f=F();if(f)f.setMode(mode)}
  function removeTheme(id){if(!T)return;T.remove(id);const f=F();if(f&&f.isCustom(id))f.remove(id)}
  // Pictures and the browser's bar follow the theme's appearance and canvas, not only the system's.
  function paintPage(cur){
    const dark=cur.appearance==='dark';
    for(const s of document.querySelectorAll('picture source'))s.media=dark?'all':'not all';
    for(const m of document.querySelectorAll('meta[name=theme-color]')){m.content=cur.colors.canvas;m.removeAttribute('media')}
  }
  const figs=[...document.querySelectorAll('.themes [data-theme]')];
  function renderThemes(){
    if(!T)return;
    for(const f of figs){const on=f.dataset.theme===T.id;f.classList.toggle('on',on);f.setAttribute('aria-pressed',String(on))}
    for(const b of document.querySelectorAll('#modes button'))b.setAttribute('aria-pressed',String(b.dataset.mode===T.mode));
    const mine=T.list().filter(t=>T.isCustom(t.id));
    $('customThemes').hidden=!mine.length;
    $('customList').replaceChildren(...mine.map(t=>{
      const item=document.createElement('span');item.className='custom';
      const use=document.createElement('button');use.type='button';use.className='btn';use.textContent=t.label;
      use.setAttribute('aria-pressed',String(t.id===T.id));use.onclick=()=>useTheme(t.id);
      const sw=document.createElement('i');const c=T.resolve(t,T.appearance);sw.style.background=`linear-gradient(135deg,${c.canvas} 50%,${c.accent} 50%)`;use.prepend(sw);
      const del=document.createElement('button');del.type='button';del.className='btn remove';del.setAttribute('aria-label','Remove '+t.label);del.title='Remove';
      del.innerHTML='<svg class="i"><use href="#i-x"/></svg>';del.onclick=()=>removeTheme(t.id);
      item.append(use,del);return item;
    }));
  }
  if(T){
    T.onChange(cur=>{paintPage(cur);renderThemes()});
    paintPage(T.current);renderThemes();
    for(const f of figs){
      const use=()=>{useTheme(f.dataset.theme);if(frame)$('demo').scrollIntoView({behavior:reduce?'auto':'smooth',block:'start'})};
      f.onclick=use;f.onkeydown=e=>{if(e.key==='Enter'||e.key===' '){e.preventDefault();use()}};
    }
    for(const b of document.querySelectorAll('#modes button'))b.onclick=()=>useMode(b.dataset.mode);
  }else{
    // Without the engine (demo/ not built) the theme controls have nothing to do.
    document.querySelector('.theme-tools').hidden=true;
    for(const f of figs){f.removeAttribute('role');f.removeAttribute('tabindex');f.removeAttribute('aria-pressed');f.removeAttribute('aria-label')}
  }

  // Importing: a theme file pasted or opened, checked by the engine as the app checks it.
  const dlg=$('importDialog'),msg=(text,error)=>{$('importMsg').textContent=text;$('importMsg').classList.toggle('error',!!error)};
  $('importOpen').onclick=()=>{msg('');$('importText').value='';dlg.showModal();$('importText').focus()};
  $('importCancel').onclick=()=>dlg.close();
  $('importText').oninput=()=>msg('');
  $('importBrowse').onclick=()=>$('importFile').click();
  $('importFile').onchange=()=>{
    const f=$('importFile').files[0];$('importFile').value='';if(!f)return;
    if(f.size>262144){msg('That file is too large to be a theme.',true);return}
    f.text().then(t=>{$('importText').value=t;msg(f.name)}).catch(e=>msg(String(e),true));
  };
  $('importForm').onsubmit=e=>{
    e.preventDefault();
    try{const saved=T.save(T.parseFile($('importText').value));useTheme(saved.id);dlg.close()}
    catch(err){msg(err.message,true)}
  };

  // ---- The hero: the app itself, running on a made-up drive (demo/) ----
  // Phones get pictures and a link instead, as the app is laid out for a computer's window.
  const demo=$('demo'),line=$('demoLine'),showLine=$('showLine');
  const SHOW={
    search:['Fuzzy search through every file in the scan, in a fraction of a second.','Searching for bundle finds bundle.js in a node_modules folder, 3.9 GiB.'],
    cleanup:['node_modules, build output, caches and AI models, found and cleared in one go.','Clean up lists a Rust build folder, node_modules and the Recycle Bin, 13.5 GiB in all, ready to clear.'],
    activity:['CPU, memory, GPU, network and processes, live.','The Activity tab with CPU, memory, GPU and network charts, eight per-core charts, the graphics card and the network interfaces.'],
  };
  const showButtons=[...document.querySelectorAll('.show button')];
  for(const b of showButtons)b.onclick=()=>{
    const what=b.dataset.show;
    for(const x of showButtons)x.setAttribute('aria-pressed',String(x===b));
    showLine.textContent=SHOW[what][0];
    let app=null;try{app=frame&&frame.contentWindow.demoShow}catch(e){}
    if(app)app(what);
    else{
      const pic=$('heroPicture');
      pic.querySelector('source').srcset=`img/${what}-dark.webp`;
      const img=pic.querySelector('img');img.src=`img/${what}-light.webp`;img.alt=SHOW[what][1];
    }
  };
  if(matchMedia('(min-width: 960px)').matches){
    frame=document.createElement('iframe');
    frame.src='demo/?autoscan';frame.title='KamkmDirStat, running on a made-up drive';
    frame.addEventListener('load',()=>{
      demo.classList.add('live');
      showLine.textContent='The real app, on a made-up drive. Click anything.';
      line.replaceChildren();
      const full=document.createElement('a');full.href='demo/';full.textContent='Open it full screen';line.append(full);
      const f=F();
      if(T&&f){
        // The demo starts in the page's theme, then the page follows changes made in the demo.
        for(const t of T.list())if(T.isCustom(t.id))f.save(t,t.id);
        f.setMode(T.mode);f.setTheme(T.id);
        f.onChange(()=>{
          if(f.isCustom(f.id))T.save(f.find(f.id),f.id);
          if(T.mode!==f.mode)T.setMode(f.mode);
          if(T.id!==f.id)T.setTheme(f.id);
        });
      }
    },{once:true});
    demo.append(frame);
    // The app keeps the window size it is laid out for (1180 wide) and is scaled to the box.
    const fit=()=>{const s=demo.clientWidth/1180;demo.style.setProperty('--demo-scale',String(s));frame.style.height=Math.ceil(demo.clientHeight/s)+'px'};
    fit();if(window.ResizeObserver)new ResizeObserver(fit).observe(demo);else addEventListener('resize',fit);
  }

  // The version comes from GitHub; without it the page reads the same, just less specific.
  fetch(`https://api.github.com/repos/${repo}/releases/latest`,{headers:{Accept:'application/vnd.github+json'}})
    .then(r=>r.ok?r.json():Promise.reject())
    .then(r=>{
      const v=String(r.tag_name||'').replace(/^v/,'');if(!v)return;
      $('releaseLine').textContent=`Version ${v}. An installer for each system, or a version that runs without installing.`;
      $('heroMeta').textContent=`Version ${v} · Windows, Linux and macOS`;
    })
    .catch(()=>{});
})();
