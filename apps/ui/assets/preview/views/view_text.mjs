// Text, code and logs: wrapping, search, and only the blocks near the screen in the page.
import {button,debounce,el,keepPlace,size,watchBlocks} from '../dom.mjs';

const TEXT_LIMIT=32*1024*1024,BLOCK_LINES=200,BLOCK_CHARS=16000,MATCHES=10000,LINE=20;

export function decode(bytes){
  if(bytes[0]===0xff&&bytes[1]===0xfe)return new TextDecoder('utf-16le').decode(bytes);
  if(bytes[0]===0xfe&&bytes[1]===0xff)return new TextDecoder('utf-16be').decode(bytes);
  // A cut in the middle of a character is not a sign of another encoding.
  try{return new TextDecoder('utf-8',{fatal:true}).decode(bytes,{stream:true});}catch{return new TextDecoder('windows-1252').decode(bytes);}
}
/** The file's text; a file over the limit gives its first part and a button for the rest. */
export async function loadText(file,{notice,reload,whole}){
  const cut=!whole&&file.blob.size>TEXT_LIMIT;
  const text=decode(new Uint8Array(await(cut?file.blob.slice(0,TEXT_LIMIT):file.blob).arrayBuffer()));
  if(cut)notice(`Shows the first ${size(TEXT_LIMIT)} of ${size(file.blob.size)}.`,button('Show all',()=>reload({whole:true})));
  return text;
}
export function blocksOf(text){
  const starts=[0];
  for(let at=0,lines=0,from=0,next=0;at<text.length;){
    // The end of a long line is looked up once, not again for each of its pieces.
    if(next<=at){const end=text.indexOf('\n',at);next=end<0?text.length:end+1;}
    lines++;
    if(next-from>BLOCK_CHARS&&next-at>BLOCK_CHARS){
      // One very long line, such as minified code: cut it, but never inside a character pair.
      let cut=from+BLOCK_CHARS;if((text.charCodeAt(cut)&0xfc00)===0xdc00)cut--;
      starts.push(cut);from=at=cut;lines=0;continue;
    }
    at=next;
    if((lines>=BLOCK_LINES||at-from>=BLOCK_CHARS)&&at<text.length){starts.push(at);from=at;lines=0;}
  }
  return starts;
}
export function findAll(text,query){
  const found=[];if(!query)return found;
  const pattern=new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g,'\\$&'),'giu');
  for(let match;found.length<MATCHES&&(match=pattern.exec(text));)found.push([match.index,match[0].length]);
  return found;
}
const last=(list,value,key=x=>x)=>{let low=0,high=list.length;while(low<high){const mid=(low+high)>>1;if(key(list[mid])<=value)low=mid+1;else high=mid;}return low-1;};

export function textView({stage,tools},text){
  const scroller=el('div',{className:'fp-scroll fp-text',tabIndex:0}),starts=blocksOf(text),end=i=>starts[i+1]??text.length;
  const blocks=starts.map(()=>el('div',{className:'fp-block'}));
  scroller.append(...blocks);stage.replaceChildren(scroller);
  let found=[],current=-1,wrap=true;
  const probe=el('span',{className:'fp-probe'},'0'.repeat(50));scroller.append(probe);
  const width=probe.getBoundingClientRect().width/50||8;probe.remove();
  const estimate=()=>{
    const columns=Math.max(10,Math.floor((scroller.clientWidth-24)/width));
    blocks.forEach((block,i)=>{
      let rows=0;
      const part=text.slice(starts[i],end(i));
      for(let at=0;at<part.length;){const stop=part.indexOf('\n',at),next=stop<0?part.length:stop+1;rows+=wrap?Math.max(1,Math.ceil((next-at-(stop<0?0:1))/columns)):1;at=next;}
      if(!watch?.near.has(i))block.style.height=`${rows*LINE}px`;
    });
  };
  const drawn=new Set();
  const clear=i=>{if(drawn.delete(i)){blocks[i].style.height=`${blocks[i].getBoundingClientRect().height}px`;blocks[i].replaceChildren();}};
  const draw=i=>{
    drawn.add(i);const parts=[];let at=starts[i];
    for(let m=last(found,at-1,x=>x[0])+1;m<found.length&&found[m][0]<end(i);m++){
      const [from,length]=found[m];
      parts.push(text.slice(at,from),el('mark',{className:m===current?'fp-current':''},text.slice(from,from+length)));at=from+length;
    }
    parts.push(text.slice(at,Math.max(at,end(i))));
    keepPlace(scroller,blocks[i],()=>{blocks[i].style.height='';blocks[i].replaceChildren(...parts);});
  };
  let watch=null;estimate();
  watch=watchBlocks(scroller,blocks,draw,clear);
  // A jump can draw a block before the watcher reports it, so both are redrawn.
  const redraw=()=>{for(const i of [...drawn])if(watch.near.has(i))draw(i);else clear(i);};

  const count=el('span',{className:'fp-count',role:'status'});
  const go=step=>{
    if(!found.length)return;
    current=(current+step+found.length)%found.length;
    const target=last(starts,found[current][0]);
    redraw();if(!drawn.has(target))draw(target);
    blocks[target].querySelector('.fp-current')?.scrollIntoView({block:'center',inline:'nearest'});
    count.textContent=`${current+1} / ${found.length}${found.length===MATCHES?'+':''}`;
  };
  const search=debounce(()=>{
    found=findAll(text,input.value);
    const place=starts[last(blocks,scroller.scrollTop,block=>block.offsetTop)]??0;
    current=last(found,place-1,x=>x[0]);
    if(found.length)go(1);else{redraw();count.textContent=input.value?'None':'';}
  },200);
  const input=el('input',{type:'search',placeholder:'Search',ariaLabel:'Search in this file',oninput:search,onkeydown:event=>{if(event.key==='Enter'){event.preventDefault();go(event.shiftKey?-1:1);}}});
  const toggle=button('Wrap',()=>{wrap=!wrap;scroller.classList.toggle('fp-nowrap',!wrap);toggle.setAttribute('aria-pressed',String(wrap));estimate();},{ariaPressed:'true'});
  tools.append(input,count,button('\u2191',()=>go(-1),{ariaLabel:'Previous match'}),button('\u2193',()=>go(1),{ariaLabel:'Next match'}),toggle);
  let shown=scroller.clientWidth;
  const resize=new ResizeObserver(()=>{if(scroller.clientWidth!==shown){shown=scroller.clientWidth;estimate();}});resize.observe(scroller);
  return ()=>{watch.close();resize.disconnect();search.cancel();};
}
