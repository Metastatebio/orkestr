// Word as a readable page, Excel as tables, PowerPoint as the text and pictures of each slide.
import {attribute,inside,kid,kids,linkId,openPackage} from '../office.mjs';
import {detect,pixels} from '../detect.mjs';
import {breather,el,watchBlocks,webLink} from '../dom.mjs';
import {letters} from '../sheet.mjs';
import {openWorkbook} from '../xlsx.mjs';
import {tableView} from './view_table.mjs';

const EMU=9525,PICTURE_LIMIT=50*1024*1024,PICTURE_PIXELS=50e6,SLIDES=1000,SLIDE_XML=2*1024*1024,LEVELS=9,PARAGRAPHS=50000,PIECE=100;

/** Pictures are read when they come near the screen and dropped again behind it. */
function pictures(files,signal){
  const waiting=[];
  return {
    make(target,extent){
      const width=Math.round(Number(attribute(extent,'cx'))/EMU)||320,height=Math.round(Number(attribute(extent,'cy'))/EMU)||200;
      const image=el('img',{className:'fp-inline',alt:'Picture'});image.style.width=`${width}px`;image.style.aspectRatio=`${width} / ${height}`;
      waiting.push({image,target,url:null});return image;
    },
    watch(scroller){
      const drop=item=>{if(item.url)URL.revokeObjectURL(item.url);item.url=null;item.image.removeAttribute('src');};
      const watch=watchBlocks(scroller,waiting.map(item=>item.image),async i=>{
        const item=waiting[i];
        try{
          const blob=await files.read(item.target,PICTURE_LIMIT);if(!blob||signal.aborted||!watch.near.has(i)||item.url)return;
          const head=new Uint8Array(await blob.slice(0,512*1024).arrayBuffer()),{kind,type}=detect(head.subarray(0,4096),item.target),shape=pixels(head,type);
          if(kind!=='image'||shape&&shape[0]*shape[1]>PICTURE_PIXELS)throw Error('not shown');
          if(signal.aborted||!watch.near.has(i)||item.url)return;
          item.url=URL.createObjectURL(new Blob([blob],{type}));item.image.src=item.url;
        }catch{if(!signal.aborted)item.image.replaceWith(el('span',{className:'fp-muted'},'[This picture is too large or in a format browsers cannot show]'));}
      },i=>drop(waiting[i]));
      return ()=>{watch.close();waiting.forEach(drop);};
    },
  };
}
const link=(relation,...children)=>webLink(relation?.external?relation.target:null,...children),yes=value=>/^(1|true|on)$/i.test(value??'');
const on=node=>node!==null&&!/^(0|false|off|none)$/.test(attribute(node,'val')??'');
const styled=(content,properties,bold,italic,strike)=>{
  let node=content;
  if(on(kid(properties,'vertAlign'))){const kind=attribute(kid(properties,'vertAlign'),'val');if(kind==='superscript')node=el('sup',{},node);if(kind==='subscript')node=el('sub',{},node);}
  if(strike)node=el('s',{},node);if(italic)node=el('em',{},node);if(bold)node=el('strong',{},node);return node;
};

