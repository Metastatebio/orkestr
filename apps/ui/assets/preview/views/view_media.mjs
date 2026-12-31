import {button,el,size,zoomable} from '../dom.mjs';
import {pixels} from '../detect.mjs';

const MAX_PIXELS=100e6,MAX_SVG=10*1024*1024;
const ONLY_SAFARI={'image/heic':'HEIC photos','image/heif':'HEIF photos','image/tiff':'TIFF pictures'};

async function address(file,cleanup){
  // An SVG opened on its own would run its scripts with this site's rights; from a
  // data address it has no rights at all, and inside <img> it never runs scripts.
  if(file.type==='image/svg+xml')return new Promise((resolve,reject)=>{const reader=new FileReader();reader.onload=()=>resolve(reader.result);reader.onerror=()=>reject(reader.error);reader.readAsDataURL(new Blob([file.blob],{type:file.type}));});
  const value=URL.createObjectURL(new Blob([file.blob],{type:file.type}));cleanup.push(()=>URL.revokeObjectURL(value));return value;
}
export async function imageView({stage,tools,explain,reload,whole},file){
  const dimensions=pixels(new Uint8Array(await file.blob.slice(0,512*1024).arrayBuffer()),file.type),total=dimensions?dimensions[0]*dimensions[1]:0;
  if(!whole&&total>MAX_PIXELS){explain(`This picture has ${Math.round(total/1e6).toLocaleString()} megapixels (${dimensions.join(' \u00d7 ')}). Showing it can use up the memory of a phone.`,button('Show anyway',()=>reload({whole:true})));return;}
  if(file.type==='image/svg+xml'&&file.blob.size>MAX_SVG){explain(`SVG pictures over ${size(MAX_SVG)} are not drawn.`);return;}
  const cleanup=[],image=el('img',{className:'fp-image',alt:file.name,draggable:false}),scroller=el('div',{className:'fp-scroll fp-center',tabIndex:0},image);
  image.src=await address(file,cleanup);
  try{await image.decode();}
  catch{
    cleanup.forEach(run=>run());const kind=ONLY_SAFARI[file.type];
    explain(kind?`This browser cannot show ${kind}. Safari can; elsewhere use Download.`:'This picture is damaged or in a format this browser cannot show.');return;
  }
  const natural=[image.naturalWidth||300,image.naturalHeight||300];
  const drawing=file.type==='image/svg+xml',fit=()=>Math.min(drawing?1000:natural[0],stage.clientWidth,stage.clientHeight*natural[0]/natural[1]);
  const apply=value=>{image.style.width=`${fit()*value}px`;};
  apply(1);stage.replaceChildren(scroller);
  const zoom=zoomable(scroller,image,apply,{max:Math.max(8,2*natural[0]/fit())});
  tools.append(...zoom.controls(),...(drawing?[]:[el('span',{className:'fp-count'},natural.join(' \u00d7 '))]));
  const resize=new ResizeObserver(()=>apply(zoom.zoom));resize.observe(stage);cleanup.push(()=>resize.disconnect());
  return ()=>cleanup.forEach(run=>run());
}
export async function mediaView({stage,explain},file){
  const cleanup=[],player=el(file.kind,{className:'fp-media',controls:true,preload:'metadata'});
  player.setAttribute('playsinline','');
  player.addEventListener('error',()=>explain(`This browser cannot play this ${file.kind} format (${file.type}). Use Download.`));
  player.src=await address(file,cleanup);
  stage.replaceChildren(el('div',{className:'fp-scroll fp-center'},player));
  return ()=>{player.pause();player.removeAttribute('src');player.load();cleanup.forEach(run=>run());};
}
