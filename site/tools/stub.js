// Stands in for the Go functions the app binds into its page, so the real interface runs in a
// browser on made-up data, for the website's live demo. Nothing here reads the disk. The scan is
// a generated C: drive that fills in over a few seconds, and deleting, Clean up and ending
// processes change it as they would a real one.
(function(){
  let seed=7;const rnd=()=>{seed=(seed*16807)%2147483647;return (seed-1)/2147483646};
  const GiB=1024**3,MiB=1024**2,KiB=1024;
  // ---- The made-up drive ----
  let nextId=1;const byId=new Map();
  function dir(name,kids){const d={name,dir:true,id:nextId++,kids:kids||[]};byId.set(d.id,d);return d}
  function file(name,size){return {name,size:Math.round(size)}}
  function many(prefix,ext,n,min,max){const out=[];for(let i=0;i<n;i++)out.push(file(prefix+(i+1)+'.'+ext,min+(max-min)*Math.pow(rnd(),2.2)));return out}
  function named(list,ext,min,max){return list.map(n=>file(n+'.'+ext,min+(max-min)*rnd()))}
  function nodeModules(scale){
    const pk=['react-dom','typescript','@next','esbuild','@swc','lightningcss','prettier','eslint','@babel','sharp','lodash','rxjs','webpack','vite','date-fns','@types','tailwindcss','postcss','zod','undici'];
    return dir('node_modules',pk.map(p=>dir(p,[...many('index','js',60,2*KiB,1.2*MiB*scale),...many('chunk','js',40,8*KiB,900*KiB*scale),...many('types','ts',3,4*KiB,300*KiB),file('package.json',3*KiB),...(rnd()<.3?[file('binding.node',30*MiB*scale*rnd())]:[])])));
  }
  function project(name,kind){
    const src=dir('src',[...many('component','tsx',14,2*KiB,40*KiB),...many('util','ts',8,1*KiB,20*KiB)]);
    const kids=[src,file('package.json',2*KiB),file('README.md',6*KiB)];
    if(kind==='rust')kids.push(dir('target',[dir('debug',[...many('lib','rlib',18,2*MiB,140*MiB),file(name+'.exe',48*MiB),file(name+'.pdb',210*MiB)]),dir('release',[...many('lib','rlib',10,1*MiB,60*MiB),file(name+'.exe',22*MiB)])]));
    else{kids.push(nodeModules(kind==='big'?2.4:1));kids.push(dir('.next',[...many('chunk','js',20,40*KiB,3*MiB),...many('page','js',10,30*KiB,1*MiB),file('trace',90*MiB)]))}
    kids.push(dir('public',[...many('hero','png',4,200*KiB,3*MiB),...many('icon','svg',8,1*KiB,8*KiB)]));
    return dir(name,kids);
  }
  const user=dir('Sam',[
    dir('Videos',[dir('Captures',many('Recording ','mp4',14,300*MiB,3.5*GiB)),dir('Projects',[...many('Edit ','mov',6,1*GiB,9*GiB),...many('Export ','mp4',5,400*MiB,2*GiB)])]),
    dir('Pictures',[dir('Camera Roll',many('IMG_','jpg',420,1.5*MiB,9*MiB)),dir('Screenshots',many('Screenshot ','png',260,150*KiB,3*MiB)),dir('Raw',many('DSC_','nef',80,24*MiB,48*MiB))]),
    dir('Music',[dir('Library',many('Track ','flac',180,18*MiB,60*MiB)),dir('Podcasts',many('Episode ','mp3',40,40*MiB,120*MiB))]),
    dir('Downloads',[...named(['ubuntu-24.04-desktop-amd64','Win11_24H2_English_x64','fedora-workstation-41'],'iso',3*GiB,6.2*GiB),...many('setup-','exe',9,40*MiB,900*MiB),...many('archive-','zip',16,20*MiB,2*GiB),...many('statement-','pdf',22,200*KiB,4*MiB)]),
    dir('Documents',[dir('Papers',many('paper-','pdf',90,400*KiB,22*MiB)),dir('Work',[...many('Report ','docx',40,100*KiB,9*MiB),...many('Budget ','xlsx',24,40*KiB,6*MiB),...many('Deck ','pptx',18,4*MiB,120*MiB)])]),
    dir('Projects',[project('storefront','big'),project('dashboard'),project('docs-site'),project('kamkm-cli','rust'),project('tilemap','rust'),project('landing'),project('chat-app','big'),project('blog')]),
    dir('AppData',[
      dir('Local',[
        dir('Docker',[dir('wsl',[file('ext4.vhdx',46*GiB)])]),
        dir('npm-cache',[dir('_cacache',[dir('content-v2',many('blob-','tgz',600,20*KiB,9*MiB))])]),
        dir('pnpm',[dir('store',[dir('v3',many('pkg-','tgz',700,10*KiB,6*MiB))])]),
        dir('Google',[dir('Chrome',[dir('User Data',[dir('Default',[dir('Cache',many('f_','bin',500,40*KiB,4*MiB)),file('History',180*MiB)])])])]),
        dir('JetBrains',[dir('IntelliJIdea2025.2',[dir('caches',many('index-','dat',120,1*MiB,60*MiB))])]),
        dir('Temp',[...many('tmp','tmp',300,4*KiB,40*MiB),...many('crash-','dmp',8,40*MiB,600*MiB)]),
        dir('Packages',[dir('Microsoft.WindowsTerminal',[file('settings.json',30*KiB)]),dir('MicrosoftTeams',many('cache-','bin',120,100*KiB,12*MiB))]),
      ]),
      dir('Roaming',[dir('Code',[dir('CachedData',many('chunk-','bin',80,400*KiB,18*MiB))]),dir('Slack',many('cache-','bin',90,200*KiB,10*MiB)),dir('discord',many('module-','bin',60,1*MiB,30*MiB))]),
    ]),
    dir('.cache',[dir('huggingface',[dir('hub',[dir('models--meta-llama--Llama-3.1-8B',[...many('model-0000','safetensors',4,4.6*GiB,5*GiB),file('tokenizer.json',9*MiB)]),dir('models--stabilityai--sdxl',[...many('unet-','safetensors',2,5*GiB,6.9*GiB),file('vae.safetensors',335*MiB)])])])]),
    dir('.ollama',[dir('models',[dir('blobs',[file('sha256-6a0746a1ec1a',4.7*GiB),file('sha256-8eeb52dfb3bb',8.1*GiB),file('sha256-ff82381e2bea',2*GiB)])])]),
    dir('.cargo',[dir('registry',[dir('cache',many('crate-','crate',500,10*KiB,2*MiB)),dir('src',many('src-','rs',400,4*KiB,400*KiB))])]),
    file('NTUSER.DAT',12*MiB),
  ]);
  const root=dir('C:\\',[
    dir('Users',[user,dir('Public',[dir('Documents',many('shared-','pdf',8,1*MiB,10*MiB))]),dir('Default',[file('NTUSER.DAT',2*MiB)])]),
    dir('Windows',[
      dir('WinSxS',[...many('amd64_microsoft-windows-','dll',700,200*KiB,24*MiB),...many('package_','cab',60,4*MiB,90*MiB)]),
      dir('System32',[...many('sys','dll',900,40*KiB,22*MiB),...many('tool','exe',200,20*KiB,8*MiB),dir('DriverStore',[dir('FileRepository',many('driver','sys',200,40*KiB,60*MiB))])]),
      dir('Installer',many('{installer-','msi',60,4*MiB,300*MiB)),
      dir('Fonts',many('font','ttf',300,40*KiB,22*MiB)),
      dir('SoftwareDistribution',[dir('Download',many('update-','cab',30,10*MiB,700*MiB))]),
      file('MEMORY.DMP',1.8*GiB),
    ]),
    dir('Program Files',[
      dir('NVIDIA Corporation',many('nv','dll',80,1*MiB,90*MiB)),
      dir('Microsoft Office',[dir('root',[dir('Office16',[...many('mso','dll',120,1*MiB,40*MiB),file('WINWORD.EXE',1.9*MiB),file('EXCEL.EXE',62*MiB)])])]),
      dir('Blender Foundation',[dir('Blender 4.4',[...many('lib','dll',40,1*MiB,120*MiB),file('blender.exe',190*MiB)])]),
      dir('Docker',[dir('Docker',[...many('resource','vhdx',1,1.2*GiB,1.4*GiB),...many('bin','exe',12,20*MiB,120*MiB)])]),
      dir('Git',many('git-','exe',60,200*KiB,8*MiB)),
    ]),
    dir('Program Files (x86)',[dir('Steam',[dir('steamapps',[dir('common',[dir('Orbital Drift',[...many('content','pak',12,1.5*GiB,6*GiB),file('OrbitalDrift.exe',140*MiB)]),dir('Hollow Lantern',[...many('data','pak',6,800*MiB,3*GiB)]),dir('Tidewater',[...many('assets','vpk',30,200*MiB,1.8*GiB)])])])])]),
    dir('ProgramData',[dir('Microsoft',[dir('Windows Defender',many('mpengine','vdm',8,40*MiB,200*MiB))]),dir('Package Cache',many('pkg','msi',90,1*MiB,140*MiB))]),
    file('pagefile.sys',16*GiB),file('hiberfil.sys',12.7*GiB),file('swapfile.sys',256*MiB),
  ]);
  const now=()=>performance.now(),clock=()=>Math.floor(Date.now()/1000);
  const ok=v=>Promise.resolve(v),no=text=>Promise.reject(text);
  const DEMO='This demo runs in your browser on made-up files, so it cannot ';

  // ---- The scan ----
  // Each file has a moment in the scan when it is found, roughly in the order the file table
  // lists them, so folders grow together as they would.
  const order=[];
  (function walk(d,parent){d.parent=parent;for(const k of d.kids){if(k.dir)walk(k,d);else{k.parent=d;order.push(k)}}})(root,null);
  order.forEach((f,i)=>{f.at=Math.min(.999,.7*i/order.length+.3*rnd())});
  order.sort((a,b)=>a.at-b.at);
  let shown=0,dirsSeen=0,flat=null;
  // recount adds up every folder from the files the scan has reached that still exist.
  function recount(){
    dirsSeen=0;flat=null;
    (function total(d){
      let s=0,f=0;const live=[];
      for(const k of d.kids){
        if(k.dir){total(k);if(k.files||shown>=1){live.push(k);s+=k.size;f+=k.files}}
        else if(k.at<=shown){live.push(k);s+=k.size;f++}
      }
      live.sort((a,b)=>b.size-a.size);d.live=live;d.size=s;d.files=f;if(f)dirsSeen++;
    })(root);
  }
  const alive=d=>{for(let x=d;x;x=x.parent)if(x.gone)return false;return true};
  function trail(d){const t=[];for(let x=d;x;x=x.parent)t.unshift({id:x.id,name:x.name});return t}
  const join=(dir,name)=>dir.endsWith('\\')?dir+name:dir+'\\'+name;
  function pathOf(d){return d.parent?join(pathOf(d.parent),d.name):d.name}
  function fullSize(d=root){let s=0;for(const k of d.kids)s+=k.dir?fullSize(k):k.size;return s}
  function remove(parent,k){const i=parent.kids.indexOf(k);if(i>=0)parent.kids.splice(i,1);if(k.dir)k.gone=true}

  const SCAN_MS=2600;
  let scan=null;
  function scanTick(){
    if(!scan||scan.final||scan.cancelled)return;
    const p=SCAN_MS?Math.min(1,(now()-scan.start)/SCAN_MS):1;
    shown=p>=1?1:1-Math.pow(1-p,1.5);recount();
    if(p>=1){scan.final=true;scan.seconds=(now()-scan.start)/1000}
  }
  function scanState(){
    scanTick();
    if(!scan||scan.cleared)return {running:false,cleared:true};
    if(!scan.final&&!scan.cancelled){
      const f=order[Math.min(order.length-1,Math.floor(shown*order.length))];
      return {running:true,cancelling:false,mode:'local-ntfs',progress:{mode:'local-ntfs',files:root.files,directories:dirsSeen,bytes:root.size,expectedBytes:scan.expected,currentPath:f&&alive(f.parent)?pathOf(f.parent):''}};
    }
    return {running:false,mode:'local-ntfs',files:root.files,size:root.size,seconds:scan.seconds||0,cancelled:!!scan.cancelled,onDisk:true,progress:{}};
  }
  function mapNode(n,min,budget){
    if(!n.dir)return {n:n.name,s:n.size};
    const out={n:n.name,s:n.size,d:true,i:n.id,c:[]};let other=0;
    for(const k of n.live){if(k.size<min||budget.left<=0){other+=k.size;continue}budget.left--;out.c.push(mapNode(k,min,budget))}
    if(other)out.o=other;if(!out.c.length)delete out.c;return out;
  }
  function view(id){
    let d=byId.get(id)||root;while(!alive(d))d=d.parent;
    const entries=d.live.slice(0,500).map(k=>k.dir?{name:k.name,size:k.size,dir:true,id:k.id,files:k.files}:{name:k.name,size:k.size});
    return {id:d.id,trail:trail(d),size:d.size,files:d.files,items:d.live.length,entries,map:mapNode(d,d.size/4000,{left:12000})};
  }
  // Every file and folder the scan holds, for search and Clean up.
  function flatList(){
    if(flat)return flat;flat=[];
    (function walk(d,p){for(const k of d.live){flat.push({k,parent:d,path:p});if(k.dir)walk(k,join(p,k.name))}})(root,root.name);
    return flat;
  }

  // ---- Deleting ----
  let del={seq:0,running:false};
  function deleteState(){
    if(del.running&&now()>=del.until){
      del.running=false;
      if(!del.node||!del.parent.kids.includes(del.node))del.error=del.name+' is no longer there.';
      else{del.freed=del.node.size;remove(del.parent,del.node);recount()}
    }
    return {seq:del.seq,running:del.running,name:del.name,freed:del.freed||0,error:del.error||''};
  }

  // ---- Search: letters in order, as the app matches them, largest first ----
  let searchSeq=0,searchQ=null;
  function fuzzy(name,q){const n=name.toLowerCase(),out=[];let i=0;for(const c of q.toLowerCase().replace(/\s+/g,'')){i=n.indexOf(c,i);if(i<0)return null;out.push(i++)}return out}
  function search(q){
    const text=(q&&q.text)||'',hits=[],list=flatList();
    for(const f of list){const m=text?fuzzy(f.k.name,text):[];if(!m)continue;if(!text&&f.k.dir)continue;hits.push({name:f.k.name,path:f.path,size:f.k.size,dir:!!f.k.dir,id:f.k.id||0,parent:f.parent.id,match:m})}
    hits.sort((a,b)=>b.size-a.size);
    const exts=new Map();for(const f of list)if(!f.k.dir){const e=(f.k.name.match(/\.([^.]+)$/)||[])[1]||'';const x=exts.get(e)||{ext:e,size:0,files:0};x.size+=f.k.size;x.files++;exts.set(e,x)}
    return {hits:hits.slice(0,1000),total:hits.length,totalSize:hits.reduce((a,h)=>a+h.size,0),files:!text,types:[...exts.values()].sort((a,b)=>b.size-a.size)};
  }

  // ---- Clean up: found in the made-up drive by name, cleared a folder at a time ----
  const cleanNodes=new Map();
  function cleanItems(){
    const named=n=>flatList().filter(f=>f.k.dir&&f.k.name===n&&f.k.size);
    const item=(id,group,name,detail,list,note)=>{cleanNodes.set(id,list);return {id,group,name,detail,note,size:list.reduce((a,f)=>a+f.k.size,0),paths:list.map(f=>({path:join(f.path,f.k.name),size:f.k.size}))}};
    const proj=named('node_modules'),target=named('target'),next=named('.next');
    const n=(list,what)=>list.length===1?'1 project':list.length+' projects';
    return [
      item('nm','projects','node_modules',`${n(proj)} · npm, pnpm or yarn install brings them back`,proj),
      item('tg','projects','Rust target folders',`${n(target)} · cargo build makes them again`,target),
      item('nx','projects','.next build output',`${n(next)} · next build makes it again`,next),
      item('npm','packages','npm cache','Packages npm downloaded',named('npm-cache')),
      item('pnpm','packages','pnpm store','Packages pnpm downloaded',named('pnpm')),
      item('cargo','packages','Cargo registry','Crates Cargo downloaded',named('registry')),
      item('jb','build','JetBrains caches','Indexes rebuilt when a project opens',named('caches')),
      item('code','build','VS Code cached data','',named('CachedData')),
      item('chrome','browsers','Chrome cache','Pages load more slowly at first',named('Cache')),
      item('hf','models','Hugging Face models','Llama 3.1 8B, SDXL',named('huggingface'),'Downloaded again when a program needs them, which can take a long time.'),
      item('ol','models','Ollama models','3 models',named('.ollama'),'Downloaded again with ollama pull.'),
      item('tmp','system','Temporary files','Not changed for 7 days',named('Temp')),
    ].filter(i=>i.size);
  }
  let clean={seq:0,finding:false,found:false,cleaning:false,cleared:false,freed:0,done:0,total:0,queue:[]};
  function cleanState(){
    const t=now();
    if(clean.finding&&t>=clean.findUntil){clean.finding=false;clean.found=true}
    if(clean.cleaning){
      const reached=clean.total*(clean.ms?Math.min(1,(t-clean.start)/clean.ms):1);let changed=false;
      while(clean.queue.length&&clean.done+clean.queue[0].k.size<=reached+1){const f=clean.queue.shift();clean.done+=f.k.size;clean.freed+=f.k.size;remove(f.parent,f.k);changed=true}
      if(!clean.queue.length){clean.cleaning=false;clean.cleared=true}
      if(changed)recount();
      clean.shownDone=Math.max(clean.done,reached);
    }
    return {seq:clean.seq,finding:clean.finding,cleaning:clean.cleaning,cancelling:false,found:clean.found,homeIn:true,items:clean.found?cleanItems():[],
      done:clean.shownDone||0,total:clean.total,current:clean.queue.length?join(clean.queue[0].path,clean.queue[0].k.name):'',cleared:clean.cleared,freed:clean.freed};
  }
  function startCleanup(ids){
    cleanItems();const queue=[];for(const id of ids)for(const f of cleanNodes.get(id)||[])queue.push(f);
    const total=queue.reduce((a,f)=>a+f.k.size,0);
    Object.assign(clean,{cleaning:true,cleared:false,freed:0,done:0,shownDone:0,total,queue,start:now(),ms:Math.min(4000,900+queue.length*160)});
  }

  // ---- Activity ----
  // Ending a process takes its processor and memory use with it, and freeing the cache empties it.
  const procs=[['Code.exe',2.1*GiB,'Sam',9],['chrome.exe',1.6*GiB,'Sam',7.7],['vmmemWSL',3.8*GiB,'Sam',6.4],['Docker Desktop.exe',420*MiB,'Sam',5.1],['node.exe',780*MiB,'Sam',3.8],['rust-analyzer.exe',1.1*GiB,'Sam',2.5],['Slack.exe',520*MiB,'Sam',1],['Spotify.exe',310*MiB,'Sam',.9],['explorer.exe',180*MiB,'Sam',.9],['MsMpEng.exe',260*MiB,'SYSTEM',.8,true],['dwm.exe',140*MiB,'DWM-1',.8,true],['svchost.exe',90*MiB,'SYSTEM',.7,true],['cargo.exe',240*MiB,'Sam',.7],['ollama.exe',5.1*GiB,'Sam',.7],['KamkmDirStat.exe',64*MiB,'Sam',.6,true],['WindowsTerminal.exe',120*MiB,'Sam',.6],['SearchHost.exe',150*MiB,'Sam',.5],['steam.exe',210*MiB,'Sam',.5]]
    .map(([name,rss,user,cpu,prot],k)=>({pid:1200+k*412,start:1000+k,name,user,own:user==='Sam',cpu,rss,protected:!!prot,cmd:name==='node.exe'?'node .\\node_modules\\next\\dist\\bin\\next dev':name==='cargo.exe'?'cargo build --release':name==='ollama.exe'?'ollama serve':''}));
  const has=name=>procs.some(p=>p.name===name);
  const START=clock();let mseq=0,cacheLeft=1,results=[],last=null,lastAt=-1e9;
  function wave(i,base,amp,speed){return Math.max(0,Math.min(100,base+amp*Math.sin(i*speed)+amp*.6*Math.sin(i*speed*2.7+1)+(rnd()-.5)*amp*.8))}
  function sample(){
    const i=++mseq;
    const ps=procs.map((p,k)=>({pid:p.pid,start:p.start,name:p.name,user:p.user,own:p.own,protected:p.protected,cmd:p.cmd,
      cpu:Math.max(0,p.cpu*(1+.5*Math.sin(i*.21+k*1.7))+(rnd()-.5)*1.4),rss:p.rss*(1+(rnd()-.5)*.04)}));
    const total=Math.min(98,2+ps.reduce((a,p)=>a+p.cpu,0));
    const cores=Array.from({length:16},(_,c)=>wave(i+c*3,total+(c%4===0?14:-5),14,.17+c*.013));
    const memTotal=32*GiB,used=2.6*GiB+ps.reduce((a,p)=>a+p.rss,0),cached=Math.min(memTotal-used-GiB,7.2*GiB*cacheLeft);
    cacheLeft=Math.min(1,cacheLeft+.006);
    const llm=has('ollama.exe'),t=clock();
    return {time:t,uptime:3*86400+5*3600+(t-START),
      cpu:{total,user:total*.72,system:total*.28,cores},
      memory:{total:memTotal,used,cached,free:memTotal-used-cached,available:memTotal-used,dirty:120*MiB,commitUsed:used+6*GiB,commitLimit:48*GiB},
      gpus:[{name:'NVIDIA GeForce RTX 4070',vendor:'NVIDIA',util:wave(i,llm?28:6,llm?20:4,.12),memUsed:(llm?5.4:1.1)*GiB,memTotal:12*GiB,temp:(llm?58:44)+6*Math.sin(i*.1),power:(llm?96:24)+(llm?40:6)*Math.sin(i*.12)}],
      network:[{name:'Wi-Fi',rx:Math.max(0,((has('chrome.exe')?2.4:.3)+2*Math.sin(i*.19)+rnd())*MiB),tx:Math.max(0,(.5+.4*Math.sin(i*.23+2))*MiB),rxTotal:41.2*GiB,txTotal:6.9*GiB},{name:'vEthernet (WSL)',rx:120*KiB*rnd(),tx:60*KiB*rnd(),rxTotal:2.1*GiB,txTotal:1.4*GiB},{name:'Bluetooth Network Connection',rx:0,tx:0,rxTotal:0,txTotal:0}],
      processes:ps};
  }
  window.__sample=sample;
  // A new sample once a second, however often the page asks.
  function monitorState(){
    if(now()-lastAt>=950){last=sample();lastAt=now();addPoint(last)}
    const r=results;results=[];
    return {running:true,machine:'local',hello,seq:mseq,sample:last,results:r};
  }
  function monitorAction(a){
    if(a.type==='kill'){
      setTimeout(()=>{
        const k=procs.findIndex(p=>p.pid===a.pid),p=procs[k];
        if(!p){results.push({id:a.id,ok:false,message:'That process has already exited.'});return}
        procs.splice(k,1);
        addEvent({type:'process_exit',severity:'info',title:p.name+' exited',message:`${p.name} (PID ${p.pid}) exited.`,process:{pid:p.pid,name:p.name,user:p.user,cmd:p.cmd,cpu:p.cpu,rss:Math.round(p.rss),mem:100*p.rss/(32*GiB)}});
        results.push({id:a.id,ok:true,message:`Ended ${p.name} (PID ${p.pid}).`});
      },450);
    }else if(a.type==='dropcaches'){
      const freed=7.2*GiB*cacheLeft*.75;cacheLeft*=.25;
      setTimeout(()=>results.push({id:a.id,ok:true,message:'Freed '+(freed/GiB).toFixed(1)+' GB of standby memory.'}),300);
    }else setTimeout(()=>results.push({id:a.id,ok:false,message:DEMO+'do that.'}),100);
    return ok(null);
  }

  // ---- History: three days made up from a working routine, then the samples taken here ----
  let points=[],events=[],eventId=0;
  const hourOf=t=>{const d=new Date(t*1000);return d.getHours()+d.getMinutes()/60};
  const bump=(h,from,to)=>h>=from&&h<to?Math.sin(Math.PI*(h-from)/(to-from)):0;
  function addEvent(e){events.push({id:'e'+(++eventId),time:e.time||Date.now()/1000,...e})}
  function addPoint(s){
    points.push({time:s.time,cpu:s.cpu.total,memory:100*s.memory.used/s.memory.total,gpu:s.gpus[0].util,rx:s.network[0].rx,tx:s.network[0].tx,diskRead:2*MiB*rnd(),diskWrite:1.2*MiB*rnd()});
  }
  (function madeUpHistory(){
    // As the app keeps it: a sample a second for the last six hours, 10-second averages before.
    // It runs up to the moment the page opened, so the live samples carry straight on.
    const end=clock(),detail=end-6*3600;
    // The last two hours lead into what the live samples show, whatever the time of day.
    const mix=(t,a,b)=>{const w=Math.max(0,1-(end-t)/7200);return a*(1-w)+b*w};
    const live=t=>({cpu:46+6*Math.sin(t*.21)+3*Math.sin(t*.047)+(rnd()-.5)*3,memory:52+.6*Math.sin(t*.01),gpu:28+14*Math.sin(t*.12)+(rnd()-.5)*8,
      rx:(2.9+2*Math.sin(t*.19)+rnd()-.5)*MiB,tx:(.5+.4*Math.sin(t*.23))*MiB});
    let slow=0,slowAt=0;
    for(let t=end-3*86400;t<end;t+=t<detail?10:1){
      const h=hourOf(t),work=bump(h,8.5,18.5),play=bump(h,20,23.5),night=h<7?1:0;
      // A slow wander shared by every metric, with a build now and then while working.
      if(t-slowAt>=60){slow=slow*.7+(rnd()-.5)*.6;slowAt=t}
      const r=.5+slow,build=work&&Math.sin(t/1700)>.97?45:0,l=live(t);
      points.push({time:t,cpu:Math.max(0,mix(t,Math.min(99,4+38*work+22*play+build+8*r-3*night+(rnd()-.5)*4),l.cpu)),memory:mix(t,Math.min(95,34+30*work+18*play+4*r),l.memory),
        gpu:Math.max(0,mix(t,Math.min(99,3+70*play+12*work*r),l.gpu)),rx:Math.max(0,mix(t,(.05+3*work*r+6*play*r)*MiB,l.rx)),tx:Math.max(0,mix(t,(.02+.6*work*r+.4*play*r)*MiB,l.tx)),
        diskRead:(.2+8*work*r)*MiB,diskWrite:(.1+4*work*r)*MiB});
    }
    const day=t=>{const d=new Date(t*1000);d.setHours(0,0,0,0);return d.getTime()/1000};
    const proc=(name,pid,cmd)=>({pid,name,user:'Sam',cmd:cmd||'',cpu:0,rss:0,mem:0});
    for(const back of [2,1,0]){
      const d=day(end)-back*86400,at=h=>d+h*3600;
      const seen=[
        [at(8.6),'process_start','info','Code.exe started','',proc('Code.exe',9120)],
        [at(8.7),'process_start','info','chrome.exe started','',proc('chrome.exe',10440)],
        [at(11.2),'process_start','info','cargo.exe started','',proc('cargo.exe',15380,'cargo build --release')],
        [at(11.21),'resource_cpu','warning','CPU is high','CPU stayed at or above 90% for 30 seconds (now 96%).',null,{metric:'cpu',value:96,threshold:90}],
        [at(11.3),'process_exit','info','cargo.exe exited','cargo.exe (PID 15380) exited.',proc('cargo.exe',15380)],
        [at(14.4),'process_new','notice','New executable: tilemap.exe','C:\\Users\\Sam\\Projects\\tilemap\\target\\debug\\tilemap.exe ran for the first time.',proc('tilemap.exe',18220)],
        [at(14.41),'process_unsigned','warning','Unverified executable: tilemap.exe','C:\\Users\\Sam\\Projects\\tilemap\\target\\debug\\tilemap.exe has no Authenticode signature that Windows can verify.',proc('tilemap.exe',18220)],
        [at(20.4),'process_start','info','OrbitalDrift.exe started','',proc('OrbitalDrift.exe',21604)],
        [at(21.1),'resource_gpu','warning','GPU is high','GPU stayed at or above 90% for 30 seconds (now 97%).',null,{metric:'gpu',value:97,threshold:90}],
        [at(23.2),'process_exit','info','OrbitalDrift.exe exited','OrbitalDrift.exe (PID 21604) exited.',proc('OrbitalDrift.exe',21604)],
      ];
      for(const [time,type,severity,title,message,process,extra] of seen)if(time<end)addEvent({time,type,severity,title,message,...(process?{process}:{}),...(extra||{})});
    }
    events.sort((a,b)=>a.time-b.time);
  })();
  function history(q){
    const to=q.to>0?q.to:Date.now()/1000,from=q.from>0?q.from:to-3600,limit=Math.min(2000,q.points||600);
    const inRange=points.filter(p=>p.time>=from&&p.time<=to);let out=inRange;
    if(inRange.length>limit){
      const width=(to-from)/limit,buckets=new Map();
      for(const p of inRange){const b=Math.min(limit-1,Math.floor((p.time-from)/width));const x=buckets.get(b);if(x){x.n++;for(const k in p)x.sum[k]+=p[k]}else buckets.set(b,{n:1,sum:{...p}})}
      out=[...buckets.values()].map(({n,sum})=>{const o={};for(const k in sum)o[k]=sum[k]/n;return o});
    }
    const ev=[];
    for(let i=events.length-1;i>=0&&ev.length<(q.eventLimit||1000);i--){
      const e=events[i],group=e.type==='process_new'||e.type==='process_unsigned'||e.type.startsWith('resource_')?'alerts':'processes';
      if(e.time<from||e.time>to||q.eventType&&q.eventType!==group&&q.eventType!==e.type)continue;ev.push(e);
    }
    const res={machine:'local',from,to,oldest:points.length?points[0].time:0,newest:points.length?points[points.length-1].time:0,points:out,events:ev};
    if(q.processTime>0&&points.length&&q.processTime>=points[0].time){
      const p=points.reduce((a,b)=>Math.abs(b.time-q.processTime)<Math.abs(a.time-q.processTime)?b:a),busy=p.cpu/40;
      res.processTime=p.time;
      res.processes=procs.map(x=>({pid:x.pid,name:x.name,user:x.user,cmd:x.cmd,cpu:Math.max(0,x.cpu*busy*(.6+.8*rnd())),rss:Math.round(x.rss),mem:100*x.rss/(32*GiB)}));
    }
    return res;
  }

  // ---- Opening files: only copying a path works here ----
  let open={seq:0};
  function startOpen(req){
    const d=byId.get(req.dir)||root,path=req.name?join(pathOf(d),req.name):pathOf(d);
    const what={reveal:'show files in Explorer',openwith:'open files',open:req.name?'open files':'open folders in Explorer'}[req.action]||'do that';
    open={seq:open.seq+1,running:false,name:req.name||d.name,path,...(req.action==='path'?{}:{error:DEMO+what+'. The app does.'})};
    return ok(open.seq);
  }

  recount();
  const hello={platform:'windows',privilege:'admin',system:'Windows 11 Pro · 16 logical processors',host:'WORKSTATION',user:'Sam',cpuModel:'AMD Ryzen 7 7840HS'};
  Object.assign(window,{
    appPlatform:()=>ok('windows'),
    listDrives:()=>ok([{path:'C:\\',label:'Windows',kind:'fixed',fileSystem:'NTFS',total:1000*GiB,free:1000*GiB-fullSize()},{path:'D:\\',label:'Games',kind:'network',fileSystem:'NTFS',total:2000*GiB,free:640*GiB}]),
    // Servers cannot be reached from a web page.
    startResolve:()=>ok(null),
    resolveStatus:()=>ok({running:false,error:DEMO+'connect to servers. The app connects over SSH.'}),
    startFingerprint:()=>ok(null),fingerprintStatus:()=>ok({running:false,error:DEMO+'connect to servers.'}),trustHostKey:()=>ok(null),
    startScan:()=>{shown=0;recount();scan={start:now(),expected:fullSize()};scanTick();return ok(null)},
    scanStatus:()=>ok(scanState()),
    cancelScan:()=>{if(scan&&!scan.final){scanTick();scan.cancelled=true;scan.seconds=(now()-scan.start)/1000}return ok(null)},
    clearResults:()=>{if(scan)scan.cleared=true;return ok(null)},
    startView:(t,id)=>{window.__view=id;return ok(null)},
    viewStatus:()=>ok({running:false,view:view(window.__view)}),
    startSearch:(t,q)=>{searchQ=q;return ok(++searchSeq)},
    searchStatus:()=>ok({seq:searchSeq,result:search(searchQ)}),
    startDelete:({dir,name})=>{const d=byId.get(dir)||root;del={seq:del.seq+1,running:true,until:now()+500,name,parent:d,node:d.kids.find(k=>k.name===name)};return ok(del.seq)},
    deleteStatus:()=>ok(deleteState()),
    startCleanupFind:()=>{clean.seq++;Object.assign(clean,{finding:true,found:false,cleared:false,findUntil:now()+900});return ok(null)},
    cleanupStatus:()=>ok(cleanState()),
    startCleanup:ids=>{startCleanup(ids);return ok(null)},
    cancelCleanup:()=>{clean.queue=[];return ok(null)},
    revealCleanupPath:()=>no(DEMO+'show files in Explorer. The app does.'),
    startOpen,openStatus:()=>ok(open),cancelOpen:()=>ok(null),
    startMonitor:()=>ok(null),stopMonitor:()=>ok(null),
    monitorStatus:()=>ok(monitorState()),
    monitorAction:(t,a)=>monitorAction(a),
    monitorHistory:q=>ok(history(q||{})),
    historyMachines:()=>ok([{key:'local',local:true,newest:points.length?points[points.length-1].time:0}]),
    clearMonitorHistory:()=>{points=[];events=[];return ok(null)},
    driveIndexStatus:()=>ok(null),
    refreshDriveIndex:()=>no(DEMO+'read your drives.'),setupIndexService:()=>no(DEMO+'install services.'),
    restartElevated:()=>no(DEMO+'restart as administrator.'),
    // saveSettings is left out, so the page keeps its settings in this browser.
    setWindowLook:()=>ok(null),
  });
})();
