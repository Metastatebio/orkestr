import {button,debounce,el,size,watchBlocks} from '../dom.mjs';
import {MAX_ENTRIES,readEntry,readZip,refusal} from '../zip.mjs';

const ROW=58,PER=50;

export async function zipView({stage,tools,notice,open},file){
  const {entries,total}=await readZip(file.blob);
  // Files of one folder stay together; the top folder comes first.
  const order=entries.length>10000?{compare:(a,b)=>a<b?-1:a>b?1:0}:new Intl.Collator(undefined,{numeric:true}),folder=entry=>entry.name.slice(0,entry.name.lastIndexOf('/')+1);
  entries.sort((a,b)=>order.compare(folder(a),folder(b))||order.compare(a.name,b.name));
  if(total>MAX_ENTRIES)notice(`Shows the first ${entries.length.toLocaleString()} of ${total.toLocaleString()} entries.`);
  const list=el('div',{className:'fp-list'}),scroller=el('div',{className:'fp-scroll',tabIndex:0},list);
  const sources=entries.map(entry=>({name:entry.name.split('/').pop(),type:'',size:entry.size,refusal:refusal(entry),
    load:async(signal,progress)=>({name:entry.name.split('/').pop(),type:'',blob:await readEntry(file.blob,entry,{signal,progress})})}));
  let watch=null;
  const show=shown=>{
    watch?.close();
    const files=shown.map(i=>sources[i]);
    const row=n=>{
      const entry=entries[shown[n]],cut=entry.name.lastIndexOf('/')+1;
      return el('button',{type:'button',className:'fp-entry',onclick:()=>open(files,n)},el('span',{className:'fp-entry-name'},el('strong',{},entry.name.slice(cut)),el('small',{},entry.name.slice(0,cut))),el('span',{className:'fp-entry-size'},refusal(entry)&&entry.flags&1?'Locked':size(entry.size)));
    };
    const blocks=Array.from({length:Math.ceil(shown.length/PER)},(_,i)=>{const block=el('div');block.style.height=`${Math.min(PER,shown.length-i*PER)*ROW}px`;return block;});
    list.replaceChildren(...(blocks.length?blocks:[el('p',{className:'fp-muted'},entries.length?'No file has this name.':'This ZIP file is empty.')]));
    watch=watchBlocks(scroller,blocks,i=>blocks[i].replaceChildren(...Array.from({length:Math.min(PER,shown.length-i*PER)},(_,n)=>row(i*PER+n))),i=>blocks[i].replaceChildren());
  };
  const everything=entries.map((_,i)=>i);
  if(entries.length>12){
    const filter=debounce(()=>{const text=input.value.toLowerCase();scroller.scrollTop=0;show(everything.filter(i=>entries[i].name.toLowerCase().includes(text)));},150);
    const input=el('input',{type:'search',placeholder:'Find a file',ariaLabel:'Find a file in this ZIP',oninput:filter});tools.append(input);
  }
  tools.append(el('span',{className:'fp-count'},`${total>MAX_ENTRIES?total.toLocaleString():entries.length.toLocaleString()} files \u00b7 ${size(entries.reduce((sum,entry)=>sum+entry.size,0))}`));
  stage.replaceChildren(scroller);show(everything);
  return ()=>watch?.close();
}
