// Word as a readable page, Excel as tables, PowerPoint as the text and pictures of each slide.
import {all,attribute,kid,kids,linkId,openPackage} from './office.mjs';
import {detect,pixels} from './detect.mjs';
import {el,watchBlocks} from './dom.mjs';
import {letters} from './sheet.mjs';
import {openWorkbook} from './xlsx.mjs';
import {tableView} from './view_table.mjs';

const EMU=9525,PICTURE_LIMIT=50*1024*1024,PICTURE_PIXELS=50e6,SLIDES=1000,LEVELS=9;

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
const link=(relation,...children)=>/^(https?:\/\/|mailto:)/i.test(relation?.external?relation.target:'')?el('a',{href:relation.target,target:'_blank',rel:'noopener noreferrer'},...children):el('span',{},...children);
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
  const lists=new Map(kids(root,'num').map(item=>[attribute(item,'numId'),shapes.get(attribute(kid(item,'abstractNumId'),'val'))])),counts=new Map();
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
  const files=await openPackage(file.blob,signal),root=await files.xml('word/document.xml');if(!root)throw Error('the document is damaged.');
  const relations=await files.relations('word/document.xml'),styles=await files.xml('word/styles.xml'),label=numbering(await files.xml('word/numbering.xml'));
  const named=new Map(kids(styles,'style').map(item=>[attribute(item,'styleId'),{name:(attribute(kid(item,'name'),'val')??'').toLowerCase(),list:kid(item,'pPr','numPr')}]));
  const images=pictures(files,signal),notes=[];
  const inline=node=>[...node.children].flatMap(child=>{
    switch(child.localName){
      case 'r':{const props=kid(child,'rPr');if(on(kid(props,'vanish')))return [];const content=inline(child);return content.length?[styled(el('span',{},...content),props,on(kid(props,'b')),on(kid(props,'i')),on(kid(props,'strike')))]:[];}
      case 't':return [child.textContent];
      case 'tab':return ['\t'];
      case 'br':case 'cr':return [el('br')];
      case 'noBreakHyphen':return ['\u2011'];
      case 'hyperlink':return [link(relations.get(attribute(child,'id')),...inline(child))];
      case 'ins':case 'smartTag':case 'fldSimple':case 'AlternateContent':case 'Choice':case 'moveTo':return inline(child);
      case 'sdt':return inline(kid(child,'sdtContent')??child);
      case 'footnoteReference':notes.push(attribute(child,'id'));return [el('sup',{},String(notes.length))];
      case 'drawing':case 'pict':{
        const box=all(child,'txbxContent')[0];if(box)return [el('span',{className:'fp-box'},...blocks(box))];
        const target=relations.get(attribute(all(child,'blip')[0],'embed'))??relations.get(attribute(all(child,'imagedata')[0],'id'));
        return target&&!target.external?[images.make(target.target,all(child,'extent')[0])]:[];
      }
      default:return [];
    }
  });
  const paragraph=node=>{
    const props=kid(node,'pPr'),style=named.get(attribute(kid(props,'pStyle'),'val')),list=kid(props,'numPr')??style?.list,heading=/^heading ([1-6])/.exec(style?.name??'')?.[1]??(style?.name==='title'?1:null);
    const mark=list&&label(attribute(kid(list,'numId'),'val'),Number(attribute(kid(list,'ilvl'),'val')??0)),content=inline(node);
    const out=el(heading?`h${heading}`:'p',{},...(mark?[el('span',{className:'fp-mark'},`${mark} `)]:[]),...content),align=attribute(kid(props,'jc'),'val');
    if(mark&&!heading)out.style.marginLeft=`${1.4*Math.min(LEVELS,Number(attribute(kid(list,'ilvl'),'val')??0)+1)}rem`;
    if(align==='center'||align==='right')out.style.textAlign=align;
    if(!content.length)out.className='fp-gap';
    return out;
  };
  const table=node=>el('div',{className:'fp-wide'},el('table',{},...kids(node,'tr').map(row=>el('tr',{},...kids(row,'tc').map(cell=>el('td',{colSpan:Number(attribute(kid(cell,'tcPr','gridSpan'),'val')??1)},...blocks(cell)))))));
  const block=child=>child.localName==='p'?[paragraph(child)]:child.localName==='tbl'?[table(child)]:child.localName==='sdt'?blocks(kid(child,'sdtContent')??child):[];
  function blocks(node){return [...node.children].flatMap(block);}
  const page=el('article',{className:'fp-page fp-markdown fp-word'}),scroller=el('div',{className:'fp-scroll',tabIndex:0},page);
  for(const [i,child]of [...(kid(root,'body')?.children??[])].entries()){page.append(...block(child));if(i%300===299)await pause();}
  if(notes.length){
    const texts=new Map(kids(await files.xml('word/footnotes.xml'),'footnote').map(item=>[attribute(item,'id'),item]));
    page.append(el('hr'),...notes.flatMap((id,i)=>texts.has(id)?[el('div',{className:'fp-note'},el('sup',{},String(i+1)),...blocks(texts.get(id)))]:[]));
  }
  notice('Text, tables and pictures. Page layout, headers and footers are not shown.');
  stage.replaceChildren(scroller);return images.watch(scroller);
}
async function slides({stage,notice,tools,signal},file){
  const files=await openPackage(file.blob,signal),root=await files.xml('ppt/presentation.xml');if(!root)throw Error('the presentation is damaged.');
  const relations=await files.relations('ppt/presentation.xml'),order=kids(kid(root,'sldIdLst'),'sldId').map(item=>relations.get(linkId(item))?.target).filter(Boolean);
  const images=pictures(files,signal),deck=el('div',{className:'fp-deck'});
  const lines=(body,links)=>kids(body,'p').map(line=>{
    const props=kid(line,'pPr'),level=Number(attribute(props,'lvl')??0),bullet=kid(props,'buChar')||kid(props,'buAutoNum');
    const content=[...line.children].flatMap(run=>run.localName==='br'?[el('br')]:run.localName==='r'||run.localName==='fld'?[(()=>{const format=kid(run,'rPr'),text=styled(el('span',{},kid(run,'t')?.textContent??''),null,attribute(format,'b')==='1',attribute(format,'i')==='1',false),click=kid(format,'hlinkClick');return click?link(links.get(attribute(click,'id')),text):text;})()]:[]);
    if(!content.length)return null;
    const out=el('p',{},...(bullet?['\u2022 ']:[]),...content);if(level)out.style.marginLeft=`${Math.min(LEVELS,level)*1.3}rem`;return out;
  }).filter(Boolean);
  const shapes=(tree,links)=>[...(tree?.children??[])].flatMap(shape=>{
    switch(shape.localName){
      case 'sp':{const kind=attribute(kid(shape,'nvSpPr','nvPr','ph'),'type'),text=lines(kid(shape,'txBody'),links);if(['sldNum','ftr','dt'].includes(kind)||!text.length)return [];return /^(title|ctrTitle)$/.test(kind??'')?[el('h2',{},...text.flatMap((line,i)=>[...(i?[el('br')]:[]),...line.childNodes]))]:[el('div',{className:'fp-shape'},...text)];}
      case 'pic':{const target=links.get(attribute(all(shape,'blip')[0],'embed'));return target&&!target.external?[images.make(target.target,kid(shape,'spPr','xfrm','ext'))]:[];}
      case 'grpSp':return shapes(shape,links);
      case 'AlternateContent':return shapes(kid(shape,'Choice')??kid(shape,'Fallback'),links);
      case 'graphicFrame':{const grid=all(shape,'tbl')[0];return grid?[el('div',{className:'fp-wide'},el('table',{},...kids(grid,'tr').map(row=>el('tr',{},...kids(row,'tc').map(cell=>el('td',{},...lines(kid(cell,'txBody'),links)))))))]:[el('p',{className:'fp-muted'},'[Chart or diagram]')];}
      default:return [];
    }
  });
  if(order.length>SLIDES)notice(`Shows the first ${SLIDES.toLocaleString()} slides.`);
  for(const [i,path]of order.slice(0,SLIDES).entries()){
    const slide=await files.xml(path),links=await files.relations(path);if(signal.aborted)return undefined;
    const content=shapes(kid(slide,'cSld','spTree'),links);
    // The title leads, wherever the file keeps it.
    content.sort((a,b)=>(b.localName==='h2')-(a.localName==='h2'));
    deck.append(el('section',{className:'fp-slide'},el('small',{className:'fp-muted'},`Slide ${i+1}${attribute(slide,'show')==='0'?' (hidden)':''}`),...(content.length?content:[el('p',{className:'fp-muted'},'No text or pictures.')])));
  }
  notice('Text and pictures of each slide. The design is not shown.');
  tools.append(el('span',{className:'fp-count'},`${order.length.toLocaleString()} slides`));
  const scroller=el('div',{className:'fp-scroll',tabIndex:0},deck);stage.replaceChildren(scroller);return images.watch(scroller);
}
async function workbook(view,file){
  const sheets=await openWorkbook(file.blob,view.signal);let cleanup=null,turn=0;
  const choose=el('select',{ariaLabel:'Sheet',onchange:()=>void show(choose.selectedIndex)},...sheets.map(sheet=>el('option',{},sheet.name)));
  async function show(i){
    const mine=++turn;let sheet;view.stage.replaceChildren(el('p',{className:'fp-message'},'Loading\u2026'));
    try{sheet=await sheets[i].load();}catch(error){if(!view.signal.aborted)view.explain(`This sheet cannot be shown: ${error.message}`);return;}
    if(mine!==turn||view.signal.aborted)return;
    cleanup?.();cleanup=null;view.tools.replaceChildren(...(sheets.length>1?[choose]:[]));
    if(!sheet.count){view.stage.replaceChildren(el('p',{className:'fp-message'},'This sheet has no cells.'));return;}
    if(sheet.cut)view.notice('This sheet is very large; its last cells are not shown.');
    cleanup=tableView(view,sheet);
  }
  await show(0);return ()=>{turn++;cleanup?.();};
}
export const officeView=(view,file)=>({docx:word,xlsx:workbook,pptx:slides})[file.format](view,file);
