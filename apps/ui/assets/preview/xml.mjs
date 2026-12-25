// A small strict XML reader. The browser's own one cannot be interrupted and is not
// available in workers; this one stops at the first thing that is not well-formed,
// knows no definitions, and therefore reads every byte only once.
const TAG=/<(\/?)([\w.-]+:)?([\w.-]+)((?:\s+[\w.:-]+\s*=\s*(?:"[^"<]*"|'[^'<]*'))*)\s*(\/?)>|<!\[CDATA\[([\s\S]*?)\]\]>|<!--[\s\S]*?-->|<\?[\s\S]*?\?>/y;
// Real documents stay far below this; code that walks the tree may call itself per level.
const DEPTH=256;
const ATTRIBUTE=/([\w.-]+:)?([\w.-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')/g;
const NAMED={lt:'<',gt:'>',amp:'&',quot:'"',apos:"'"};
const plain=text=>text.includes('&')?text.replace(/&(?:#(\d{1,7})|#x([\da-f]{1,6})|(\w{2,4}));/gi,(all,number,hex,name)=>{
  if(name)return NAMED[name]??all;const code=number?Number(number):parseInt(hex,16);return code<=0x10ffff?String.fromCodePoint(code):all;}):text;

export class Tag{
  constructor(localName,source){this.localName=localName;this.source=source;this.children=[];this.textContent='';}
  /** An attribute by its local name; `prefixed` asks for the one with a prefix. */
  get(name,prefixed=false){
    this.list??=Array.from(this.source.matchAll(ATTRIBUTE),([,prefix,local,a,b])=>[local,Boolean(prefix),plain(a??b)]);
    return this.list.find(item=>item[0]===name&&(!prefixed||item[1]))?.[2]??null;
  }
}
/** Returns step(count), which reads up to count tags and answers whether the end is
 * reached. open(tag) and close(tag) are called in order; a tag's textContent is the text
 * directly before its end. */
export function scan(xml,open,close){
  const stack=[];let at=0,text='',seen=false;const damaged=()=>Error('the document is damaged.');
  return (count=Infinity)=>{
    for(;count>0;count--){
      const next=xml.indexOf('<',at);
      if(next<0){if(stack.length||!seen)throw damaged();return true;}
      if(next>at)text+=plain(xml.slice(at,next));
      TAG.lastIndex=next;const match=TAG.exec(xml);if(!match)throw damaged();at=TAG.lastIndex;
      if(match[6]!==undefined){text+=match[6];continue;}
      const name=match[3];if(name===undefined)continue;
      if(match[1]){const tag=stack.pop();if(tag?.localName!==name)throw damaged();tag.textContent=text;close(tag);}
      else{
        if(!stack.length&&seen)throw damaged();seen=true;
        if(stack.length>=DEPTH)throw Error('the document is nested too deeply to be shown here.');
        const tag=new Tag(name,match[4]);open(tag,stack.at(-1));if(match[5])close(tag);else stack.push(tag);
      }
      text='';
    }
    return false;
  };
}
/** The whole document as a tree of tags; `breathe` is awaited between pieces. */
export async function tree(xml,breathe){
  let root=null;const step=scan(xml,(tag,parent)=>{if(parent)parent.children.push(tag);else root=tag;},()=>{});
  while(!step(2000))await breathe();
  return root;
}
