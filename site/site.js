(function(){
  const repo='Kamkmgamer/KamkmDirStat',base=`https://github.com/${repo}/releases/latest/download/`;
  const $=id=>document.getElementById(id);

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

  // Tour tabs, with arrow keys moving between them.
  const tabs=[...document.querySelectorAll('[role=tab]')];
  function select(tab){
    for(const t of tabs){const on=t===tab;t.setAttribute('aria-selected',String(on));t.tabIndex=on?0:-1;$(t.getAttribute('aria-controls')).hidden=!on}
  }
  tabs.forEach((t,i)=>{
    t.onclick=()=>select(t);
    t.onkeydown=e=>{const d=e.key==='ArrowRight'?1:e.key==='ArrowLeft'?-1:0;if(!d)return;e.preventDefault();const n=tabs[(i+d+tabs.length)%tabs.length];select(n);n.focus()};
  });

  // On a wide screen the hero is the app itself, running on a made-up drive (demo/). Phones get
  // the picture and a link, as the app is laid out for a computer's window.
  const demo=$('demo'),line=$('demoLine'),reduce=matchMedia('(prefers-reduced-motion: reduce)').matches;
  if(matchMedia('(min-width: 960px)').matches){
    const frame=document.createElement('iframe');
    frame.src='demo/?autoscan';frame.title='KamkmDirStat, running on a made-up drive';
    frame.addEventListener('load',()=>{
      demo.classList.add('live');
      line.replaceChildren('The real app, on a made-up drive. Click anything. ');
      const full=document.createElement('a');full.href='demo/';full.textContent='Open it full screen';line.append(full);
      themePicker(frame);
    },{once:true});
    demo.append(frame);
  }
  // The theme pictures switch the demo's theme.
  function themePicker(frame){
    const app=()=>{try{return frame.contentWindow.Theme}catch(e){return null}};
    if(!app())return;
    const figs=[...document.querySelectorAll('.themes [data-theme]')];
    const mark=()=>{const id=app()&&app().id;for(const f of figs){const on=f.dataset.theme===id;f.classList.toggle('on',on);f.setAttribute('aria-pressed',String(on))}};
    for(const f of figs){
      const name=f.querySelector('figcaption').textContent;
      f.tabIndex=0;f.setAttribute('role','button');f.setAttribute('aria-label','Use '+name+' in the demo');
      const use=()=>{const t=app();if(!t)return;t.setTheme(f.dataset.theme);mark();demo.scrollIntoView({behavior:reduce?'auto':'smooth',block:'start'})};
      f.onclick=use;f.onkeydown=e=>{if(e.key==='Enter'||e.key===' '){e.preventDefault();use()}};
    }
    document.querySelector('.themes').classList.add('pickable');$('themeHint').hidden=false;mark();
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
