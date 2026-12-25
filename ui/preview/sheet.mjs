// The cells of one Excel sheet as text, read from its XML in one pass. Runs in the
// worker, because a small file can hold a very large sheet.
const DATES=new Set([14,15,16,17,18,19,20,21,22,45,46,47]),MAX_ROWS=1048576,MAX_COLUMNS=16384,MAX_CELLS=5e6;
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
const bare=code=>code.replace(/"[^"]*"|\\.|\[[^\]]*\]|_./g,'');
export const isDate=(id,code='')=>DATES.has(id)||/[dmyhs]/i.test(bare(code).replace(/general/i,''));

export function formatDate(serial,base1904=false){
  // Excel counts a 29 February 1900 that never existed.
  const days=base1904?serial+1462:serial<60?serial+1:serial,moment=new Date(Math.round((days-25569)*86400)*1000);
  if(Number.isNaN(moment.getTime()))return String(serial);
  const [day,time]=moment.toISOString().replace(/\..*$/,'').split('T');
  return !base1904&&serial>=0&&serial<1?time:time==='00:00:00'?day:`${day} ${time.replace(/:00$/,'')}`;
}
const formatters=new Map();
export function formatNumber(value,code=''){
  const number=Number(value);if(!Number.isFinite(number))return value;
  let format=formatters.get(code);
  if(!format){
    const section=code.split(';')[0],pattern=bare(section),decimals=Math.min(20,/\.(0+)/.exec(pattern)?.[1].length??0),more=/\.0*(#+)/.exec(pattern)?.[1].length??0;
    const symbol=/\[\$([^\-\]]+)/.exec(section)?.[1]??/["\\]?([€$£₺])/.exec(section)?.[1];
    format={as:!/0/.test(pattern)||/[eE][+-]/.test(pattern)?null:new Intl.NumberFormat('en-US',{minimumFractionDigits:decimals,maximumFractionDigits:Math.min(20,decimals+more),useGrouping:/[#0],[#0]/.test(pattern)}),percent:pattern.includes('%'),symbol:symbol?`${symbol} `:''};
    formatters.set(code,format);
  }
  if(!format.as)return String(Number(number.toPrecision(15)));
  return `${format.symbol}${format.as.format(format.percent?number*100:number)}${format.percent?'%':''}`;
}
/** {rows, count, columns, cut}; rows[i] is the list of cell texts of row i+1, missing where the row is empty. */
export function parseSheet({xml,strings,formats=[],base1904=false}){
  const rows=[];let count=0,columns=0,cells=0,cut=false,row=null,at=0,type=null,style=0,raw=null,formula=null,rich='';
  const value=()=>{
    if(type==='inlineStr')return rich;
    if(raw===null)return formula?`=${formula}`:'';
    if(type==='s')return strings[Number(raw)]??'';
    if(type==='b')return raw==='1'?'TRUE':'FALSE';
    if(type==='str'||type==='e')return raw;
    if(type==='d')return raw.replace('T',' ');
    const {code='',date=false}=formats[style]??{};return date&&raw!==''?formatDate(Number(raw),base1904):formatNumber(raw,code);
  };
  read(xml,(name,attribute)=>{
    if(name==='row'){const number=Number(attribute('r')??count+1);row=null;if(number>=1&&number<=MAX_ROWS&&!cut){count=Math.max(count,number);row=rows[number-1]=[];at=-1;}}
    else if(name==='c'){const reference=attribute('r');at=reference?column(reference):at+1;type=attribute('t');style=Number(attribute('s')??0);raw=formula=null;rich='';}
  },(name,text)=>{
    if(name==='v')raw=text;else if(name==='f')formula=text;else if(name==='t')rich+=text;
    else if(name==='c'&&row&&at>=0&&at<MAX_COLUMNS){
      const shown=value();if(shown==='')return;
      while(row.length<at)row.push('');row[at]=shown;columns=Math.max(columns,at+1);if(++cells>=MAX_CELLS)cut=true;
    }
  });
  return {rows,count,columns,cut};
}
