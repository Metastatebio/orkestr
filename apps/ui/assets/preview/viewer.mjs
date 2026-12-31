// Full-screen file viewer. The caller supplies sources that load and verify their
// own bytes; the viewer picks a view from the content and loads its code on demand.
import styles from './viewer.css';
import {detect,extension} from './detect.mjs';
import {button,el,size} from './dom.mjs';
import {entered,left,trackBack} from './back.mjs';
import {compute} from './compute.mjs';
import {publishedUiBuild,validBuild} from '../../src/page/ui_build_probe.mjs';
export {addressed} from './addressed.mjs';

// Above this a file is only fetched after a tap, to protect a phone's memory.
export const ASK_BYTES=100*1024*1024;
const INERT=/^(image\/(?!svg)|audio\/|video\/|application\/(pdf|zip|json)$|text\/(plain|csv|markdown)$)/;
const FORMATTED_JSON=10*1024*1024,FORMATTED_PAGE=2*1024*1024;

// The parts have a name per build: an open page cannot load them after an update.
const part=loading=>loading.catch(async error=>{
  // Browsers keep a failed download of a script; only another address is asked for again.
  const address=/https?:\S+\.js/.exec(error.message)?.[0];
  if(address)try{return await import(`${address}?${Date.now()}`);}catch{/* Still missing. */}
  const loaded=document.querySelector('meta[name=orkestr-ui-build]')?.content,published=validBuild(loaded)?await publishedUiBuild():null;
  throw published&&published!==loaded?Object.assign(Error('Orkestr was updated. Reload the page.'),{reload:true}):error;
});
const text=()=>part(import('./views/view_text.mjs'));
/** Views with a readable form and their source; the text view shows the source. */
const FORMATTED={
  markdown:{limit:FORMATTED_PAGE,show:async(view,content)=>(await part(import('./views/view_markdown.mjs'))).markdownView(view,content)},
  html:{limit:FORMATTED_JSON,show:async(view,content)=>(await part(import('./views/view_page.mjs'))).pageView(view,content)},
  table:{limit:Infinity,show:async(view,content,file)=>(await part(import('./views/view_table.mjs'))).tableView(view,await(await part(import('./csv.mjs'))).openCsv(content,extension(file.name),view.pause))},
  json:{limit:FORMATTED_JSON,show:async(view,content)=>(await text()).textView(view,await compute('json',content,view.signal))},
};
// Lets the page answer a tap, such as Close, between two pieces of work.
const pause=signal=>async()=>{await new Promise(resolve=>setTimeout(resolve));signal.throwIfAborted();};
async function textual(view,file){
  const {loadText,textView}=await text(),content=await loadText(file,view),formatted=FORMATTED[file.kind];
  if(view.signal.aborted)return undefined;
  if(!formatted||content.length>formatted.limit)return textView(view,content);
  if(view.source)view.tools.append(button('Formatted',()=>view.reload({source:false})));
  else{
    view.tools.append(button('Source',()=>view.reload({source:true})));
    try{return await formatted.show(view,content,file);}
    catch(error){if(view.signal.aborted)return undefined;if(error.reload)throw error;console.info('File view fell back to text:',error.message);view.tools.replaceChildren();}
  }
  return textView(view,content);
}
const picture=async(view,file)=>(await part(import('./views/view_media.mjs'))).imageView(view,file);
const media=async(view,file)=>(await part(import('./views/view_media.mjs'))).mediaView(view,file);
const VIEWS={
  pdf:async(view,file)=>(await part(import('./views/view_pdf.mjs'))).pdfView(view,file),
  zip:async(view,file)=>(await part(import('./views/view_zip.mjs'))).zipView(view,file),
  image:picture,video:media,audio:media,
  svg:async(view,file)=>view.source?textual(view,{...file,kind:'text'}):(view.tools.append(button('Source',()=>view.reload({source:true}))),picture(view,{...file,type:'image/svg+xml'})),
  office:async(view,file)=>file.format?(await part(import('./views/view_office.mjs'))).officeView(view,file):view.explain(`${file.label}: there is no viewer for this format. Use Download.`),
  binary:async(view,file)=>{
    const head=new Uint8Array(await file.blob.slice(0,2048).arrayBuffer()),lines=[];
    for(let at=0;at<head.length;at+=8){const part=[...head.subarray(at,at+8)];lines.push(`${at.toString(16).padStart(4,'0')}  ${part.map(b=>b.toString(16).padStart(2,'0')).join(' ').padEnd(23)}  ${part.map(b=>b>31&&b<127?String.fromCharCode(b):'.').join('')}`);}
    view.explain(`This is a binary file${file.declared&&file.declared!=='application/octet-stream'?` (${file.declared})`:''}. There is no viewer for it.`,el('p',{className:'fp-muted'},'The first bytes:'),el('pre',{className:'fp-hex'},lines.join('\n')));
  },
};

