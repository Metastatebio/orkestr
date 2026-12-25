// The browser's Back, and the back gesture of a phone, close what the viewer opened
// last. Each open level has one history entry that carries its depth. While the viewer
// is open, the app's own router does not see these steps.
const KEY='fileViewer',depth=()=>history.state?.[KEY]??0;
let viewer=null,ours=0;

addEventListener('popstate',event=>{
  if(performance.now()<ours){ours=0;event.stopImmediatePropagation();return;}
  if(!viewer)return;
  event.stopImmediatePropagation();viewer(depth());
},{capture:true});

/** `leave(depth)` closes every level above depth. */
export function trackBack(leave){viewer=leave;}
export function entered(level){try{history.pushState({[KEY]:level},'');}catch{/* The browser limits how often; Back then leaves one step earlier. */}}
/** Levels were closed; `tidy` also takes back their entries, which a page that is moving on must not do. */
export function left(level,tidy=true){
  if(!level)viewer=null;if(!tidy)return;
  const steps=depth()-level;if(steps>0){ours=performance.now()+1000;history.go(-steps);}
}
