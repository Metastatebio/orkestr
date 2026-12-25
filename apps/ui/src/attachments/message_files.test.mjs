import test from 'node:test';
import assert from 'node:assert/strict';
import {mountMessageFiles} from './message_files.mjs';
class Element {
  constructor(tag){this.tag=tag;this.children=[];this.attrs={};this.style={};}
  append(...nodes){this.children.push(...nodes);}
  insertBefore(node,before){this.children.splice(this.children.indexOf(before),0,node);}
  replaceChildren(...nodes){this.children=nodes;}
  setAttribute(k,v){this.attrs[k]=v;}
  click(){return this.onclick?.();}
  find(text){return this.children.flatMap(n=>[n,...n.all()]).find(n=>n.textContent===text);}
  all(){return this.children.flatMap(n=>[n,...n.all()]);}
}
const conversation='00000000-0000-4000-8000-000000000001',id='00000000-0000-4000-8000-000000000002';
const metadata=type=>({file:{filename:'file',media_type:type,plaintext_size:3}});
// Stands in for the viewer: records what it was given, and reads the bytes like it.
function fakeViewer(){
  const opened=[];let closed=0;
  return {opened,closed:()=>closed,loadViewer:async()=>({openViewer(sources,index){opened.push({sources,index});return {close(){closed++;}};}})};
}
function fixture(type='image/png',picker){
  globalThis.document={createElement:tag=>new Element(tag)};
  const root=new Element('div'),made=[],revoked=[],viewer=fakeViewer();
  const client={status:async()=>metadata(type),download:async(_m,sink)=>{await sink.write(new Uint8Array([1,2,3]));await sink.close();}};
  const view=mountMessageFiles({conversation,files:[{kind:'encrypted',id}],root},{client,picker,loadViewer:viewer.loadViewer,url:{createObjectURL(){const x=`blob:${made.length}`;made.push(x);return x;},revokeObjectURL:x=>revoked.push(x)}});
  return {root,view,made,revoked,client,viewer};
}
test('every type opens in the viewer, which gets verified metadata and bytes, and closes with the card',async()=>{
  for(const type of ['application/pdf','application/zip','image/png','text/html','application/octet-stream']){
    const f=fixture(type);
    assert.ok(f.root.find('Preview')&&f.root.find('Download'),`${type}: both actions at once`);
    await f.root.find('Preview').click();
    const {sources,index}=f.viewer.opened[0];
    assert.deepEqual(await sources[index].describe(),{name:'file',type,size:3});
    const seen=[],loaded=await sources[index].load(undefined,(done,total)=>seen.push([done,total]));
    assert.deepEqual([loaded.name,loaded.type,...new Uint8Array(await loaded.blob.arrayBuffer())],['file',type,1,2,3]);
    assert.equal(loaded.blob.type,'','the bytes carry no active type');
    assert.deepEqual(seen,[[3,3]]);assert.equal(f.root.children[0].attrs['data-verified'],'true');
    f.view.close();assert.equal(f.viewer.closed(),1);assert.equal(f.made.length,0);
    await assert.rejects(sources[index].load(undefined,()=>{}),/closed/);
  }
});
test('the viewer steps through all files of one answer, starting at the opened one',async()=>{
  globalThis.document={createElement:tag=>new Element(tag)};
  const root=new Element('div'),viewer=fakeViewer(),client={status:async()=>metadata('text/plain')};
  const view=mountMessageFiles({conversation,files:[{kind:'encrypted',id,name:'a.txt',media_type:'text/plain',size:3},{kind:'encrypted',id,name:'b.zip'}],root},{client,loadViewer:viewer.loadViewer});
  await root.children[1].find('Preview').click();
  assert.equal(viewer.opened[0].index,1);assert.deepEqual(viewer.opened[0].sources.map(s=>[s.name,s.size]),[['a.txt',3],['b.zip',undefined]]);
  view.close();
});
test('a viewer that cannot be loaded says so and leaves Download',async()=>{
  globalThis.document={createElement:tag=>new Element(tag)};
  const root=new Element('div');
  const view=mountMessageFiles({conversation,files:[{kind:'encrypted',id}],root},{client:{},loadViewer:async()=>{throw Error('offline');}});
  await root.find('Preview').click();
  assert.ok(root.all().some(n=>/viewer could not be loaded/.test(n.textContent||'')));assert.ok(root.find('Download'));view.close();
});
test('closing while save picker is pending never opens a writable destination',async()=>{
  let resolve,opened=0;
  const f=fixture('text/plain',()=>new Promise(r=>resolve=r));f.root.find('Download').click();while(!resolve)await new Promise(r=>setImmediate(r));f.view.close();
  resolve({createWritable(){opened++;throw Error('must not open');}});await new Promise(r=>setImmediate(r));assert.equal(opened,0);
});
// ORK-786: a note's name, type and size show at once; actions still verify.
function hinted(type='text/plain',{name='notes.txt',verifiedName='notes.txt',picker}={}){
  globalThis.document={createElement:tag=>new Element(tag)};
  const root=new Element('div'),calls=[];
  const client={status:async()=>{calls.push('status');return {file:{filename:verifiedName,media_type:type,plaintext_size:3}};},
    download:async(_m,sink)=>{calls.push('download');await sink.write(new Uint8Array([104,105,33]));await sink.close();}};
  const file={kind:'encrypted',id,name,media_type:type,size:3};
  const viewer=fakeViewer(),view=mountMessageFiles({conversation,files:[file],root},{client,picker,loadViewer:viewer.loadViewer,url:{createObjectURL:()=>'blob:x',revokeObjectURL(){}}});
  return {root,view,calls,viewer};
}
test('a hinted card shows name, size and type without a request, with Preview and Download',async()=>{
  const f=hinted();
  assert.deepEqual(f.calls,[],'nothing is fetched to draw the card');
  assert.equal(f.root.children[0].children[0].textContent,'notes.txt');
  assert.equal(f.root.children[0].children[1].textContent,'3 B · text/plain');
  assert.equal(f.root.children[0].attrs['data-verified'],'false');
  assert.ok(f.root.find('Download'));
  await f.root.find('Preview').click();
  const [source]=f.viewer.opened[0].sources,{blob}=await source.load(undefined,()=>{});
  assert.deepEqual(f.calls,['status','status','download'],'preview verifies metadata, then bytes against it');
  assert.equal(f.root.children[0].attrs['data-verified'],'true');assert.equal(await blob.text(),'hi!');
  f.view.close();
});
test('Download goes by the ID: a name that reads differently on the card is no obstacle',async()=>{
  let suggested=null,denied=false;const written=[];
  const picker=async options=>{suggested=options.suggestedName;if(denied)throw Object.assign(Error('gesture'),{name:'SecurityError'});return {createWritable:async()=>({write:async b=>written.push(...b),close:async()=>{},abort:async()=>{}})};};
  const finish=async f=>{f.root.find('Download').click();for(let i=0;i<50&&!/Download offered/.test(f.root.children[0].children[1].textContent);i++)await new Promise(r=>setImmediate(r));assert.match(f.root.children[0].children[1].textContent,/Download offered/);f.view.close();};
  await finish(hinted('text/plain',{name:'Report _draft_.pdf',verifiedName:'Report [draft].pdf',picker}));
  assert.equal(suggested,'Report _draft_.pdf');assert.deepEqual(written,[104,105,33]);
  await finish(hinted('text/plain',{name:null,verifiedName:'plan.txt',picker}));
  assert.equal(suggested,'plan.txt','a card without a name suggests the verified name');assert.equal(written.length,6);
  denied=true;await finish(hinted('text/plain',{name:null,verifiedName:'plan.txt',picker}));
  assert.equal(written.length,6,'without the picker the file is saved through memory');
});
test('a hinted Download with a matching name verifies and writes',async()=>{
  const written=[];
  const picker=()=>Promise.resolve({createWritable:async()=>({write:async b=>written.push(...b),close:async()=>{},abort:async()=>{}})});
  const f=hinted('text/plain',{picker});
  f.root.find('Download').click();
  for(let i=0;i<50&&!/Download offered/.test(f.root.children[0].children[1].textContent);i++)await new Promise(r=>setImmediate(r));
  assert.deepEqual(written,[104,105,33]);
  assert.match(f.root.children[0].children[1].textContent,/File verified\. Download offered\./);
  f.view.close();
});
test('a Files panel card names who sent the file; a message card does not (ORK-809)',()=>{
  globalThis.document={createElement:tag=>new Element(tag)};
  const client={status:async()=>metadata('text/plain')};
  const root=new Element('div');
  const view=mountMessageFiles({conversation,files:[{kind:'encrypted',id,name:'plan.txt',media_type:'text/plain',size:3,from:'Assistant'},{kind:'encrypted',id:'00000000-0000-4000-8000-000000000003',name:'notes.txt',media_type:'text/plain',size:4}],root},{client});
  const [first,second]=root.children;
  assert.deepEqual(first.children.slice(0,2).map(n=>[n.className??null,n.textContent]),[['message-file-from','Assistant'],[null,'plan.txt']]);
  assert.equal(second.children.some(n=>n.className==='message-file-from'),false);
  view.close();
});