function save(file){
  // Active types are saved as plain bytes, so that a browser never opens them on this site.
  const url=URL.createObjectURL(new Blob([file.blob],{type:INERT.test(file.type)?file.type:'application/octet-stream'}));
  el('a',{href:url,download:file.name}).click();setTimeout(()=>URL.revokeObjectURL(url),60000);
}

/**
 * Shows sources[index]. A source is {name, type, size, load(signal, progress)} and may
 * add describe(signal), which returns verified {name, type, size} before the bytes are
 * fetched, `refusal`, the reason it cannot be opened, and `limited` when
 * the server itself refuses files too large for this device. load may answer with `part`, a
 * note that these bytes are only a part, which is then neither saved nor shared. Returns {close}.
 */
export function openViewer(sources,index=0,{onclose=()=>{}}={}){
  const levels=[],title=el('strong'),detail=el('small'),stages=el('div',{className:'fp-stages'}),foot=el('footer');
  const back=button('\u2039',()=>leave(levels.length-1),{ariaLabel:'Back to the ZIP file',className:'fp-icon'});
  const share=button('Share',()=>{const file=levels.at(-1).file;navigator.share({files:[shared(file)]}).catch(()=>{});},{hidden:true});
  const download=button('Download',()=>{const {file}=levels.at(-1);if(file)save(file);},{disabled:true});
  const dialog=el('dialog',{className:'fp-viewer',ariaLabel:'File preview'},el('style',{},styles),
    el('header',{},back,el('div',{className:'fp-title'},title,detail),share,download,button('\u2715',()=>close(),{ariaLabel:'Close',className:'fp-icon'})),stages,foot);
  const shared=file=>new File([file.blob],file.name,{type:file.type||'application/octet-stream'});
  const top=level=>level===levels.at(-1);

  function header(level){
    if(!top(level))return;
    const source=level.sources[level.index],shown=level.file??source,many=level.sources.length;
    title.textContent=shown.name||'File';
    detail.textContent=[shown.size==null?'':size(shown.size),many>1?`${(level.index+1).toLocaleString()} of ${many.toLocaleString()}`:''].filter(Boolean).join(' \u00b7 ');
    back.hidden=levels.length<2;download.disabled=!level.file?.blob||Boolean(level.file.part);
    let can=false;try{can=Boolean(level.file?.blob&&!level.file.part&&navigator.canShare?.({files:[shared(level.file)]}));}catch{/* This browser shares no files. */}
    share.hidden=!can;
    for(const other of levels){other.stage.classList.toggle('fp-under',other!==level);other.stage.inert=other!==level;}
    foot.replaceChildren(...(many>1?[button('\u2039',()=>move(-1),{ariaLabel:'Previous file',className:'fp-icon',disabled:level.index===0})]:[]),level.tools,...(many>1?[button('\u203a',()=>move(1),{ariaLabel:'Next file',className:'fp-icon',disabled:level.index===many-1})]:[]));
  }
  function clear(level){level.abort?.abort();level.cleanup?.();level.cleanup=null;level.stage.replaceChildren();}
  function explain(level,message,...more){
    level.stage.replaceChildren(el('div',{className:'fp-scroll'},el('div',{className:'fp-message',role:'status'},el('p',{},message),...more)));
  }
  async function show(level,options={}){
    clear(level);
    // Each showing has its own controls and stage: one that finishes late cannot touch the next.
    level.tools=el('div',{className:'fp-tools'});const {signal}=level.abort=new AbortController(),source=level.sources[level.index];
    const say=(message,...more)=>{if(!signal.aborted)explain(level,message,...more);};
    header(level);
    try{
      if(!level.file){
        if(source.refusal){say(source.refusal);return;}
        say('Loading\u2026');
        const known=source.describe?await source.describe(signal):source;if(signal.aborted)return;
        if(known.size>ASK_BYTES&&!known.limited&&!options.whole){
          level.file={...known,blob:null};header(level);level.file=null;
          say(`This file has ${size(known.size)}. Showing it loads all of it into this device's memory.`,button('Show anyway',()=>show(level,{whole:true})));return;
        }
        const loaded=await source.load(signal,(done,total)=>{const line=level.stage.querySelector('.fp-message p');if(line)line.textContent=`Loading\u2026 ${size(done)} of ${size(total)}`;});
        if(signal.aborted)return;
        const head=new Uint8Array(await loaded.blob.slice(0,4096).arrayBuffer());if(signal.aborted)return;
        level.file={...loaded,...detect(head,loaded.name,loaded.type),declared:loaded.type,size:loaded.part?loaded.size:loaded.blob.size};
        header(level);
      }
      if(!level.file.blob.size){say('This file is empty.');return;}
      const notes=el('div',{className:'fp-notes'}),stage=el('div',{className:'fp-view'});
      level.stage.replaceChildren(notes,stage);if(level.file.part)notes.append(el('p',{role:'status'},level.file.part));
      const cleanup=await(VIEWS[level.file.kind]??textual)({stage,tools:level.tools,signal,explain:say,pause:pause(signal),open:(files,at)=>{if(!signal.aborted)push(files,at);},...options,
        notice:(message,...more)=>notes.append(el('p',{role:'status'},message,...more)),reload:change=>{if(!signal.aborted)void show(level,{...options,...change});}},level.file);
      if(signal.aborted)cleanup?.();else level.cleanup=cleanup;
    }catch(error){
      if(signal.aborted)return;
      if(error.reload)say(error.message,button('Reload',()=>location.reload()));
      else say(`This file cannot be shown: ${error.message}`,button('Try again',()=>show(level,options)));
    }
  }
  function push(files,at){
    const level={sources:files,index:at,stage:el('div',{className:'fp-stage'}),tools:null,file:null};
    levels.push(level);entered(levels.length);stages.append(level.stage);void show(level);
  }
  /** Closes every level above depth; the last one closes the viewer. */
  function leave(depth,tidy){
    if(!open)return;
    while(levels.length>depth){const level=levels.pop();clear(level);level.stage.remove();}
    if(levels.length)header(levels.at(-1));else{open=false;dialog.close();dialog.remove();onclose();}
    left(levels.length,tidy);
  }
  function move(step){const level=levels.at(-1),next=level.index+step;if(next<0||next>=level.sources.length)return;level.index=next;level.file=null;void show(level);}
  let open=true;
  const close=()=>leave(0);
  dialog.addEventListener('cancel',event=>{event.preventDefault();leave(levels.length-1);});
  dialog.addEventListener('keydown',event=>{
    if(event.target.matches?.('input')||event.altKey||event.ctrlKey||event.metaKey)return;
    if(event.key==='ArrowLeft')move(-1);else if(event.key==='ArrowRight')move(1);else return;
    event.preventDefault();
  });
  document.body.append(dialog);dialog.showModal();trackBack(leave);push(sources,index);
  return {close:()=>leave(0,false)};
}
