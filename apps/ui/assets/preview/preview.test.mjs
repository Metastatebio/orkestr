import test from 'node:test';
import assert from 'node:assert/strict';
import {detect,pixels} from './detect.mjs';
import {MAX_ENTRIES,readEntry,readZip,refusal} from './zip.mjs';
import {cells,delimiter,openCsv} from './csv.mjs';
import {formatJson} from './json.mjs';
import {getEventListeners} from 'node:events';
import {addressed} from './addressed.mjs';
import {compute} from './compute.mjs';
import {builtIn,formatValue} from './number_format.mjs';
import {inside} from './office.mjs';
import {tree} from './xml.mjs';
import {letters,parseSheet,sharedStrings,sheetSource} from './sheet.mjs';
import {numeric} from './views/view_table.mjs';
import {blocksOf,decode,findAll} from './views/view_text.mjs';
import {zip} from '../../../../checks/browser/files/file-preview-files.mjs';

const head=text=>new TextEncoder().encode(text);
test('content decides the viewer before name and declared type',()=>{
  assert.equal(detect(head('%PDF-1.7'),'x.txt','text/plain').kind,'pdf');
  assert.equal(detect(head('PK\x03\x04'),'a.zip','application/octet-stream').kind,'zip');
  assert.equal(detect(head('PK\x03\x04 report.pdf %PDF-1.7'),'a.zip','').kind,'zip','a ZIP may start with an unpacked PDF');
  assert.equal(detect(head('\n\n%PDF-1.7'),'a.pdf','').kind,'pdf','a PDF may start with other bytes');
  assert.deepEqual(detect(head('PK\x03\x04'),'a.docx','').label,'Word document');
  assert.equal(detect(head('<html><script>'),'photo.png','image/png').kind,'text','HTML named as a picture stays text');
  assert.equal(detect(head('<!doctype html>'),'a.html','').kind,'html');
  assert.equal(detect(head('# Title'),'a.md','').kind,'markdown');
  assert.equal(detect(head('a,b'),'export','text/csv').kind,'table');
  assert.equal(detect(head('plain'),'no-extension','application/octet-stream').kind,'text');
  assert.equal(detect(new Uint8Array([0,1,2,0]),'x.dat','').kind,'binary');
  assert.equal(detect(new Uint8Array([0,0,0,24,...head('ftypheic')]),'a.jpg','image/jpeg').type,'image/heic');
  assert.equal(detect(new Uint8Array([0,0,0,24,...head('ftypisom')]),'a.mp4','').kind,'video');
  assert.equal(detect(new Uint8Array([0xff,0xfe,0x61,0]),'a.csv','').kind,'table','UTF-16 is text');
});
test('picture sizes are read before decoding',()=>{
  const png=new Uint8Array(24);new DataView(png.buffer).setUint32(16,30000);new DataView(png.buffer).setUint32(20,20000);
  assert.deepEqual(pixels(png,'image/png'),[30000,20000]);
  assert.deepEqual(pixels(new Uint8Array([0xff,0xd8,0xff,0xe0,0,4,0,0,0xff,0xc0,0,17,8,0x10,0,0x20,0]),'image/jpeg'),[8192,4096]);
  assert.equal(pixels(new Uint8Array(3),'image/png'),null);
});
test('ZIP: stored, deflated, nested, foreign names and leading bytes',async()=>{
  const inner=zip([{name:'deep.txt',data:'nested'}]);
  const archive=zip([{name:'folder/'},{name:'folder/a.txt',data:'hello '.repeat(1000)},{name:'stored.bin',data:Buffer.from([1,2,3]),store:true},{name:'inner.zip',data:inner},{rawName:Buffer.from([0x81,0x2e,0x74]),data:'x'},{name:'evil\u202egnp.exe',data:'x'}]);
  for(const blob of [new Blob([archive]),new Blob(['#!/bin/sh\n',archive])]){
    const {entries,total}=await readZip(blob);
    assert.deepEqual([entries.map(e=>e.name),total],[['folder/a.txt','stored.bin','inner.zip','ü.t','evil\ufffdgnp.exe'],6]);
    assert.equal(await(await readEntry(blob,entries[0])).text(),'hello '.repeat(1000));
    assert.deepEqual([...new Uint8Array(await(await readEntry(blob,entries[1])).arrayBuffer())],[1,2,3]);
    const nested=await readEntry(blob,entries[2]);
    assert.equal(await(await readEntry(nested,(await readZip(nested)).entries[0])).text(),'nested');
  }
});
test('ZIP: an entry that unpacks to more than declared is stopped',async()=>{
  const bomb=zip([{name:'bomb',data:Buffer.alloc(50*1024*1024),declare:1000}]),blob=new Blob([bomb]);
  let most=0;const [entry]=(await readZip(blob)).entries;
  await assert.rejects(readEntry(blob,entry,{progress:done=>{most=done;}}),/more than the ZIP file declares/);
  assert.ok(most<=1000);
});
test('ZIP: too many entries, passwords, unknown methods and damage are named',async()=>{
  const many=zip(Array.from({length:MAX_ENTRIES+5},(_,i)=>({name:`${i}`,data:'',store:true}))),read=await readZip(new Blob([many]));
  assert.equal(read.entries.length,MAX_ENTRIES);
  assert.match(refusal({flags:1,method:8}),/password/);assert.match(refusal({flags:0,method:12}),/method 12/);
  await assert.rejects(readZip(new Blob(['PK\x03\x04 cut off'])),/damaged or incomplete/);
  const cut=zip([{name:'a',data:'hello '.repeat(99)}]);cut.fill(0xff,35,45);
  const blob=new Blob([cut]);await assert.rejects(readEntry(blob,(await readZip(blob)).entries[0]),/damaged|incomplete|more than/);
});
test('CSV: separators, quotes, line breaks in cells and a stray quote',async()=>{
  assert.equal(delimiter('a;b;c\n1,5;2;3\n','csv'),';');assert.equal(delimiter('a\tb','tsv'),'\t');
  const table=await openCsv('name,note\r\n"Doe, J.","line 1\nline ""2"""\r\nx,\r\n','csv');
  assert.equal(table.count,3);assert.deepEqual([0,1,2].map(table.row),[['name','note'],['Doe, J.','line 1\nline "2"'],['x','']]);
  const stray=await openCsv('size,n\n"5 inch,1\n6,2\n','csv');assert.equal(stray.count,3);
  assert.deepEqual(cells('a,"b"c,',','),['a','bc','']);
});
test('JSON is re-indented without changing numbers or strings',()=>{
  assert.equal(formatJson('{"n":12345678901234567890,"a":[1.0,{}],"s":"{\\"x\\": 1}"}'),'{\n  "n": 12345678901234567890,\n  "a": [\n    1.0,\n    {}\n  ],\n  "s": "{\\"x\\": 1}"\n}');
  assert.throws(()=>formatJson('{"a":'));
});
test('text blocks cover the whole text once, also for one endless line; search keeps offsets',()=>{
  for(const text of ['',Array.from({length:5000},(_,i)=>`line ${i}`).join('\n'),'x😀'.repeat(40000),`${'y'.repeat(50000)}\nshort\n${'z'.repeat(50000)}`]){
    const starts=blocksOf(text);assert.equal(starts[0],0);
    assert.equal(starts.map((s,i)=>text.slice(s,starts[i+1])).join(''),text);
    for(const [i,start]of starts.entries()){assert.ok((starts[i+1]??text.length)-start<=32000);assert.ok(!i||start>starts[i-1]);assert.notEqual(text.charCodeAt(start)&0xfc00,0xdc00);}
  }
  assert.deepEqual(findAll('İstanbul a.b istanbul A.B','a.b'),[[9,3],[22,3]]);
  assert.equal(decode(new Uint8Array([0x4d,0xfc,0x6c,0x6c])),'Müll');
});
test('hostile cells, deep JSON and one very long line cost no noticeable time',()=>{
  const start=performance.now();
  assert.deepEqual(['1,234.50 %','-7','',`${' '.repeat(50000)}N/A`.trimStart(),`1${' '.repeat(40)}N/A${' '.repeat(50000)}`].map(numeric),[true,true,true,false,false]);
  assert.throws(()=>formatJson('['.repeat(5000)+'1,'.repeat(5000)+'1'+']'.repeat(5000)),/too large when indented/);
  assert.equal(blocksOf('x'.repeat(32e6)).length,2000);
  assert.ok(performance.now()-start<3000);
});
const ACCOUNTING='_-* #,##0.00 "€"_-;-* #,##0.00 "€"_-;_-* "-"?? "€"_-;_-@_-';
test('Excel: a number reads as its format shows it',()=>{
  for(const [value,code,shown]of [
    [27,'00000','00027'],[7,'"No. "0','No. 7'],[.1234,'0.0%','12.3%'],[1234.5,'[$€-407] #,##0.00','€ 1,234.50'],[1234567,'#,##0','1,234,567'],[1.5,'0.##','1.5'],[1,'0.##','1.'],[.5,'#.00','.50'],[1.005,'0.00','1.01'],[.285,'0%','29%'],[9.996,'0.00E+00','1.00E+01'],[12345678,'#,##0,,"M"','12M'],
    [-1234.5,ACCOUNTING,'-1,234.50 €'],[0,ACCOUNTING,'- €'],[-5,'#,##0;[Red](#,##0)','(5)'],[-5,'0.00','-5.00'],[-.001,'0.00','0.00'],[.00012,'0.00E+00','1.20E-04'],[.1+.2,'','0.3'],[-3,'General','-3'],
    [1.5,'[h]:mm:ss','36:00:00'],[1.5,'[h]:mm','36:00'],[1.5,'h:mm','12:00'],[.3784722,'h:mm','9:04'],[.3784722,'hh:mm:ss.0','09:05:00.0'],[.99999,'h:mm','23:59'],
    [46381.75,'dd.mm.yyyy hh:mm','2026-12-25 18:00'],[46381,'[$-407]d. mmmm yyyy;@','2026-12-25'],[46381,'yyyymmdd','2026-12-25'],[1,'yyyy','1900-01-01'],[59,'d.m.yy','1900-02-28'],[60,'d.m.yy','1900-02-29'],[61,'d.m.yy','1900-03-01'],
  ])assert.equal(formatValue(value,code),shown,`${value} as ${code}`);
  assert.equal(formatValue(0,'yyyy-mm-dd',true),'1904-01-01');
});
test('Excel: a percent sign that is only text does not multiply',()=>{
  for(const code of ['0"%"','0\\%','0[$%]'])assert.equal(formatValue(12,code),'12%',code);
  assert.equal(formatValue(12,'0%'),'1200%');
});
test('Excel: a format that is not supported is refused, not guessed',()=>{
  for(const [value,code]of [[42.5/86400,'mm:ss'],[42.5/86400,'mm:ss.0'],[.75,'h:mm AM/PM'],[.75,builtIn(18)],[.75,'[mm]:ss'],[.75,'hh:mm "h"'],[.75,'h:mm;0'],[-1.5,'[h]:mm'],[46381,'mmmmm yy'],[5,'?/8'],[1500,'0.0,'],[5,'0*-'],[-5,'0;h:mm'],[5,'[$-D000401]0'],[.5,'# ?/?'],[15,'000-00'],[5,'[>100]0;0.0'],[5,';;;'],[3,'ggge'],[2.5,'0.0 x'],[-1,'yyyy-mm-dd'],[1e15,'yyyy-mm-dd'],[1,null],[7,`${'0'.repeat(30)}`]])assert.equal(formatValue(value,code),null,`${value} as ${code}`);
});
const sheet=(body,more={})=>parseSheet({strings:[],...more,xml:`<worksheet>${body}</worksheet>`}),table=parsed=>{const source=sheetSource(parsed,200);return Array.from({length:source.count},(_,i)=>i?[source.number(i),...source.row(i)]:source.row(0));};
test('Excel: cell kinds, formulas without a result, raw values with a remark',()=>{
  const strings=sharedStrings('<x:sst xmlns:x="u"><x:si><x:t xml:space="preserve"> a &#x20AC; </x:t></x:si><x:si><x:t>東</x:t><x:rPh><x:t>hint</x:t></x:rPh></x:si></x:sst>');
  assert.deepEqual(strings,[' a € ','東']);assert.deepEqual([0,25,26,701,702].map(letters),['A','Z','AA','ZZ','AAA']);
  const parsed=sheet('<sheetData><row><c t="s"><v>1</v></c><c r="C1" t="b"><v>1</v></c></row><!-- <row r="9"> --><row r="4"><c r="A4"><f>A1&amp;"x>y"</f></c><c r="B4" t="e"><v>#N/A</v></c><c t="str"><v><![CDATA[a<b]]></v></c></row><row r="5"><c><f>SUM(A1)</f><v></v></c><c><f t="shared" si="0"/><v/></c><c s="1"><v>0.5</v></c><c t="str"><f>""</f><v></v></c></row></sheetData>',{strings,formats:['','# ?/?']});
  assert.deepEqual(table(parsed),[['A','B','C'],[1,'東',undefined,'TRUE'],[2],[3],[4,'=A1&"x>y"','#N/A','a<b'],[5,'=SUM(A1)','not calculated','0.5']]);
  assert.deepEqual(parsed.raw,{count:1,first:'C5'});
});
test('Excel: hidden rows and columns are left out; merged cells and right-to-left are reported',()=>{
  const cells=n=>['A','B','C'].map(c=>`<c r="${c}${n}" t="str"><v>${c}${n}</v></c>`).join('');
  const parsed=sheet(`<sheetViews><sheetView rightToLeft="1"/></sheetViews><cols><col min="2" max="2" hidden="1"/></cols><sheetData><row r="1">${cells(1)}</row><row r="2" hidden="1">${cells(2)}</row><row r="3">${cells(3)}</row></sheetData><mergeCells><mergeCell ref="A1:C1"/></mergeCells>`);
  assert.deepEqual(table(parsed),[['A','C'],[1,'A1','C1'],[3,'A3','C3']]);
  assert.deepEqual([sheetSource(parsed,200).left,parsed.merged,parsed.mirrored],[{rows:1,columns:1},true,true]);
  const unlisted=sheet(`<sheetFormatPr zeroHeight="1"/><sheetData><row r="5">${cells(5)}</row></sheetData>`);
  assert.deepEqual(table(unlisted),[['A','B','C'],[5,'A5','B5','C5']]);assert.equal(sheetSource(unlisted,200).left.rows,4);
});
test('Excel: gaps cost nothing and a text used often counts each time',()=>{
  const far=sheet(`<sheetData>${Array.from({length:500},(_,i)=>`<row r="${(i+1)*2000}"><c r="XFD${(i+1)*2000}"><v>1</v></c></row>`).join('')}</sheetData>`);
  assert.ok(JSON.stringify([...far.rows]).length<20000);assert.deepEqual([far.count,far.columns],[1000000,16384]);
  assert.equal(sheetSource(far,200).row(2000).length,0);
  const often=sheet(`<sheetData>${'<row><c t="s"><v>0</v></c></row>'.repeat(1000)}</sheetData>`,{strings:['x'.repeat(10000)],maxText:1e6});
  assert.equal(often.cut,true);assert.ok(often.rows.size<100);
});
test('a finished worker leaves nothing on the signal of the open file',async()=>{
  const native=globalThis.Worker,ended=[];
  globalThis.Worker=class{postMessage({input}){queueMicrotask(()=>this.onmessage?.({data:input}));}terminate(){ended.push(this);}};
  try{
    const abort=new AbortController();
    assert.equal(await compute('any',{value:7},abort.signal),7);await assert.rejects(compute('any',{error:'no'},abort.signal),/no/);
    assert.equal(getEventListeners(abort.signal,'abort').length,0);assert.ok(ended.length===2&&ended.every(worker=>!worker.onmessage&&!worker.onerror));
    const running=compute('any',{value:1},abort.signal);abort.abort();await assert.rejects(running,{name:'AbortError'});assert.equal(ended.length,3);
  }finally{globalThis.Worker=native;}
});
test('a server file that turns out too large shows the beginning of its text',async()=>{
  // The listing may be old: only the server's answer decides.
  const native=globalThis.fetch,asked=[];let kind='text';
  globalThis.fetch=async address=>{asked.push(address);return address==='head'?Response.json({size:30e6,preview:{kind,text:'first lines'}}):address==='small'?new Response('whole'):Response.json({message:'too large'},{status:413});};
  try{
    const load=file=>addressed({name:'a.log',head:'head',...file}).load(undefined,()=>{});
    const link=await load({url:'file'});assert.deepEqual([await link.blob.text(),link.size,Boolean(link.part)],['first lines',30e6,true]);
    assert.ok((await load({url:'file',size:5})).part);assert.deepEqual(asked,['file','head','file','head']);
    const small=await load({url:'small',size:9e7});assert.deepEqual([await small.blob.text(),small.part],['whole',undefined]);
    kind='binary';await assert.rejects(load({url:'file'}),/too large to be opened/);
  }finally{globalThis.fetch=native;}
});
test('XML: read once, in steps, and refused when it is not well-formed',async()=>{
  let pauses=0;const root=await tree(`<?xml version="1.0"?><w:a xmlns:w="u">${'<w:b w:id="1" id=\'&lt;2\'>x&amp;y</w:b>'.repeat(3000)}<!-- <c> --><c/></w:a>`,async()=>{pauses++;});
  assert.deepEqual([root.localName,root.children.length,pauses>1],['a',3001,true]);
  assert.deepEqual([root.children[0].textContent,root.children[0].get('id'),root.children[0].get('missing')],['x&y','1',null]);
  const start=performance.now();
  for(const bad of ['','text','<a>','<a></b>','<a/><b/>','<a b=1/>','<!DOCTYPE a><a/>','<a>'+'<!--'.repeat(2e6),'<a '+' '.repeat(5e6),'<a>'+'<![CDATA['.repeat(1e6)])await assert.rejects(tree(bad,async()=>{}),/damaged/);
  assert.ok(performance.now()-start<3000);
  const deep=n=>tree('<a>'.repeat(n)+'</a>'.repeat(n),async()=>{});
  assert.equal(inside(await deep(256),'b'),null);await assert.rejects(deep(100000),/nested too deeply/);
});
