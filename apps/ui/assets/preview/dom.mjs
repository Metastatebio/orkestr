// Small DOM helpers shared by the viewers. Text from a file only ever reaches the
// page as text nodes.
export function el(tag,props={},...children){
  const node=document.createElement(tag);
  for(const [key,value]of Object.entries(props)){
    if(value==null)continue;
    if(key in node&&key!=='list')node[key]=value;else node.setAttribute(key,value);
  }
  node.append(...children);return node;
}
export const button=(label,onclick,props={})=>el('button',{type:'button',onclick,...props},label);
export const size=bytes=>bytes<1000?`${bytes} B`:bytes<1e6?`${Math.ceil(bytes/1000)} KB`:`${(bytes/1e6).toFixed(1)} MB`;
export function debounce(run,wait){let timer;const call=()=>{clearTimeout(timer);timer=setTimeout(run,wait);};call.cancel=()=>clearTimeout(timer);return call;}

/** Calls enter/leave as blocks come within a screen of the visible part of the scroller. */
export function watchBlocks(scroller,blocks,enter,leave){
  const near=new Set(),index=new Map(blocks.map((block,i)=>[block,i]));
  const observer=new IntersectionObserver(changes=>{
    for(const {target,isIntersecting}of changes){
      const i=index.get(target);
      if(isIntersecting&&!near.has(i)){near.add(i);enter(i);}
      else if(!isIntersecting&&near.delete(i))leave(i);
    }
  },{root:scroller,rootMargin:'100% 50%'});
  for(const block of blocks)observer.observe(block);
  return {near,close:()=>observer.disconnect()};
}
/** Runs a change that may resize a block above the visible part, without moving what is being read. */
export function keepPlace(scroller,block,change){
  const top=scroller.getBoundingClientRect().top,before=block.getBoundingClientRect();
  change();
  const grown=block.getBoundingClientRect().height-before.height;
  if(grown&&before.top<top)scroller.scrollTop+=grown;
}
/** Pinch, double tap, trackpad and button zoom. `apply(zoom)` resizes the content; the point under the fingers stays put. */
export function zoomable(scroller,content,apply,{max=8,min=1}={}){
  let zoom=1,pinch=null,tap={time:0,x:0,y:0};
  const set=(next,x=scroller.clientWidth/2,y=scroller.clientHeight/2)=>{
    next=Math.min(max,Math.max(min,next));if(next===zoom)return;
    const left=scroller.scrollLeft+x-content.offsetLeft,top=scroller.scrollTop+y-content.offsetTop,ratio=next/zoom;
    zoom=next;apply(zoom);
    scroller.scrollLeft=content.offsetLeft+left*ratio-x;scroller.scrollTop=content.offsetTop+top*ratio-y;
  };
  const point=(x,y)=>{const box=scroller.getBoundingClientRect();return [x-box.left,y-box.top];};
  const spread=([a,b])=>Math.hypot(a.clientX-b.clientX,a.clientY-b.clientY);
  const middle=([a,b])=>point((a.clientX+b.clientX)/2,(a.clientY+b.clientY)/2);
  const toggle=(x,y)=>set(zoom>1.05?1:2.5,x,y);
  scroller.addEventListener('touchstart',event=>{if(event.touches.length===2)pinch={zoom,spread:spread(event.touches)};},{passive:true});
  scroller.addEventListener('touchmove',event=>{
    if(!pinch||event.touches.length!==2)return;
    event.preventDefault();set(pinch.zoom*spread(event.touches)/pinch.spread,...middle(event.touches));
  },{passive:false});
  scroller.addEventListener('touchend',event=>{
    if(pinch){if(event.touches.length<2)pinch=null;tap.time=0;return;}
    const {clientX:x,clientY:y}=event.changedTouches[0],time=event.timeStamp;
    if(time-tap.time<300&&Math.hypot(x-tap.x,y-tap.y)<30){event.preventDefault();toggle(...point(x,y));tap.time=0;}
    else tap={time,x,y};
  });
  // Safari's own page zoom would otherwise run along with the pinch.
  scroller.addEventListener('gesturestart',event=>event.preventDefault());
  scroller.addEventListener('dblclick',event=>toggle(...point(event.clientX,event.clientY)));
  scroller.addEventListener('wheel',event=>{if(!event.ctrlKey&&!event.metaKey)return;event.preventDefault();set(zoom*Math.exp(-event.deltaY/200),...point(event.clientX,event.clientY));},{passive:false});
  return {
    get zoom(){return zoom;},
    controls:()=>[button('\u2212',()=>set(zoom/1.4),{ariaLabel:'Zoom out'}),button('+',()=>set(zoom*1.4),{ariaLabel:'Zoom in'})],
  };
}

/** Web and mail links open in a new tab; anything else stays text. The real address is the
 * tooltip, and its host follows the label where the label reads like another address. */
export function webLink(address,...children){
  const node=el('span',{},...children);let target=null;
  try{if(/^(https?:\/\/|mailto:)/i.test(address??''))target=new URL(address);}catch{/* Not an address. */}
  if(!target)return node;
  const host=target.protocol==='mailto:'?target.pathname.split('@').pop().toLowerCase():target.hostname,same=name=>name.toLowerCase().replace(/^www\./,'')===host.replace(/^www\./,'');
  const named=node.textContent.match(/(?:[\p{L}\p{N}-]+\.)+[\p{L}]{2,}/gu)??[];
  return el('span',{},el('a',{href:target.href,title:target.href,target:'_blank',rel:'noopener noreferrer'},...node.childNodes),...(named.every(same)?[]:[` (${host})`]));
}
/** `await breathe()` in a long loop lets the page answer taps in between. */
export function breather(pause){let since=performance.now();return async()=>{if(performance.now()-since>25){await pause();since=performance.now();}};}
