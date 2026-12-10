// ---- Look changes ----
// A theme or mode change opens as a circle from the press, edged by a ring that grows with it (the View
// Transitions API in WebView2). Without the API, or with reduced motion, the change simply happens.
let lastPress=null;
window.addEventListener('pointerdown',e=>{lastPress={x:e.clientX,y:e.clientY,at:performance.now()}},{capture:true,passive:true});
function revealChange(update){
  const reduced=typeof matchMedia==='function'&&matchMedia('(prefers-reduced-motion: reduce)').matches;
  if(typeof document.startViewTransition!=='function'||reduced){update();return}
  let x=innerWidth/2,y=innerHeight/2;
  if(lastPress&&performance.now()-lastPress.at<1000){x=lastPress.x;y=lastPress.y}
  else{const f=document.activeElement;if(f&&f!==document.body){const r=(f.closest('label')||f).getBoundingClientRect();x=r.left+r.width/2;y=r.top+r.height/2}}
  const radius=Math.hypot(Math.max(x,innerWidth-x),Math.max(y,innerHeight-y)),root=document.documentElement;
  let ring=null;
  root.dataset.viewTransition='reveal';
  const t=document.startViewTransition(()=>{
    update();
    ring=document.createElement('div');ring.className='view-transition-ring';
    ring.style.setProperty('--ring-x',x+'px');ring.style.setProperty('--ring-y',y+'px');ring.style.setProperty('--ring-r',radius+'px');
    document.body.append(ring);
  });
  t.ready.then(()=>root.animate({clipPath:[`circle(0px at ${x}px ${y}px)`,`circle(${radius}px at ${x}px ${y}px)`]},{duration:460,easing:'cubic-bezier(0.22, 1, 0.36, 1)',pseudoElement:'::view-transition-new(root)'})).catch(()=>{});
  t.finished.finally(()=>{if(ring)ring.remove();delete root.dataset.viewTransition});
}
