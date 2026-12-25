import {blobParts} from './blob_parts.mjs';

/** A source for openViewer from a file this site serves. Whether it is too large
 * to be served whole is the server's answer, not the listed size, which may be old; `head`
 * then gives the beginning of a text. */
export const addressed=({name,size,url,head},{expired=()=>{}}={})=>({name,type:'',size,limited:true,load:async(signal,progress)=>{
  const get=address=>fetch(address,{signal,cache:'no-store'});let response=await get(url);
  const part=response.status===413;if(part)response=await get(head);
  if(response.status===401){expired();throw Error('your session has ended.');}
  if(!response.ok)throw Error((await response.json().catch(()=>({}))).message??`the server answered with ${response.status}.`);
  if(part){
    const {preview,size:now}=await response.json();
    if(preview?.kind!=='text')throw Error('it is too large to be opened or downloaded here.');
    return {name,type:'',size:now??size,blob:new Blob([preview.text]),part:'This file is too large to be opened or downloaded here. This is only its beginning.'};
  }
  const parts=blobParts(),reader=response.body.getReader();
  for(let piece;!(piece=await reader.read()).done;){parts.push(piece.value);progress(parts.size,size??parts.size);}
  return {name,type:'',blob:parts.blob()};
}});
