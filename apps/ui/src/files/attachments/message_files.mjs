import {createAttachmentClient} from './client.mjs';
import {ageOpenSealed,ageDecodePayload} from './age.mjs';
import {encryptedUploadClient} from './encrypted_upload.mjs';
import {downloadType,MEMORY_DOWNLOAD_LIMIT} from './preview_policy.mjs';
import {blobParts} from '../../../assets/preview/blob_parts.mjs';

const humanSize=bytes=>bytes<1000?`${bytes} B`:bytes<1e6?`${Math.ceil(bytes/1000)} KB`:`${(bytes/1e6).toFixed(1)} MB`;
// The viewer is a separate file of the same bundle, fetched on the first preview.
const viewerModule=()=>import(new URL('./file_preview.js',import.meta.url).href);

// IDs are hints from message text, never authority. Metadata and bytes must pass
// the conversation-scoped client and its ciphertext/plaintext integrity checks.
export function mountMessageFiles({conversation,files,root},{client=encryptedUploadClient({conversation,readOnly:true}),picker=globalThis.showSaveFilePicker?.bind(globalThis),url=URL,loadViewer=viewerModule}={}){
  let live=true;const controllers=new Set(),urls=new Set();
  const legacy=createAttachmentClient({conversation,readOnly:true,current:()=>live,open:async ciphertext=>ageDecodePayload(await ageOpenSealed(ciphertext))});
  let legacyReady=null;
  const active=()=>{if(!live)throw Error('File view closed');};
  const revoke=value=>{if(value){url.revokeObjectURL(value);urls.delete(value);}};
  const blobUrl=(parts,type)=>{active();const value=url.createObjectURL(new Blob(parts,{type}));urls.add(value);return value;};
  // Every card is a source for the viewer, so it can step through one answer's files.
  const sources=[];let viewer=null;
  for(const file of files){
    let pinned=null;
    const load=async signal=>{
      if(file.kind==='encrypted')return client.status(file.id,{signal});
      if(file.kind!=='manifest')throw Error('Unsupported attachment reference.');
      legacyReady??=legacy.list().catch(error=>{legacyReady=null;throw error;});await legacyReady;active();
      pinned=await legacy.open(file.id);active();
      const reference=pinned.references.find(r=>r.reference_id===file.reference);
      if(!reference||reference.state!=='available')throw Error('File is unavailable or removed.');
      return {file:{filename:reference.filename,media_type:reference.media_type,plaintext_size:reference.byte_length}};
    };
    const download=async(metadata,sink,options)=>{
      const latest=await load(options.signal);active();if(JSON.stringify(latest.file)!==JSON.stringify(metadata.file))throw Error('Attachment metadata changed. Reopen its details.');
      if(file.kind==='encrypted')return client.download(metadata,sink,options);
      try{const verified=await legacy.download(pinned,file.reference);active();await sink.write(verified.bytes);active();await sink.close();}
      catch(error){await sink.abort?.(error);throw error;}
    };
    // The note's name, type and size are display hints only (ORK-786): the
    // card shows them at once, without a request, and every Preview or
    // Download still loads and verifies the conversation-scoped metadata.
    const hint=typeof file.name==='string'&&file.name&&typeof file.media_type==='string'&&Number.isSafeInteger(file.size)&&file.size>=0
      ?{filename:file.name,media_type:file.media_type,plaintext_size:file.size}:null;
    const card=document.createElement('section');card.className='message-file-card';card.setAttribute('data-verified','false');
    const named=typeof file.name==='string'&&file.name?file.name:null;
    // Files panel (ORK-809): who sent the file, as a plain label.
    if(typeof file.from==='string'&&file.from){const from=document.createElement('span');from.className='message-file-from';from.textContent=file.from.slice(0,80);card.append(from);}
    const title=document.createElement('strong');title.textContent=named??'Attached file';card.append(title);
    const status=document.createElement('p');status.setAttribute('role','status');card.append(status);
    if(hint)status.textContent=`${humanSize(hint.plaintext_size)} \u00b7 ${hint.media_type}`;
    if(named)card.setAttribute('aria-label',`Attached file ${named}`);
    root.append(card);
    const button=(label,run)=>{const b=document.createElement('button');b.type='button';b.textContent=label;b.onclick=run;card.append(b);return b;};
    let working=false,verified=null;
    async function task(fn){
      if(working||!live)return;working=true;card.setAttribute('aria-busy','true');const abort=new AbortController();controllers.add(abort);
      try{await fn(abort.signal);}
      catch(error){if(live)status.textContent=error.name==='AbortError'?'File action cancelled.':error.message;}
      finally{working=false;card.setAttribute('aria-busy','false');controllers.delete(abort);}
    }
    const verify=async signal=>{
      const metadata=await load(signal);active();
      title.textContent=metadata.file.filename;status.textContent=`${metadata.file.plaintext_size.toLocaleString()} bytes · ${metadata.file.media_type}`;
      card.setAttribute('data-verified','true');verified=metadata;return metadata;
    };
    const describe=async signal=>{const {file:found}=verified??await verify(signal);return {name:found.filename,type:found.media_type,size:found.plaintext_size};};
    const position=sources.push({name:named??'',type:file.media_type??'',size:hint?.plaintext_size,describe,load:async(signal,progress)=>{
      const {name,type,size}=await describe(signal),parts=blobParts();
      await download(verified,{write:async bytes=>{active();parts.push(bytes);progress(parts.size,size);},close:async()=>{active();},abort:async()=>{parts.clear();}},{signal});active();
      return {name,type,blob:parts.blob()};
    }})-1;
    button('Preview',()=>task(async signal=>{
      status.textContent='Opening…';
      const {openViewer}=await loadViewer().catch(()=>{throw Error('The file viewer could not be loaded. Reload the page and try again.');});
      signal.throwIfAborted();active();
      status.textContent=hint?`${humanSize(hint.plaintext_size)} \u00b7 ${hint.media_type}`:'';
      viewer?.close();viewer=openViewer(sources,position);
    }));
    // The picker opens during the click, before anything is fetched. Its name is only a
    // suggestion; which file is saved is decided by the ID. A card without a name asks for
    // the verified one first, and saves through memory if the browser then wants a new click.
    const save=known=>{
      if(working||!live)return;
      let handle=picker&&known?picker({suggestedName:known}):null;
      handle?.catch?.(()=>{});
      void task(async signal=>{
        status.textContent='Verifying file…';
        const metadata=verified??await verify(signal);
        if(picker&&!known)handle=await Promise.resolve().then(()=>picker({suggestedName:metadata.file.filename})).catch(error=>{if(error.name==='AbortError')throw error;return null;});
        if(handle){let sink,written=0;try{const selected=await handle;active();sink=await selected.createWritable();active();await download(metadata,{write:async bytes=>{active();await sink.write(bytes);active();written+=bytes.length;status.textContent=`Verified ${written.toLocaleString()} of ${metadata.file.plaintext_size.toLocaleString()} bytes…`;},close:async()=>{active();await sink.close();},abort:async error=>sink.abort(error)},{signal});}catch(error){await sink?.abort?.(error).catch(()=>{});throw error;}}
        else{
          if(metadata.file.plaintext_size>MEMORY_DOWNLOAD_LIMIT)throw Error('Large downloads require a browser supporting Save File Picker. No file was buffered.');
          const parts=blobParts();await download(metadata,{write:async bytes=>{active();parts.push(bytes);status.textContent=`Verifying ${parts.size.toLocaleString()} bytes…`;},close:async()=>{active();},abort:async()=>{parts.clear();}},{signal});active();
          const value=blobUrl([parts.blob()],downloadType(metadata.file.media_type)),a=document.createElement('a');a.href=value;a.download=metadata.file.filename;a.click();setTimeout(()=>revoke(value),1000);
        }
        active();status.textContent='File verified. Download offered.';
      });
    };
    button('Download',()=>save(verified?.file.filename??named));
  }
  return {close(){live=false;viewer?.close();legacy.close();for(const controller of controllers)controller.abort();controllers.clear();for(const value of urls)url.revokeObjectURL(value);urls.clear();root.replaceChildren();}};
}
