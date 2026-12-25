// Reads a ZIP from a Blob: the central directory first, then one entry when it is
// opened. Nothing is written anywhere. An entry can never unpack to more bytes
// than its directory record declares, so a caller decides on the declared size.
import {blobParts} from './blob_parts.mjs';

export const MAX_ENTRIES=100000;
const MAX_DIRECTORY=64*1024*1024;
const CP437='ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ';
const fail=message=>{throw new Error(message);};
const bytes=async blob=>new Uint8Array(await blob.arrayBuffer());
const view=data=>new DataView(data.buffer,data.byteOffset,data.byteLength);

function decodeName(raw){
  try{return new TextDecoder('utf-8',{fatal:true}).decode(raw);}
  catch{return Array.from(raw,b=>b<128?String.fromCharCode(b):CP437[b-128]).join('');}
}
/** Control and direction characters could make a name read as something else. */
export const plainName=name=>name.replace(/[\u0000-\u001f\u007f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,'\ufffd');

async function directory(blob){
  const from=Math.max(0,blob.size-65557-20),tail=await bytes(blob.slice(from)),data=view(tail);
  for(let at=tail.length-22;at>=0;at--){
    if(data.getUint32(at,true)!==0x06054b50)continue;
    let count=data.getUint16(at+10,true),size=data.getUint32(at+12,true),offset=data.getUint32(at+16,true);
    if(at>=20&&data.getUint32(at-20,true)===0x07064b50){
      const record=view(await bytes(blob.slice(Number(data.getBigUint64(at-12,true))).slice(0,56)));
      if(record.byteLength<56||record.getUint32(0,true)!==0x06064b50)fail('This ZIP file is damaged.');
      count=Number(record.getBigUint64(32,true));size=Number(record.getBigUint64(40,true));offset=Number(record.getBigUint64(48,true));
      return {count,size,offset,base:0};
    }
    // Bytes placed before the archive shift every offset by the same amount.
    return {count,size,offset,base:Math.max(0,from+at-size-offset)};
  }
  return fail('This ZIP file is damaged or incomplete: it has no table of contents.');
}
/** {entries, total}: files only, in archive order; `total` counts what the archive declares. */
export async function readZip(blob){
  const {count,size,offset,base}=await directory(blob);
  if(size>MAX_DIRECTORY)fail('The table of contents of this ZIP file is too large to show.');
  const data=await bytes(blob.slice(base+offset,base+offset+size)),record=view(data),entries=[];
  let at=0,seen=0;
  while(at+46<=data.length&&record.getUint32(at,true)===0x02014b50&&entries.length<MAX_ENTRIES){
    seen++;
    const named=record.getUint16(at+28,true),extra=record.getUint16(at+30,true),end=at+46+named+extra+record.getUint16(at+32,true);
    const entry={flags:record.getUint16(at+8,true),method:record.getUint16(at+10,true),packed:record.getUint32(at+20,true),size:record.getUint32(at+24,true),offset:record.getUint32(at+42,true),base,
      name:plainName(decodeName(data.subarray(at+46,at+46+named))).replaceAll('\\','/')};
    if(at+46+named+extra>data.length)break;
    for(let x=at+46+named;x+4<=at+46+named+extra;x+=4+record.getUint16(x+2,true)){
      if(record.getUint16(x,true)!==1)continue;
      let field=x+4;const limit=Math.min(field+record.getUint16(x+2,true),data.length);
      for(const key of ['size','packed','offset'])if(entry[key]===0xffffffff&&field+8<=limit){entry[key]=Number(record.getBigUint64(field,true));field+=8;}
    }
    if(!entry.name.endsWith('/'))entries.push(entry);
    at=end;
  }
  if(!seen&&count)fail('This ZIP file is damaged: its table of contents cannot be read.');
  return {entries,total:Math.max(count,seen)};
}
/** Why an entry cannot be unpacked here, or null. */
export function refusal(entry){
  if(entry.flags&1)return 'This entry is protected with a password. Download the ZIP file and open it with an unzip app.';
  if(entry.method!==0&&entry.method!==8)return `This entry uses compression method ${entry.method}, which browsers cannot unpack. Download the ZIP file instead.`;
  return null;
}
export async function readEntry(blob,entry,{signal,progress=()=>{}}={}){
  const why=refusal(entry);if(why)fail(why);
  const start=entry.base+entry.offset,head=view(await bytes(blob.slice(start,start+30)));
  if(head.byteLength<30||head.getUint32(0,true)!==0x04034b50)fail('This entry is damaged.');
  const from=start+30+head.getUint16(26,true)+head.getUint16(28,true),packed=blob.slice(from,from+entry.packed);
  if(packed.size!==entry.packed)fail('This entry is incomplete.');
  if(entry.method===0){if(entry.packed!==entry.size)fail('This entry is damaged.');return packed;}
  const out=blobParts(),reader=packed.stream().pipeThrough(new DecompressionStream('deflate-raw')).getReader();
  try{
    for(;;){
      signal?.throwIfAborted();
      const part=await reader.read().catch(()=>fail('This entry is damaged.'));
      if(part.done)break;
      if(out.size+part.value.length>entry.size)fail('This entry unpacks to more than the ZIP file declares. It was stopped.');
      out.push(part.value);progress(out.size,entry.size);
    }
  }catch(error){out.clear();throw error;}
  finally{void reader.cancel().catch(()=>{});}
  if(out.size!==entry.size)fail('This entry is incomplete.');
  return out.blob();
}
