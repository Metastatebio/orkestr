// PDF pages on canvases. PDF.js parses in its own worker and reads the file in
// pieces; only pages near the screen are drawn and kept.
import * as pdf from 'pdfjs-dist/legacy/build/pdf.mjs';
import {button,debounce,el,keepPlace,watchBlocks,zoomable} from '../dom.mjs';

// A picture over DECODED_PIXELS is left out; one over KEPT_PIXELS is drawn from a smaller copy.
const CANVAS_PIXELS=10e6,DECODED_PIXELS=50e6,KEPT_PIXELS=10e6,PIECE=512*1024;
class BlobRange extends pdf.PDFDataRangeTransport{
  constructor(blob,failed){super(blob.size,null);this.blob=blob;this.failed=failed;}
  requestDataRange(begin,end){this.blob.slice(begin,end).arrayBuffer().then(chunk=>this.onDataRange(begin,new Uint8Array(chunk)),this.failed);}
}
export async function pdfView({stage,tools,explain,notice,reload,whole,signal},file){
  if(signal.aborted)return undefined;
  const port=new Worker(new URL('./file_preview_pdf_worker.js',import.meta.url).href,{type:'module'});
  const closing=[],damaged=()=>explain('This PDF is damaged and cannot be shown. Download may still open in another app.');
  let told=false;
  port.addEventListener('message',({data})=>{if(!data?.pictureLeftOut||told)return;told=true;notice('Very large pictures in this PDF are left out to protect the memory of this device.',button('Show anyway',()=>reload({whole:true})));});
  port.addEventListener('error',()=>explain('The PDF viewer could not be loaded. Reload the page and try again.'));
  const task=pdf.getDocument({worker:pdf.PDFWorker.create({port}),range:new BlobRange(file.blob,damaged),rangeChunkSize:PIECE,disableAutoFetch:true,disableStream:true,useWorkerFetch:true,cMapUrl:'/cmaps/',standardFontDataUrl:'/fonts/',wasmUrl:'/decoders/',iccUrl:'/colors/',maxImageSize:whole?-1:DECODED_PIXELS,canvasMaxAreaInBytes:4*KEPT_PIXELS,enableXfa:false,verbosity:pdf.VerbosityLevel.WARNINGS});
  let closed=false;
  const close=()=>{if(closed)return;closed=true;closing.forEach(run=>run());task.destroy().catch(()=>{});port.terminate();};
  signal.addEventListener('abort',close,{once:true});
  task.onPassword=(answer,reason)=>{
    const input=el('input',{type:'password',ariaLabel:'Password',autocomplete:'off'});
    const form=el('form',{className:'fp-password',onsubmit:event=>{event.preventDefault();stage.replaceChildren(el('p',{className:'fp-message'},'Opening\u2026'));answer(input.value);}},el('p',{},reason===pdf.PasswordResponses.INCORRECT_PASSWORD?'That password does not open this PDF.':'This PDF is protected with a password.'),input,el('button',{type:'submit'},'Open'));
    stage.replaceChildren(form);input.focus();
  };
  let document,first;
  try{document=await task.promise;first=await document.getPage(1);}
  catch(error){if(signal.aborted)return;if(error?.name==='InvalidPDFException'||error?.name==='FormatError')return damaged();throw error;}
  if(signal.aborted)return;

  const shape=page=>{const {width,height}=page.getViewport({scale:1});return width/height;};
  const guess=shape(first),pages=Array.from({length:document.numPages},(_,i)=>{const box=el('div',{className:'fp-pdf-page',role:'img',ariaLabel:`Page ${i+1}`});box.style.aspectRatio=guess;return {box,drawn:0};});
  const sheet=el('div',{className:'fp-pdf'},...pages.map(page=>page.box)),scroller=el('div',{className:'fp-scroll fp-paper',tabIndex:0},sheet);
  const apply=zoom=>{sheet.style.width=`${Math.min(scroller.clientWidth-16,1000)*zoom}px`;redraw();};
  const redraw=debounce(()=>void work(),180);
  stage.replaceChildren(scroller);

  let busy=false,active=null;
  const distance=i=>{const box=pages[i].box.getBoundingClientRect(),view=scroller.getBoundingClientRect();return Math.abs((box.top+box.bottom)/2-(view.top+view.bottom)/2);};
  const wanted=i=>{const width=pages[i].box.clientWidth;return width*Math.min(3,devicePixelRatio||1);};
  const stale=i=>Math.abs(pages[i].drawn-wanted(i))>1;
  const release=i=>{const page=pages[i];if(active?.index===i)active.task.cancel();const canvas=page.box.querySelector('canvas');if(canvas){canvas.width=canvas.height=0;canvas.remove();}page.drawn=0;};
  async function draw(i){
    const page=await document.getPage(i+1),entry=pages[i],natural=page.getViewport({scale:1});
    if(signal.aborted||!watch.near.has(i))return;
    keepPlace(scroller,entry.box,()=>{entry.box.style.aspectRatio=shape(page);});
    const width=wanted(i),scale=Math.min(width/natural.width,Math.sqrt(CANVAS_PIXELS/(natural.width*natural.height)));
    const viewport=page.getViewport({scale}),canvas=el('canvas',{width:Math.max(1,Math.floor(viewport.width)),height:Math.max(1,Math.floor(viewport.height))});
    active={index:i,task:page.render({canvas,viewport})};
    try{await active.task.promise;}
    catch(error){canvas.width=canvas.height=0;if(error?.name==='RenderingCancelledException')return;entry.drawn=width;entry.box.replaceChildren(el('p',{className:'fp-message'},`Page ${i+1} cannot be drawn.`));return;}
    finally{active=null;}
    page.cleanup();
    if(signal.aborted||!watch.near.has(i)){canvas.width=canvas.height=0;return;}
    release(i);entry.box.replaceChildren(canvas);entry.drawn=width;
  }
  async function work(){
    if(busy)return;busy=true;
    try{for(;;){const next=[...watch.near].filter(stale).sort((a,b)=>distance(a)-distance(b))[0];if(next===undefined||signal.aborted)break;await draw(next);}}
    catch(error){if(!signal.aborted)explain(`This PDF cannot be shown: ${error.message}`);}
    finally{busy=false;}
  }
  const watch=watchBlocks(scroller,pages.map(page=>page.box),()=>void work(),release);
  const zoom=zoomable(scroller,sheet,apply,{max:6,min:.5});apply(1);

  const number=el('input',{type:'text',inputMode:'numeric',className:'fp-page-number',ariaLabel:'Page',value:'1',onfocus:()=>number.select(),onchange:()=>{const page=Math.min(pages.length,Math.max(1,parseInt(number.value,10)||1));scroller.scrollTop=pages[page-1].box.offsetTop-8;number.value=page;number.blur();}});
  scroller.addEventListener('scroll',()=>{
    const middle=scroller.scrollTop+scroller.clientHeight/2;let low=0,high=pages.length-1;
    while(low<high){const mid=(low+high+1)>>1;if(pages[mid].box.offsetTop<=middle)low=mid;else high=mid-1;}
    if(globalThis.document.activeElement!==number)number.value=low+1;
  },{passive:true});
  tools.append(...zoom.controls(),number,el('span',{className:'fp-count'},`/ ${pages.length.toLocaleString()}`));
  let shown=scroller.clientWidth;
  const resize=new ResizeObserver(()=>{if(scroller.clientWidth!==shown){shown=scroller.clientWidth;apply(zoom.zoom);}});resize.observe(scroller);
  closing.push(()=>{watch.close();resize.disconnect();redraw.cancel();active?.task.cancel();pages.forEach((_,i)=>release(i));});
  return close;
}
