// The PDF.js worker with its data files packed in: PDF.js asks for them by address,
// and here every such request is answered from the bundle, never from the network.
import 'pdfjs-dist/legacy/build/pdf.worker.mjs';
import colors from 'pdf-data:colors';

const packs={cmaps:()=>import('pdf-data:cmaps'),fonts:()=>import('pdf-data:fonts'),decoders:()=>import('pdf-data:decoders')};
const bytes=text=>Uint8Array.from(atob(text),c=>c.charCodeAt(0)),parts=url=>String(url).split('/').slice(-2);
self.fetch=async url=>{
  const [pack,name]=parts(url),files=(await packs[pack]()).default;
  if(!Object.hasOwn(files,name))throw Error(`No packaged ${name}`);
  return {ok:true,bytes:async()=>bytes(files[name])};
};
// Colour profiles are read synchronously while a page is parsed.
self.XMLHttpRequest=class{open(_,url){[,this.name]=parts(url);}send(){this.response=bytes(colors[this.name]).buffer;}};
// PDF.js only warns when it leaves out a picture over the size limit; the reader should know.
console.warn=text=>{if(String(text).includes('exceeded maximum allowed size'))self.postMessage({pictureLeftOut:true});};
