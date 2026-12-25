/** Parses in a worker, because some files make a parser slow: closing the file ends it at once. */
export function compute(kind,input,signal,limit=10000){
  return new Promise((resolve,reject)=>{
    signal.throwIfAborted();
    const worker=new Worker(new URL('./file_preview_worker.js',import.meta.url).href,{type:'module'});
    const end=(done,value)=>{clearTimeout(timer);worker.terminate();done(value);};
    const timer=setTimeout(()=>end(reject,Error('parsing took too long')),limit);
    signal.addEventListener('abort',()=>end(reject,signal.reason),{once:true});
    worker.onerror=event=>{event.preventDefault();end(reject,Error(event.message||'the parser could not be loaded'));};
    worker.onmessage=({data})=>data.error===undefined?end(resolve,data.value):end(reject,Error(data.error));
    worker.postMessage({kind,input});
  });
}
