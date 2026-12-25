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
/** Small Word, Excel and PowerPoint files, each with a script-like part or an address that must stay unused. */
export function office(){
  const ns='xmlns:w="urn:w" xmlns:a="urn:a" xmlns:p="urn:p" xmlns:r="urn:r"',relations=list=>`<Relationships>${list.map(([id,target,external])=>`<Relationship Id="${id}" Target="${target}"${external?' TargetMode="External"':''}/>`).join('')}</Relationships>`;
  const file=(parts,declare={})=>zip(Object.entries({'[Content_Types].xml':'<Types/>',...parts}).map(([name,data])=>({name,data,declare:declare[name]}))),picture=png(400,200);
  const run=(text,style='')=>`<w:r><w:rPr>${style}</w:rPr><w:t>${text}</w:t></w:r>`,drawing=id=>`<w:r><w:drawing><a:ext/><w:extent cx="3810000" cy="1905000"/><a:blip r:embed="${id}"/></w:drawing></w:r>`;
  const step=(level,text,list=1)=>`<w:p><w:pPr><w:numPr><w:ilvl w:val="${level}"/><w:numId w:val="${list}"/></w:numPr></w:pPr>${run(text)}</w:p>`;
  const docx=file({
    'word/document.xml':`<w:document ${ns}><w:body><w:p><w:pPr><w:pStyle w:val="H1"/></w:pPr>${run('Project report')}</w:p><w:p>${run('A &lt;b&gt;plain&lt;/b&gt; word, ')}${run('a bold one','<w:b/>')}<w:hyperlink r:id="bad">${run('bad link')}</w:hyperlink><w:del>${run('deleted text')}</w:del></w:p>${step(0,'First step')}${step(1,'Detail')}${step(0,'Second step')}${step(4e9,'Absurd level')}${step(0,'Anew',2)}<w:p><w:pPr><w:bidi/></w:pPr>${run('\u05e9\u05dc\u05d5\u05dd')}<w:r><w:endnoteReference w:id="3"/></w:r></w:p><w:p><w:hyperlink r:id="site">${run('www.bank.example')}</w:hyperlink></w:p><w:p>${drawing('pic')}${drawing('far')}</w:p><w:tbl><w:tr><w:tc><w:p>${run('Cell A')}</w:p></w:tc><w:tc><w:p>${run('Cell B')}</w:p></w:tc></w:tr></w:tbl></w:body></w:document>`,
    'word/_rels/document.xml.rels':relations([['pic','media/picture.png'],['far','FOREIGN/picture.png',true],['bad','javascript:hacked=1',true],['site','https://other.example/login',true]]),
    'word/styles.xml':`<w:styles ${ns}><w:style w:styleId="H1"><w:name w:val="heading 1"/></w:style></w:styles>`,
    'word/numbering.xml':`<w:numbering ${ns}><w:abstractNum w:abstractNumId="7"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%1.%2)"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="7"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="7"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num></w:numbering>`,
    'word/endnotes.xml':`<w:endnotes ${ns}><w:endnote w:id="3"><w:p>${run('The endnote')}</w:p></w:endnote></w:endnotes>`,
    'word/media/picture.png':picture,'word/vbaProject.bin':'macro',
  });
  const xlsx=file({
    'xl/workbook.xml':`<workbook ${ns}><sheets><sheet name="Sales" r:id="one"/><sheet name="Old" state="hidden" r:id="two"/><sheet name="Broken" r:id="three"/><sheet name="Wide" r:id="four"/></sheets></workbook>`,
    'xl/_rels/workbook.xml.rels':relations([['one','worksheets/sheet1.xml'],['two','/xl/worksheets/sheet2.xml'],['three','worksheets/sheet3.xml'],['four','worksheets/sheet4.xml']]),
    'xl/styles.xml':'<styleSheet><numFmts><numFmt numFmtId="170" formatCode="[$\u20ac-407] #,##0.00"/></numFmts><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="170"/></cellXfs></styleSheet>',
    'xl/sharedStrings.xml':'<sst><si><t>Product</t></si><si><r><t>Tea &amp; </t></r><r><t>coffee</t></r></si></sst>',
    'xl/worksheets/sheet1.xml':`<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>Price</t></is></c><c r="C1" t="inlineStr"><is><t>Date</t></is></c></row>${Array.from({length:5000},(_,i)=>`<row r="${i+2}"><c r="A${i+2}" t="s"><v>1</v></c><c r="B${i+2}" s="2"><f>1+1</f><v>${1234.5+i}</v></c><c r="C${i+2}" s="1"><v>46381</v></c></row>`).join('')}</sheetData></worksheet>`,
    'xl/worksheets/sheet2.xml':'<worksheet><sheetData><row r="3"><c r="C3"><v>42</v></c><c r="ZZZZZZZZ3"><v>1</v></c></row><row r="99999999999"><c><v>1</v></c></row></sheetData></worksheet>',
    'xl/worksheets/sheet3.xml':'x',
    'xl/worksheets/sheet4.xml':'<worksheet><sheetData><row r="1"><c r="ZZ1"><v>5</v></c></row></sheetData></worksheet>',
  },{'xl/worksheets/sheet3.xml':200e6});
  const shape=(kind,...lines)=>`<p:sp><p:nvSpPr><p:nvPr><p:ph type="${kind}"/></p:nvPr></p:nvSpPr><p:txBody>${lines.map(line=>`<a:p><a:r><a:t>${line}</a:t></a:r></a:p>`).join('')}</p:txBody></p:sp>`;
  const slide=body=>`<p:sld ${ns}><p:cSld><p:spTree>${body}</p:spTree></p:cSld></p:sld>`;
  const cell=(text,more='')=>`<a:tc ${more}><a:txBody><a:p><a:r><a:t>${text}</a:t></a:r></a:p></a:txBody></a:tc>`;
  const pptx=file({
    'ppt/presentation.xml':`<p:presentation ${ns}><p:sldIdLst><p:sldId id="256" r:id="b"/><p:sldId id="257" r:id="a"/></p:sldIdLst></p:presentation>`,
    'ppt/_rels/presentation.xml.rels':relations([['a','slides/slide1.xml'],['b','slides/slide2.xml']]),
    'ppt/slides/slide1.xml':slide(`${shape('body','Revenue up','Costs down')}${shape('title','Results')}<p:pic><p:blipFill><a:blip r:embed="pic"/></p:blipFill><p:spPr><a:xfrm><a:ext cx="3810000" cy="1905000"/></a:xfrm></p:spPr></p:pic>`),
    'ppt/slides/_rels/slide1.xml.rels':relations([['pic','../media/picture.png']]),
    'ppt/slides/slide2.xml':slide(`${shape('ctrTitle','Yearly review')}<p:graphicFrame><a:graphic><a:tbl><a:tr>${cell('Head','gridSpan="2"')}${cell('','hMerge="1"')}</a:tr><a:tr>${cell('x')}${cell('y')}</a:tr></a:tbl></a:graphic></p:graphicFrame>`).replace('<p:sld ','<p:sld show="false" '),'ppt/media/picture.png':picture,
  });
  const entities=file({'word/document.xml':'<!DOCTYPE d [<!ENTITY a "boom">]><w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>&a;</w:t></w:r></w:p></w:body></w:document>'});
  // One table with 40,000 cells, which must not keep Close waiting.
  const long=file({'word/document.xml':`<w:document ${ns}><w:body><w:tbl><w:tblGrid>${'<w:gridCol w:w="900"/>'.repeat(10)}</w:tblGrid>${`<w:tr>${`<w:tc><w:p>${run('cell')}</w:p></w:tc>`.repeat(10)}</w:tr>`.repeat(4000)}</w:tbl></w:body></w:document>`});
  return {docx,xlsx,pptx,entities,long};
}
