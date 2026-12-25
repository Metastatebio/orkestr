// The cells of one Excel sheet as text, read from its XML in one pass. Runs in the
// worker, because a small file can hold a very large sheet.
import {formatValue} from './number_format.mjs';

const MAX_ROWS=1048576,MAX_COLUMNS=16384,MAX_CELLS=3e6,MAX_TEXT=48e6;
const TAG=/<(\/?)(?:[\w.-]+:)?([\w.-]+)((?:\s+[\w.:-]+\s*=\s*(?:"[^"]*"|'[^']*'))*)\s*(\/?)>|<!\[CDATA\[([\s\S]*?)\]\]>|<!--[\s\S]*?-->|<\?[\s\S]*?\?>/g;
const NAMED={lt:'<',gt:'>',amp:'&',quot:'"',apos:"'"};
const plain=text=>text.includes('&')?text.replace(/&(?:#(\d{1,7})|#x([\da-f]{1,6})|(\w{2,4}));/gi,(all,number,hex,name)=>{
  if(name)return NAMED[name]??all;const code=number?Number(number):parseInt(hex,16);return code<=0x10ffff?String.fromCodePoint(code):all;}):text;

/** Calls open(name, attributes) and close(name, text), text being what stood directly before the closing tag. */
function read(xml,open,close){
  let from=0;TAG.lastIndex=0;let text='';
  for(let match;(match=TAG.exec(xml));from=TAG.lastIndex){
    text+=plain(xml.slice(from,match.index));
    if(match[5]!==undefined){text+=match[5];continue;}
    const name=match[2];if(name===undefined)continue;
    if(match[1])close(name,text);
    else{open(name,key=>{const found=new RegExp(`(?:^|\\s)${key}\\s*=\\s*(?:"([^"]*)"|'([^']*)')`).exec(match[3]);return found?plain(found[1]??found[2]):null;});if(match[4])close(name,'');}
    text='';
  }
}
/** Texts of the shared table; phonetic hints are left out. */
export function sharedStrings(xml){
  const out=[];let value='',hint=false;
  read(xml,name=>{if(name==='si')value='';if(name==='rPh')hint=true;},(name,text)=>{if(name==='t'&&!hint)value+=text;if(name==='rPh')hint=false;if(name==='si')out.push(value);});
  return out;
}
export const letters=n=>{let out='';for(n++;n>0;n=Math.floor((n-1)/26))out=String.fromCharCode(65+(n-1)%26)+out;return out;};
const column=reference=>{let n=0;for(const char of /^[A-Z]{0,4}/i.exec(reference)[0].toUpperCase())n=n*26+char.charCodeAt(0)-64;return n-1;};
const yes=value=>/^(1|true)$/i.test(value??'');
/**
 * What a sheet shows: `rows` maps a row number to [column, text, column, text, ...], so that
 * gaps cost nothing. `hidden` lists hidden rows and [first, last] columns, `raw` counts the
 * cells whose number format is not supported, `cut` says that a limit left out the rest.
 */
export function parseSheet({xml,strings,formats=[],base1904=false,maxText=MAX_TEXT}){
  const rows=new Map(),hidden={rows:[],columns:[],unlisted:false},raw={count:0,first:''},listed=[];
  let last=0,count=0,columns=0,cells=0,size=0,cut=false,merged=false,mirrored=false,row=null,at=0,type=null,style=0,saved=null,formula=null,rich='';
  const value=()=>{
    if(type==='inlineStr')return rich;
    if(saved===null||saved===''&&type!=='str')return formula===null?'':formula?`=${formula}`:'not calculated';
    if(type==='s')return strings[Number(saved)]??'';
    if(type==='b')return saved==='1'?'TRUE':'FALSE';
    if(type==='str'||type==='e')return saved;
    if(type==='d')return saved.replace('T',' ');
    const number=Number(saved);if(!Number.isFinite(number))return saved;
    const shown=formatValue(number,style in formats?formats[style]:'',base1904);if(shown!==null)return shown;
    if(!raw.count++)raw.first=`${letters(at)}${last}`;return saved;
  };
  read(xml,(name,attribute)=>{
    if(name==='row'){
      last=Number(attribute('r')??last+1);row=null;if(!(last>=1&&last<=MAX_ROWS))return;
      if(yes(attribute('hidden')))hidden.rows.push(last);else listed.push(last);
      if(!cut)row=[];at=-1;
    }else if(name==='c'){const reference=attribute('r');at=reference?column(reference):at+1;type=attribute('t');style=Number(attribute('s')??0);saved=formula=null;rich='';}
    else if(name==='col'){if(yes(attribute('hidden')))hidden.columns.push([Number(attribute('min'))-1,Number(attribute('max'))-1]);}
    else if(name==='sheetFormatPr')hidden.unlisted=yes(attribute('zeroHeight'));
    else if(name==='sheetView')mirrored=yes(attribute('rightToLeft'));
    else if(name==='mergeCell')merged=true;
  },(name,text)=>{
    if(name==='v')saved=text;else if(name==='f')formula=text;else if(name==='t')rich+=text;
    else if(name==='c'&&row&&!cut&&at>=0&&at<MAX_COLUMNS){
      const shown=value();if(shown==='')return;
      // A text used in many cells is copied for each of them, so its length counts each time.
      size+=shown.length+8;if(++cells>MAX_CELLS||size>maxText){cut=true;return;}
      if(!row.length){rows.set(last,row);count=Math.max(count,last);}
      row.push(at,shown);columns=Math.max(columns,at+1);
    }
  });
  if(hidden.unlisted)hidden.listed=listed;
  return {rows,count,columns,cut,merged,mirrored,hidden,raw};
}
/** The rows and columns to show, without the hidden ones, as a source for tableView. */
export function sheetSource({rows,count,columns,hidden},width){
  const gone=new Set(hidden.rows),shown=hidden.unlisted?hidden.listed.filter(n=>n<=count):[];
  if(!hidden.unlisted)for(let n=1;n<=count;n++)if(!gone.has(n))shown.push(n);
  const places=new Map(),head=[];let total=0;
  for(let c=0;c<columns;c++){if(hidden.columns.some(([from,to])=>c>=from&&c<=to))continue;if(total<width){places.set(c,total);head.push(letters(c));}total++;}
  const row=i=>{if(!i)return head;const out=[],cells=rows.get(shown[i-1])??[];for(let k=0;k<cells.length;k+=2){const place=places.get(cells[k]);if(place!==undefined)out[place]=cells[k+1];}return out;};
  return {count:shown.length&&total?shown.length+1:0,columns:total,row,number:i=>shown[i-1],left:{rows:count-shown.length,columns:columns-total}};
}
