// Markdown drawn as DOM nodes from the parser's tokens. HTML inside the file stays
// text, only web and mail links open, and pictures from the network are not loaded.
import {compute} from './compute.mjs';
import {el} from './dom.mjs';

const entity=text=>text.includes('&')?new DOMParser().parseFromString(text.replaceAll('<','&lt;'),'text/html').documentElement.textContent:text;
const safeLink=href=>/^(https?:\/\/|mailto:)/i.test(href)?href:null;
const inline=token=>token.tokens?token.tokens.map(draw):[entity(token.text??token.raw??'')];

function picture(token){
  if(/^data:image\/(png|jpeg|gif|webp);base64,/i.test(token.href))return el('img',{src:token.href,alt:token.text});
  const label=`[Picture: ${token.text||token.href}]`,href=safeLink(token.href);
  return href?el('a',{href,target:'_blank',rel:'noopener noreferrer'},label):el('span',{className:'fp-muted'},label);
}
function item(token,task){
  const node=el('li',{},...(token.tokens??[]).filter(part=>part.type!=='checkbox').map(draw));
  if(task){node.className='fp-task';node.prepend(el('input',{type:'checkbox',checked:token.checked===true,disabled:true}));}
  return node;
}
function draw(token){
  switch(token.type){
    case 'space':case 'def':return '';
    case 'heading':return el(`h${Math.min(6,token.depth)}`,{},...inline(token));
    case 'paragraph':return el('p',{},...inline(token));
    case 'text':return el('span',{},...inline(token));
    case 'strong':case 'em':case 'del':return el(token.type,{},...inline(token));
    case 'codespan':return el('code',{},token.text);
    case 'code':return el('pre',{},el('code',{},token.text));
    case 'blockquote':return el('blockquote',{},...token.tokens.map(draw));
    case 'list':return el(token.ordered?'ol':'ul',token.ordered&&token.start!==''?{start:token.start}:{},...token.items.map(entry=>item(entry,entry.task)));
    case 'hr':return el('hr');
    case 'br':return el('br');
    case 'link':{const href=safeLink(token.href);return href?el('a',{href,target:'_blank',rel:'noopener noreferrer'},...inline(token)):el('span',{},...inline(token));}
    case 'image':return picture(token);
    case 'escape':return token.text;
    case 'html':return /^<br\s*\/?>$/i.test(token.raw.trim())?el('br'):el('span',{className:'fp-muted'},token.raw);
    case 'table':{
      const row=(cells,tag)=>el('tr',{},...cells.map((cell,i)=>{const node=el(tag,{},...inline(cell));node.style.textAlign=token.align[i]??'';return node;}));
      return el('div',{className:'fp-wide'},el('table',{},el('thead',{},row(token.header,'th')),el('tbody',{},...token.rows.map(cells=>row(cells,'td')))));
    }
    default:return entity(token.raw??'');
  }
}
export async function markdownView({stage,signal},text){
  const tokens=await compute('markdown',text,signal);
  stage.replaceChildren(el('div',{className:'fp-scroll',tabIndex:0},el('article',{className:'fp-page fp-markdown'},...tokens.map(draw))));
}
