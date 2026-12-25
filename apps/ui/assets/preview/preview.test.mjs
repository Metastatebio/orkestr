import test from 'node:test';
import assert from 'node:assert/strict';
import {detect,pixels} from './detect.mjs';
import {MAX_ENTRIES,readEntry,readZip,refusal} from './zip.mjs';
import {cells,delimiter,openCsv} from './csv.mjs';
import {formatJson} from './json.mjs';
import {numeric} from './view_table.mjs';
import {blocksOf,decode,findAll} from './view_text.mjs';
import {zip} from '../../../../ci/headless-file-preview-files.mjs';

const head=text=>new TextEncoder().encode(text);
test('content decides the viewer before name and declared type',()=>{
  assert.equal(detect(head('%PDF-1.7'),'x.txt','text/plain').kind,'pdf');
  assert.equal(detect(head('PK\x03\x04'),'a.zip','application/octet-stream').kind,'zip');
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
