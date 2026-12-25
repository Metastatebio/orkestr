import {blobParts} from './blob_parts.mjs';

/** A source for openViewer from a file this site serves. `head` is set for a file too
 * large to be served whole: it answers with the beginning of a text. */
export const addressed=({name,size,url,head},{expired=()=>{}}={})=>({name,type:'',size,load:async(signal,progress)=>{
  const response=await fetch(head??url,{signal,cache:'no-store'});
  if(response.status===401){expired();throw Error('your session has ended.');}
  if(!response.ok)throw Error((await response.json().catch(()=>({}))).message??`the server answered with ${response.status}.`);
  if(head){
    const {preview}=await response.json();
    if(preview?.kind!=='text')throw Error('it is too large to be opened or downloaded here.');
    return {name,type:'',size,blob:new Blob([preview.text]),part:'This file is too large to be opened or downloaded here. This is only its beginning.'};
  }
  const parts=blobParts(),reader=response.body.getReader();
  for(let piece;!(piece=await reader.read()).done;){parts.push(piece.value);progress(parts.size,size??parts.size);}
  return {name,type:'',blob:parts.blob()};
}});
