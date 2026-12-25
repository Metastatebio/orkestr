// Collects streamed bytes into a Blob. Full groups become Blobs at once, so the
// browser can keep a large file outside the page's JavaScript memory.
const GROUP=8*1024*1024;
export function blobParts(){
  const blobs=[];let parts=[],held=0,size=0;
  const flush=()=>{if(held)blobs.push(new Blob(parts));parts=[];held=0;};
  return {
    get size(){return size;},
    push(bytes){parts.push(bytes);held+=bytes.length;size+=bytes.length;if(held>=GROUP)flush();},
    clear(){blobs.length=0;parts=[];held=0;size=0;},
    blob(type=''){flush();return new Blob(blobs,{type});},
  };
}
