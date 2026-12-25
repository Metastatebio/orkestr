// Reads the parts of a Word, Excel or PowerPoint file (a ZIP of XML). Only the parts
// asked for are unpacked. Macros, embedded objects and external references are never read.
import {readEntry,readZip} from './zip.mjs';

const PART_LIMIT=100*1024*1024,PAGE_LIMIT=20*1024*1024;
export const kids=(node,name)=>node?[...node.children].filter(child=>child.localName===name):[];
export const kid=(node,...path)=>path.reduce((at,name)=>at&&[...at.children].find(child=>child.localName===name),node)??null;
export const all=(node,name)=>node?[...node.getElementsByTagNameNS('*',name)]:[];
/** An attribute by its local name, whatever prefix the file uses. */
export const attribute=(node,name)=>node?[...node.attributes].find(item=>item.localName===name)?.value??null:null;

/** The relationship a node names; its own plain `id` means something else. */
export const linkId=node=>[...node.attributes].find(item=>item.localName==='id'&&item.prefix)?.value;

export async function openPackage(blob,signal){
  const {entries}=await readZip(blob),parts=new Map(entries.map(entry=>[entry.name.replace(/^\//,'').toLowerCase(),entry]));
  const resolve=(base,target)=>{const path=[];for(const step of (target.startsWith('/')?target:`${base.slice(0,base.lastIndexOf('/')+1)}${target}`).split('/'))if(step==='..')path.pop();else if(step&&step!=='.')path.push(step);return path.join('/');};
  const read=async(name,limit=PART_LIMIT)=>{
    const entry=parts.get(name.toLowerCase());if(!entry)return null;
    if(entry.size>limit)throw Error('a part of this document is too large to show here. Use Download.');
    return readEntry(blob,entry,{signal});
  };
  const text=async(name,limit)=>(await read(name,limit))?.text()??null;
  const xml=async(name,limit=PAGE_LIMIT)=>{
    const source=await text(name,limit);if(source===null)return null;
    if(/<!DOCTYPE/i.test(source))throw Error('the document contains definitions that are not allowed.');
    const document=new DOMParser().parseFromString(source,'application/xml');
    if(document.getElementsByTagName('parsererror').length)throw Error('the document is damaged.');
    return document.documentElement;
  };
  /** Relationship id -> {target, external} of one part. */
  const relations=async name=>{
    const cut=name.lastIndexOf('/')+1,root=await xml(`${name.slice(0,cut)}_rels/${name.slice(cut)}.rels`);
    return new Map(kids(root,'Relationship').map(item=>{const external=item.getAttribute('TargetMode')==='External',target=item.getAttribute('Target')??'';return [item.getAttribute('Id'),{external,target:external?target:resolve(name,target)}];}));
  };
  return {read,text,xml,relations};
}
