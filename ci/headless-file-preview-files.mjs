// Synthetic files for the viewer tests, built from scratch: ZIP, PDF and PNG.
import {crc32,deflateRawSync,deflateSync} from 'node:zlib';

/** Entries are {name, data, store, declare, rawName}; `declare` writes a false unpacked size. */
export function zip(entries){
  const files=[],records=[];let offset=0;
  for(const {name='',rawName,data='',store=false,declare}of entries){
    const bytes=Buffer.from(data),packed=store?bytes:deflateRawSync(bytes),label=rawName??Buffer.from(name);
    const common=Buffer.alloc(26);
    common.writeUInt16LE(20,0);common.writeUInt16LE(rawName?0:0x800,2);common.writeUInt16LE(store?0:8,4);
    common.writeUInt32LE(crc32(bytes),10);common.writeUInt32LE(packed.length,14);common.writeUInt32LE(declare??bytes.length,18);common.writeUInt16LE(label.length,22);
    const local=Buffer.concat([Buffer.from('PK\x03\x04'),common,label,packed]),where=Buffer.alloc(14);where.writeUInt32LE(offset,10);
    records.push(Buffer.concat([Buffer.from('PK\x01\x02\x14\x00'),common,where,label]));files.push(local);offset+=local.length;
  }
  const directory=Buffer.concat(records),end=Buffer.alloc(22);end.write('PK\x05\x06','latin1');
  const count=Math.min(entries.length,0xffff);end.writeUInt16LE(count,8);end.writeUInt16LE(count,10);end.writeUInt32LE(directory.length,12);end.writeUInt32LE(offset,16);
  return Buffer.concat([...files,directory,end]);
}
const gradient=(width,height)=>{const raw=Buffer.alloc(width*height*3);for(let y=0;y<height;y++)for(let x=0;x<width;x++)raw.set([Math.floor(255*x/width),Math.floor(255*y/height),140],(y*width+x)*3);return raw;};
export function png(width,height){
  const chunk=(type,data)=>{const body=Buffer.concat([Buffer.from(type),data]),out=Buffer.alloc(8);out.writeUInt32BE(data.length,0);out.writeUInt32BE(crc32(body),4);return Buffer.concat([out.subarray(0,4),body,out.subarray(4)]);};
  const header=Buffer.alloc(13);header.writeUInt32BE(width,0);header.writeUInt32BE(height,4);header.set([8,2,0,0,0],8);
  const pixels=gradient(width,height),rows=Array.from({length:height},(_,y)=>Buffer.concat([Buffer.from([0]),pixels.subarray(y*width*3,(y+1)*width*3)]));
  return Buffer.concat([Buffer.from('\x89PNG\r\n\x1a\n','latin1'),chunk('IHDR',header),chunk('IDAT',deflateSync(Buffer.concat(rows))),chunk('IEND',Buffer.alloc(0))]);
}
/** Text in a font that is not embedded, plus one picture per page; every tenth page is landscape. `huge` adds a picture of 81 megapixels. */
export function pdf(pages,{huge=false}={}){
  const objects=[null,'<< /Type /Catalog /Pages 2 0 R /OpenAction << /S /JavaScript /JS (app.alert\\(1\\)) >> >>',null,'<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>'];
  const stream=(dictionary,data)=>Buffer.concat([Buffer.from(`<< ${dictionary} /Length ${data.length} >>\nstream\n`),data,Buffer.from('\nendstream')]);
  const picture=objects.push(stream('/Type /XObject /Subtype /Image /Width 200 /Height 100 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode',deflateSync(gradient(200,100))))-1;
  const large=huge?objects.push(stream('/Type /XObject /Subtype /Image /Width 9000 /Height 9000 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode',deflateSync(Buffer.alloc(81e6))))-1:picture;
  const kids=[];
  for(let n=1;n<=pages;n++){
    const wide=n%10===0,[width,height]=wide?[842,595]:[595,842],lines=[`BT /F 28 Tf 50 ${height-80} Td (Synthetic report, page ${n}) Tj ET`,`q 300 0 0 150 50 ${height-270} cm /P Do Q`,`0 1 1 0 k 400 ${height-270} 100 100 re f`];
    for(let i=0;i<Math.floor((height-340)/16);i++)lines.push(`BT /F 11 Tf 50 ${height-300-i*16} Td (Line ${i+1}: the quick brown fox jumps over the lazy dog, twice on ${n}.) Tj ET`);
    const content=objects.push(stream('/Filter /FlateDecode',deflateSync(Buffer.from(lines.join('\n')))))-1;
    kids.push(objects.push(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 ${width} ${height}] /Contents ${content} 0 R /Resources << /Font << /F 3 0 R >> /XObject << /P ${n===1?large:picture} 0 R >> >> >>`)-1);
  }
  objects[2]=`<< /Type /Pages /Count ${pages} /Kids [${kids.map(id=>`${id} 0 R`).join(' ')}] >>`;
  const parts=[Buffer.from('%PDF-1.7\n')],offsets=[];let at=parts[0].length;
  objects.forEach((object,id)=>{if(!id)return;offsets[id]=at;const part=Buffer.concat([Buffer.from(`${id} 0 obj\n`),Buffer.from(object),Buffer.from('\nendobj\n')]);parts.push(part);at+=part.length;});
  parts.push(Buffer.from(`xref\n0 ${objects.length}\n0000000000 65535 f \n${offsets.slice(1).map(o=>`${String(o).padStart(10,'0')} 00000 n \n`).join('')}trailer << /Size ${objects.length} /Root 1 0 R >>\nstartxref\n${at}\n%%EOF\n`));
  return Buffer.concat(parts);
}