function counterText(kind,n){
  if(!(n>0&&n<4000))return String(n);
  if(kind==='lowerLetter'||kind==='upperLetter'){const out=letters(n-1);return kind==='lowerLetter'?out.toLowerCase():out;}
  if(kind==='lowerRoman'||kind==='upperRoman'){let out='';for(const [value,sign]of [[1000,'M'],[900,'CM'],[500,'D'],[400,'CD'],[100,'C'],[90,'XC'],[50,'L'],[40,'XL'],[10,'X'],[9,'IX'],[5,'V'],[4,'IV'],[1,'I']])while(n>=value){out+=sign;n-=value;}return kind==='lowerRoman'?out.toLowerCase():out;}
  return String(n);
}
/** Labels of numbered paragraphs, counted in reading order. */
function numbering(root){
  const shapes=new Map(kids(root,'abstractNum').map(item=>[attribute(item,'abstractNumId'),new Map(kids(item,'lvl').map(level=>[Number(attribute(level,'ilvl')),{kind:attribute(kid(level,'numFmt'),'val')??'decimal',text:attribute(kid(level,'lvlText'),'val')??'',start:Number(attribute(kid(level,'start'),'val')??1)}]))]));
  // Lists of one shape count on, as in Word, unless a list says that it starts anew.
  const lists=new Map(kids(root,'num').map(item=>{
    const shape=shapes.get(attribute(kid(item,'abstractNumId'),'val')),anew=kids(item,'lvlOverride').flatMap(level=>{const start=attribute(kid(level,'startOverride'),'val'),own=Number(attribute(level,'ilvl'));return start!==null&&shape?.has(own)?[[own,{...shape.get(own),start:Number(start)}]]:[];});
    return [attribute(item,'numId'),anew.length?new Map([...shape,...anew]):shape];
  })),counts=new Map();
  return (id,wanted)=>{
    const level=Math.min(LEVELS-1,Math.max(0,wanted|0));
    const shape=lists.get(id),own=shape?.get(level);if(!own)return null;
    if(own.kind==='bullet')return '\u2022';if(own.kind==='none')return '';
    const count=counts.get(shape)??[];counts.set(shape,count);
    count[level]=(count[level]??own.start-1)+1;count.length=level+1;
    return own.text.replace(/%(\d)/g,(_,n)=>counterText(shape.get(n-1)?.kind,count[n-1]??shape.get(n-1)?.start??1));
  };
}
async function word({stage,notice,pause,signal},file){
  const breathe=breather(pause),files=await openPackage(file.blob,signal,breathe),root=await files.xml('word/document.xml');if(!root)throw Error('the document is damaged.');
  const relations=await files.relations('word/document.xml'),styles=await files.xml('word/styles.xml'),label=numbering(await files.xml('word/numbering.xml'));
  const named=new Map(kids(styles,'style').map(item=>[attribute(item,'styleId'),{name:(attribute(kid(item,'name'),'val')??'').toLowerCase(),list:kid(item,'pPr','numPr'),mirrored:on(kid(item,'pPr','bidi'))}]));
  const images=pictures(files,signal),notes=[],boxes=[];let written=0;
  const inline=node=>node.children.flatMap(child=>{
    switch(child.localName){
      case 'r':{const props=kid(child,'rPr');if(on(kid(props,'vanish')))return [];const content=inline(child);return content.length?[styled(el('span',{},...content),props,on(kid(props,'b')),on(kid(props,'i')),on(kid(props,'strike')))]:[];}
      case 't':return [child.textContent];
      case 'tab':return ['\t'];
      case 'br':case 'cr':return [el('br')];
      case 'noBreakHyphen':return ['\u2011'];
      case 'hyperlink':return [link(relations.get(attribute(child,'id')),...inline(child))];
      case 'ins':case 'smartTag':case 'fldSimple':case 'AlternateContent':case 'Choice':case 'moveTo':return inline(child);
      case 'sdt':return inline(kid(child,'sdtContent')??child);
      case 'footnoteReference':case 'endnoteReference':notes.push([child.localName.slice(0,-9),attribute(child,'id')]);return [el('sup',{},String(notes.length))];
      case 'drawing':case 'pict':{
        const box=inside(child,'txbxContent');if(box){const frame=el('span',{className:'fp-box'});boxes.push([box,frame]);return [frame];}
        const target=relations.get(attribute(inside(child,'blip'),'embed'))??relations.get(attribute(inside(child,'imagedata'),'id'));
        return target&&!target.external?[images.make(target.target,inside(child,'extent'))]:[];
      }
      default:return [];
    }
  });
  const paragraph=node=>{
    const props=kid(node,'pPr'),style=named.get(attribute(kid(props,'pStyle'),'val')),list=kid(props,'numPr')??style?.list,heading=/^heading ([1-6])/.exec(style?.name??'')?.[1]??(style?.name==='title'?1:null);
    const mark=list&&label(attribute(kid(list,'numId'),'val'),Number(attribute(kid(list,'ilvl'),'val')??0)),content=inline(node);
    const out=el(heading?`h${heading}`:'p',{},...(mark?[el('span',{className:'fp-mark'},`${mark} `)]:[]),...content),align=attribute(kid(props,'jc'),'val'),mirrored=kid(props,'bidi')?on(kid(props,'bidi')):style?.mirrored;
    if(mark&&!heading)out.style.marginInlineStart=`${1.4*Math.min(LEVELS,Number(attribute(kid(list,'ilvl'),'val')??0)+1)}rem`;
    if(mirrored)out.dir='rtl';
    // In a paragraph that runs from the right, Word's "right" is the end of the line.
    if(align==='center')out.style.textAlign=align;else if(align==='right'||align==='end')out.style.textAlign='end';
    if(!content.length)out.className='fp-gap';
    return out;
  };
  /** A long table is built of pieces with fixed columns, so that only the visible ones are laid out. */
  async function table(node,out){
    const rows=kids(node,'tr'),grid=kids(kid(node,'tblGrid'),'gridCol').map(item=>Number(attribute(item,'w'))/15||60),long=rows.length>PIECE&&grid.length>0,wide=el('div',{className:'fp-wide'});
    if(on(kid(node,'tblPr','bidiVisual')))wide.dir='rtl';
    out.append(wide);let part=null,open=[];
    for(const [i,row]of rows.entries()){
      if(!part||long&&i%PIECE===0){
        part=el('table',long?{className:'fp-fixed'}:{});open=[];
        if(long)part.append(el('colgroup',{},...grid.map(width=>{const column=el('col');column.style.width=`${width}px`;return column;})));
        const holder=long?el('div',{className:'fp-piece'},part):part;if(long)holder.style.minWidth=part.style.width=`${grid.reduce((a,b)=>a+b,0)}px`;wide.append(holder);
      }
      const line=el('tr');part.append(line);let at=0;
      for(const cell of kids(row,'tc')){
        const props=kid(cell,'tcPr'),span=Math.min(1000,Math.max(1,Number(attribute(kid(props,'gridSpan'),'val'))||1)),merge=kid(props,'vMerge'),goes=merge&&attribute(merge,'val')!=='restart',above=open[at];
        if(goes&&above)above.rowSpan++;
        else{const place=el('td',{colSpan:span});line.append(place);open[at]=merge?place:undefined;if(!await blocks(cell,place))return false;}
        at+=span;await breathe();
      }
    }
    return true;
  }
  /** Appends the content of node to out; false once the document's limit is reached. */
  async function blocks(node,out){
    for(const child of node?.children??[]){
      if(child.localName==='p'){
        if(++written>PARAGRAPHS)return false;
        out.append(paragraph(child));
        while(boxes.length)if(!await blocks(...boxes.pop()))return false;
      }else if(child.localName==='tbl'){if(!await table(child,out))return false;}
      else if(child.localName==='sdt'){if(!await blocks(kid(child,'sdtContent'),out))return false;}
      await breathe();
    }
    return true;
  }
  const page=el('article',{className:'fp-page fp-markdown fp-word'}),scroller=el('div',{className:'fp-scroll',tabIndex:0},page);
  let whole=await blocks(kid(root,'body'),page);
  // Long documents are laid out piece by piece as they come near the screen.
  if(page.children.length>2*PIECE){const all=[...page.children];page.replaceChildren();for(let i=0;i<all.length;i+=PIECE)page.append(el('div',{className:'fp-piece'},...all.slice(i,i+PIECE)));}
  if(whole&&notes.length){
    const texts={};for(const kind of new Set(notes.map(note=>note[0])))texts[kind]=new Map(kids(await files.xml(`word/${kind}s.xml`),kind).map(item=>[attribute(item,'id'),item]));
    page.append(el('hr'));
    for(const [i,[kind,id]]of [...notes].entries()){if(!texts[kind].has(id))continue;const text=el('div');page.append(el('div',{className:'fp-note'},el('sup',{},String(i+1)),text));if(!(whole=await blocks(texts[kind].get(id),text)))break;}
  }
  if(!whole)notice(`Shows the first ${PARAGRAPHS.toLocaleString()} paragraphs.`);
  notice('Simplified view: text, tables and pictures. Download the file for the exact layout.');
  stage.replaceChildren(scroller);return images.watch(scroller);
}
async function slides({stage,notice,tools,pause,signal},file){
  const breathe=breather(pause),files=await openPackage(file.blob,signal,breathe),root=await files.xml('ppt/presentation.xml');if(!root)throw Error('the presentation is damaged.');
  const relations=await files.relations('ppt/presentation.xml'),order=kids(kid(root,'sldIdLst'),'sldId').map(item=>relations.get(linkId(item))?.target).filter(Boolean);
  const images=pictures(files,signal),deck=el('div',{className:'fp-deck'});
  const lines=(body,links)=>kids(body,'p').map(line=>{
    const props=kid(line,'pPr'),level=Number(attribute(props,'lvl')??0),bullet=kid(props,'buChar')||kid(props,'buAutoNum');
    const content=line.children.flatMap(run=>run.localName==='br'?[el('br')]:run.localName==='r'||run.localName==='fld'?[(()=>{const format=kid(run,'rPr'),text=styled(el('span',{},kid(run,'t')?.textContent??''),null,yes(attribute(format,'b')),yes(attribute(format,'i')),false),click=kid(format,'hlinkClick');return click?link(links.get(attribute(click,'id')),text):text;})()]:[]);
    if(!content.length)return null;
    const out=el('p',{},...(bullet?['\u2022 ']:[]),...content);if(level)out.style.marginInlineStart=`${Math.min(LEVELS,level)*1.3}rem`;if(yes(attribute(props,'rtl')))out.dir='rtl';return out;
  }).filter(Boolean);
  const shapes=(tree,links)=>(tree?.children??[]).flatMap(shape=>{
    switch(shape.localName){
      case 'sp':{const kind=attribute(kid(shape,'nvSpPr','nvPr','ph'),'type'),text=lines(kid(shape,'txBody'),links);if(['sldNum','ftr','dt'].includes(kind)||!text.length)return [];return /^(title|ctrTitle)$/.test(kind??'')?[el('h2',{},...text.flatMap((line,i)=>[...(i?[el('br')]:[]),...line.childNodes]))]:[el('div',{className:'fp-shape'},...text)];}
      case 'pic':{const target=links.get(attribute(inside(shape,'blip'),'embed'));return target&&!target.external?[images.make(target.target,kid(shape,'spPr','xfrm','ext'))]:[];}
      case 'grpSp':return shapes(shape,links);
      case 'AlternateContent':return shapes(kid(shape,'Choice')??kid(shape,'Fallback'),links);
      case 'graphicFrame':{const grid=inside(shape,'tbl');return grid?[el('div',{className:'fp-wide'},el('table',{},...kids(grid,'tr').map(row=>el('tr',{},...kids(row,'tc').filter(cell=>!yes(attribute(cell,'hMerge'))&&!yes(attribute(cell,'vMerge'))).map(cell=>el('td',{colSpan:Number(attribute(cell,'gridSpan'))||1,rowSpan:Number(attribute(cell,'rowSpan'))||1},...lines(kid(cell,'txBody'),links)))))))]:[el('p',{className:'fp-muted'},'[Chart or diagram]')];}
      default:return [];
    }
  });
  if(order.length>SLIDES)notice(`Shows the first ${SLIDES.toLocaleString()} slides.`);
  for(const [i,path]of order.slice(0,SLIDES).entries()){
    let slide=null,content;
    try{slide=await files.xml(path,SLIDE_XML);const links=await files.relations(path);content=shapes(kid(slide,'cSld','spTree'),links);}
    catch(error){content=[el('p',{className:'fp-muted'},`This slide cannot be shown: ${error.message}`)];}
    if(signal.aborted)return undefined;
    // The title leads, wherever the file keeps it.
    content.sort((a,b)=>(b.localName==='h2')-(a.localName==='h2'));
    deck.append(el('section',{className:'fp-slide'},el('small',{className:'fp-muted'},`Slide ${i+1}${/^(0|false)$/i.test(attribute(slide,'show')??'')?' (hidden)':''}`),...(content.length?content:[el('p',{className:'fp-muted'},'No text or pictures.')])));
    await breathe();
  }
  notice('Simplified view: text and pictures of each slide. Download the file for the exact design.');
  tools.append(el('span',{className:'fp-count'},`${order.length.toLocaleString()} slides`));
  const scroller=el('div',{className:'fp-scroll',tabIndex:0},deck);stage.replaceChildren(scroller);return images.watch(scroller);
}
async function workbook(view,file){
  const sheets=await openWorkbook(file.blob,view.signal,breather(view.pause));let leave=()=>{};
  const choose=el('select',{ariaLabel:'Sheet',onchange:()=>void show(choose.selectedIndex)},...sheets.map(sheet=>el('option',{},sheet.name)));
  /** Every sheet gets its own notes, stage and controls; the selector always stays. */
  async function show(i){
    leave();const abort=new AbortController(),{signal}=abort;let cleanup=null;leave=()=>{abort.abort();cleanup?.();cleanup=null;};
    const notes=el('div',{className:'fp-notes'}),stage=el('div',{className:'fp-view'}),tools=el('div',{className:'fp-tools'}),say=text=>stage.replaceChildren(el('p',{className:'fp-message',role:'status'},text)),notice=text=>notes.append(el('p',{role:'status'},text));
    view.stage.replaceChildren(notes,stage);view.tools.replaceChildren(...(sheets.length>1?[choose]:[]),tools);say('Loading\u2026');
    try{
      const sheet=await sheets[i].load(signal);if(signal.aborted)return;
      sheet.remarks.forEach(notice);
      if(sheet.count)cleanup=tableView({stage,tools,notice},sheet);else say('This sheet has no cells to show.');
    }catch(error){if(!signal.aborted)say(`This sheet cannot be shown: ${error.message}`);}
  }
  view.signal.addEventListener('abort',()=>leave(),{once:true});
  await show(0);
}
export const officeView=(view,file)=>({docx:word,xlsx:workbook,pptx:slides})[file.format](view,file);
