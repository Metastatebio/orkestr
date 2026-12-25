// Writes the viewer into a UI bundle: file_preview.js, its on-demand parts, the
// PDF.js worker and the licences. Everything comes from the locked npm packages.
import {build} from 'esbuild';
import {readdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {dirname,join,resolve} from 'node:path';
import {fileURLToPath} from 'node:url';

const here=dirname(fileURLToPath(import.meta.url)),require=createRequire(import.meta.url);
const packageRoot=name=>resolve(require.resolve(`${name}/package.json`),'..');
const WASM=['jbig2.wasm','openjpeg.wasm'];
// Core serves a fixed list of file types, so fonts and character maps travel as script.
const pdfData={name:'pdf-data',setup(builder){
  builder.onResolve({filter:/^pdf-data:/},({path})=>({path:path.slice(9),namespace:'pdf-data'}));
  builder.onLoad({filter:/.*/,namespace:'pdf-data'},async({path})=>{
    const directory=join(packageRoot('pdfjs-dist'),path),names=(await readdir(directory)).filter(name=>path==='wasm'?WASM.includes(name):!name.startsWith('LICENSE')).sort();
    const files=await Promise.all(names.map(async name=>[name,(await readFile(join(directory,name))).toString('base64')]));
    return {contents:JSON.stringify(Object.fromEntries(files)),loader:'json'};
  });
}};
async function licences(){
  const pdf=packageRoot('pdfjs-dist'),listed=[['PDF.js',pdf,['LICENSE','cmaps/LICENSE','standard_fonts/LICENSE_FOXIT','standard_fonts/LICENSE_LIBERATION','wasm/LICENSE_JBIG2','wasm/LICENSE_PDFJS_JBIG2','wasm/LICENSE_OPENJPEG','wasm/LICENSE_PDFJS_OPENJPEG']],['Marked',packageRoot('marked'),['LICENSE']]];
  const escape=text=>text.replaceAll('&','&amp;').replaceAll('<','&lt;'),parts=[];
  for(const [name,root,files]of listed){
    const {version}=JSON.parse(await readFile(join(root,'package.json')));
    for(const file of files)parts.push(`<h2>${name} ${version}: ${file}</h2><pre>${escape(await readFile(join(root,file),'utf8'))}</pre>`);
  }
  return `<!doctype html><html lang="en"><meta charset="utf-8"><title>File viewer licences</title><h1>Software in the file viewer</h1>${parts.join('\n')}</html>\n`;
}
export async function bundleViewer(directory){
  const common={outdir:directory,bundle:true,format:'esm',platform:'browser',target:'es2022',minify:true,loader:{'.css':'text'},logLevel:'warning'};
  await build({...common,entryPoints:{file_preview:join(here,'viewer.mjs')},splitting:true,chunkNames:'file_preview_[name]_[hash]',plugins:[pdfData]});
  await build({...common,entryPoints:{file_preview_pdf_worker:join(packageRoot('pdfjs-dist'),'legacy/build/pdf.worker.mjs')}});
  await writeFile(join(directory,'file_preview_licenses.html'),await licences(),{flag:'wx'});
}
if(process.argv[1]&&fileURLToPath(import.meta.url)===resolve(process.argv[1]))await bundleViewer(resolve(process.argv[2]));
