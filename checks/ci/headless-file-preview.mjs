// The file viewer of the built bundle in Chromium at phone and desktop size, with
// synthetic files, under the release proxy's content policy and without any. No file
// may run a script or make the browser ask another server for anything.
import assert from 'node:assert/strict';
import {createServer} from 'node:http';
import {mkdir,readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';
import {CSP} from './headless-ui-release-fixture.mjs';
import {office,pdf,png,zip} from './headless-file-preview-files.mjs';

// FOREIGN is replaced by the address of a second local server that counts requests.
const HOSTILE='<img src=x onerror="window.top.hacked=1"><script>window.top.hacked=1;window.hacked=1</script><a href="FOREIGN/link">leave</a><img src="FOREIGN/pixel.png"><meta http-equiv="refresh" content="0;url=FOREIGN/refresh"><style>@import "FOREIGN/import.css";p{background:url(FOREIGN/background.png)}</style><svg><a xlink:href="FOREIGN/drawing"><set attributeName="href" to="FOREIGN/set"/><text y="20">drawn link</text></a></svg><p><template shadowrootmode="open"><a href="FOREIGN/shadow">hidden link</a></template></p>';
const rows=Array.from({length:120000},(_,i)=>`${i+1},"Customer ${i+1}, Ltd",${(i*37.5%9000).toFixed(2)},2026-${String(1+i%12).padStart(2,'0')}-15,"Note ${i}: a longer remark that does not fit into the width of a phone"`);
export function files(){
  const document=pdf(120),picture=png(1600,1000),markdown=`# Release notes\n\nA **bold** word, \`code\`, a [link](FOREIGN/link) and a [bad one](javascript:hacked=1).\n\n- first\n- second\n  - nested\n- [x] done\n- [ ] open\n\n| Name | Amount |\n|---|---:|\n| Alpha | 12 |\n| Beta &amp; Co | 340 |\n\n\`\`\`js\nconst answer = 42;\n\`\`\`\n\n> A quote.\n\n![remote](FOREIGN/a.png)\n\n${HOSTILE}\n`;
  const code=Array.from({length:3000},(_,i)=>`2026-12-25T08:${String(i%60).padStart(2,'0')}:00Z ${i%50===7?'ERROR request failed':'INFO  request served'} id=${i} path=/api/v2/conversations/00000000-0000-4000-8000-000000000001/attachments duration=${i%90}ms`).join('\n');
  const inner=zip([{name:'inner/readme.md',data:markdown},{name:'inner/data.csv',data:'a;b\n1,5;2\n'}]);
  const archive=zip([{name:'report/Quarterly report.pdf',data:document},{name:'report/photos/view.png',data:picture,store:true},{name:'report/customers.csv',data:['Id,Name,Total,Date,Note',...rows.slice(0,400)].join('\n')},{name:'nested.zip',data:inner},{name:'logs/server.log',data:code},{name:'bomb.txt',data:Buffer.alloc(30e6),declare:5000},...Array.from({length:14},(_,i)=>({name:`assets/icon-${i+1}.txt`,data:`icon ${i+1}`}))]);
  const {docx,xlsx,pptx,entities,long}=office();
  return [
    {name:'Quarterly report.pdf',type:'application/pdf',data:document},
    {name:'Report package.zip',type:'application/zip',data:archive},
    {name:'view.png',type:'image/png',data:picture},
    {name:'notes.md',type:'text/markdown',data:markdown},
    {name:'customers.csv',type:'text/csv',data:['Id,Name,Total,Date,Note',...rows].join('\n')},
    {name:'server.log',type:'application/octet-stream',data:code},
    {name:'config.json',type:'application/json',data:JSON.stringify({name:'demo',values:Array.from({length:40},(_,i)=>({id:i,on:i%2===0}))})},
    {name:'page.html',type:'text/html',data:`<!doctype html><style>h1{color:teal}</style><h1>Inert page</h1><p>Text of the page.</p>${HOSTILE}`},
    {name:'drawing.svg',type:'image/svg+xml',data:'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100"><script>window.top.hacked=1</script><rect width="200" height="100" fill="teal"/><circle cx="100" cy="50" r="40" fill="gold"/></svg>'},
    {name:'photo.heic',type:'image/heic',data:Buffer.concat([Buffer.from([0,0,0,24]),Buffer.from('ftypheic'),Buffer.alloc(200)])},
    {name:'tone.wav',type:'audio/x-wav',data:wav()},
    {name:'firmware.bin',type:'application/octet-stream',data:Buffer.from(Array.from({length:4000},(_,i)=>(i*7)%256))},
    {name:'huge.bin',type:'application/octet-stream',data:'small stand-in',size:900e6},
    {name:'large picture.pdf',type:'application/pdf',data:pdf(1,{huge:true})},
    {name:'report.docx',type:'application/octet-stream',data:docx},
    {name:'sales.xlsx',type:'application/octet-stream',data:xlsx},
    {name:'review.pptx',type:'application/octet-stream',data:pptx},
    {name:'long table.docx',type:'application/octet-stream',data:long},
    {name:'entities.docx',type:'application/octet-stream',data:entities},
    {name:'old.doc',type:'application/msword',data:Buffer.from([0xd0,0xcf,0x11,0xe0,0,0])},
    {name:'empty.txt',type:'text/plain',data:''},
  ].map(file=>({...file,data:Buffer.from(file.data)}));
}
function wav(){
  const samples=8000*3,out=Buffer.alloc(44+samples,128);out.write('RIFF');out.writeUInt32LE(36+samples,4);out.write('WAVEfmt ',8);out.writeUInt32LE(16,16);
  out.writeUInt16LE(1,20);out.writeUInt16LE(1,22);out.writeUInt32LE(8000,24);out.writeUInt32LE(8000,28);out.writeUInt16LE(1,32);out.writeUInt16LE(8,34);out.write('data',36);out.writeUInt32LE(samples,40);
  for(let i=0;i<samples;i++)out[44+i]=128+60*Math.sin(i/3);return out;
}
export async function serve(bundle,list,policy=CSP){
  const foreign=[],elsewhere=createServer((req,res)=>{foreign.push(req.url);res.writeHead(404).end();});
  await new Promise(resolve=>elsewhere.listen(0,'127.0.0.1',resolve));
  const address=`http://127.0.0.1:${elsewhere.address().port}`,own=data=>data.length<1e5&&data.includes('FOREIGN')?data.toString().replaceAll('FOREIGN',address):data;
  const style=await readFile(new URL('../../apps/ui/src/style/style.css',import.meta.url),'utf8'),requests=[];
  const page=`<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover"><title>Viewer</title><link rel="icon" href="data:,"><style>${style}</style><body><p>Chat behind the viewer</p><script type="module">
    import {openViewer} from '/file_preview.js';
    window.workers=0;const Native=Worker;window.Worker=class extends Native{constructor(...args){super(...args);window.workers++;}terminate(){if(!this.ended)window.workers--;this.ended=true;super.terminate();}};
    const names=${JSON.stringify(list.map(({name,type,data,size})=>({name,type,size:size??data.length})))};
    const sources=names.map((file,i)=>({...file,describe:async()=>file,load:async()=>({...file,blob:await(await fetch('/file/'+i)).blob().then(blob=>new Blob([blob]))})}));
    window.show=name=>{window.viewer?.close();window.viewer=openViewer(sources,names.findIndex(file=>file.name===name));};window.ready=true;</script>`;
  const server=createServer(async(req,res)=>{
    const path=new URL(req.url,'http://x').pathname;requests.push(path);
    const send=(type,data)=>res.writeHead(200,{'content-type':type,'x-content-type-options':'nosniff',...(policy?{'content-security-policy':policy}:{})}).end(data);
    if(path==='/')return send('text/html; charset=utf-8',page);
    const file=/^\/file\/(\d+)$/.exec(path);if(file)return send('application/octet-stream',own(list[file[1]].data));
    if(/^\/file_preview[\w]*\.js$/.test(path))return send('text/javascript; charset=utf-8',await readFile(join(bundle,path)));
    res.writeHead(404).end();
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const close=()=>Promise.all([server,elsewhere].map(each=>{each.closeAllConnections();return new Promise(resolve=>each.close(resolve));}));
  return {close,foreign,requests,origin:`http://127.0.0.1:${server.address().port}`};
}

/** Every scenario on one page; `page` is Puppeteer's or Playwright's. */
export async function scenarios({page,label,screenshot,wait,phone}){
  const $=(selector,run,...args)=>page.evaluate(({selector,body,args})=>{const node=document.querySelector(selector);if(!node)throw Error(`missing ${selector}`);return new Function('n','args',`return (${body})(n,...args)`)(node,args);},{selector,body:run.toString(),args});
  const top='.fp-stage:not(.fp-under)',shown=text=>wait(({top,text})=>document.querySelector(top)?.textContent.includes(text),{top,text});
  const show=name=>page.evaluate(name=>window.show(name),name);
  const press=(label,scope='.fp-viewer')=>page.evaluate(({label,scope})=>{const node=[...document.querySelectorAll(`${scope} button`)].find(b=>(b.ariaLabel||b.textContent)===label&&b.offsetParent);if(!node)throw Error(`no button ${label}`);node.click();},{label,scope});
  const canvases=()=>page.evaluate(()=>[...document.querySelectorAll('.fp-pdf-page')].flatMap((box,i)=>box.querySelector('canvas')?[i+1]:[]));
  const drawn=n=>wait(n=>{const canvas=document.querySelectorAll('.fp-pdf-page')[n-1]?.querySelector('canvas');if(!canvas)return false;const data=canvas.getContext('2d').getImageData(0,0,canvas.width,Math.min(400,canvas.height)).data;let dark=0;for(let i=0;i<data.length;i+=4)if(data[i]<90)dark++;return dark>50;},n);

  await show('Quarterly report.pdf');await drawn(1);await screenshot(`${label}-pdf`);
  assert.equal(await $('.fp-tools .fp-count',n=>n.textContent),'/ 120');
  assert.ok((await canvases()).length<=4,'only pages near the screen are drawn');
  await $('.fp-page-number',n=>{n.value='87';n.dispatchEvent(new Event('change'));});
  await drawn(87);assert.equal(await $('.fp-page-number',n=>n.value),'87');
  await wait(()=>[...document.querySelectorAll('.fp-pdf-page canvas')].length<=5);
  assert.ok(!(await canvases()).includes(1),'pages left behind are released');
  const width=await $('.fp-pdf',n=>n.clientWidth);
  await press('Zoom in');assert.ok(await $('.fp-pdf',n=>n.clientWidth)>width*1.3);
  assert.equal(await $('.fp-page-number',n=>n.value),'87','zoom keeps the place');
  await wait(()=>{const box=document.querySelectorAll('.fp-pdf-page')[86],canvas=box.querySelector('canvas');return canvas&&canvas.width>=box.clientWidth*Math.min(devicePixelRatio,1)*.99;});
  await screenshot(`${label}-pdf-zoomed`);

  await press('Next file');await shown('Quarterly report.pdf');await screenshot(`${label}-zip`);
  assert.match(await $('.fp-tools .fp-count',n=>n.textContent),/^20 files/);
  const entry=async name=>{await page.evaluate(({top,name})=>[...document.querySelectorAll(`${top} .fp-entry`)].find(b=>b.querySelector('strong').textContent===name).click(),{top,name});};
  await entry('Quarterly report.pdf');await drawn(1);await press('Back to the ZIP file');
  await entry('nested.zip');await shown('readme.md');await entry('readme.md');await shown('Release notes');await screenshot(`${label}-zip-nested`);
  await press('Back to the ZIP file');await press('Back to the ZIP file');
  await entry('bomb.txt');await shown('unpacks to more than the ZIP file declares');await press('Back to the ZIP file');

  await show('view.png');await wait(()=>document.querySelector('.fp-image')?.naturalWidth===1600);
  const fit=await $('.fp-image',n=>n.clientWidth);await press('Zoom in');assert.ok(await $('.fp-image',n=>n.clientWidth)>fit*1.3);await press('Zoom out');await screenshot(`${label}-image`);

  await show('notes.md');await shown('Release notes');await screenshot(`${label}-markdown`);
  assert.equal(await $('.fp-markdown',n=>n.querySelectorAll('img,script,a[href^=javascript]').length),0);
  assert.match(await $('.fp-markdown table',n=>n.textContent),/Beta & Co/);
  await press('Source');await shown('**bold**');

  await show('customers.csv');await shown('Customer 3, Ltd');
  assert.match(await $('.fp-tools .fp-count',n=>n.textContent),/120,000 rows/);
  await $('.fp-table',n=>{n.scrollTop=n.scrollHeight;});await shown('Customer 120000, Ltd');
  assert.ok(await $('.fp-table',n=>n.querySelectorAll('.fp-row').length)<900,'only rows near the screen exist');
  await $('.fp-table',n=>{n.scrollTop=0;});await shown('Customer 3, Ltd');
  await page.evaluate(()=>[...document.querySelectorAll('.fp-cell')].find(n=>n.textContent.startsWith('Note 2')).click());
  assert.match(await $('.fp-detail',n=>n.textContent),/width of a phone/);await screenshot(`${label}-table`);

  await show('server.log');await shown('request served');
  await $('.fp-tools input',n=>{n.value='error REQUEST';n.dispatchEvent(new Event('input'));});
  await wait(()=>/^1 \/ 60/.test(document.querySelector('.fp-tools .fp-count').textContent));
  for(let i=0;i<30;i++)await press('Next match');
  assert.ok(await page.evaluate(()=>{const mark=document.querySelector('.fp-current').getBoundingClientRect(),view=document.querySelector('.fp-text').getBoundingClientRect();return mark.top>view.top&&mark.bottom<view.bottom;}),'the match is on the screen');
  await screenshot(`${label}-text`);
  await press('Wrap');if(phone)assert.equal(await $('.fp-text',n=>n.scrollWidth>n.clientWidth),true);

  await show('config.json');await shown('"values": [');
  await show('page.html');await wait(()=>document.querySelector('.fp-frame'));
  assert.equal(await $('.fp-frame',n=>n.getAttribute('sandbox')),'');
  assert.equal(await $('.fp-frame',n=>/<script|http-equiv="refresh"|href|<template/i.test(n.srcdoc)),false);await new Promise(r=>setTimeout(r,400));await screenshot(`${label}-html`);
  await show('drawing.svg');await wait(()=>document.querySelector('.fp-image')?.naturalWidth>0);assert.match(await $('.fp-image',n=>n.src),/^data:/);await screenshot(`${label}-svg`);
  await show('photo.heic');await wait(()=>/HEIC|damaged/.test(document.querySelector('.fp-message')?.textContent??''));
  await show('tone.wav');await wait(()=>document.querySelector('audio')?.duration>2.9);
  await $('audio',n=>{n.currentTime=2;});await wait(()=>document.querySelector('audio').currentTime===2);await screenshot(`${label}-audio`);
  await show('firmware.bin');await shown('binary file');await screenshot(`${label}-binary`);
  await show('huge.bin');await shown('900.0 MB');await press('Show anyway');await shown('small stand-in');
  await show('large picture.pdf');await shown('Very large pictures in this PDF are left out');await drawn(1);
  // Printing colours go through the packed colour profile; without it this red is 255.
  assert.ok(await $('.fp-pdf-page canvas',n=>n.getContext('2d').getImageData(n.width*.75,n.height*.26,1,1).data[0])<245);
  await show('report.docx');await shown('Project report');await wait(()=>document.querySelector('.fp-word img')?.naturalWidth===400);await screenshot(`${label}-word`);
  const word=await $('.fp-word',n=>n.textContent);
  for(const part of ['A <b>plain</b> word, a bold one','1. First step','1.a) Detail','2. Second step','1. Anew','Cell A','The endnote','www.bank.example (other.example)'])assert.ok(word.includes(part),part);
  assert.ok(!word.includes('deleted text'));assert.deepEqual(await $('.fp-word',n=>[n.querySelectorAll('a').length,n.querySelectorAll('img').length,n.querySelector('h1').textContent,n.querySelector('[dir=rtl]').textContent]),[1,1,'Project report','\u05e9\u05dc\u05d5\u05dd1']);
  assert.deepEqual(await $('.fp-word a',n=>[n.href,n.title,n.target,n.rel]),['https://other.example/login','https://other.example/login','_blank','noopener noreferrer']);
  await show('sales.xlsx');await shown('Tea & coffee');await screenshot(`${label}-sheet`);
  assert.match(await $('.fp-table',n=>n.textContent),/1ProductPriceDate2Tea & coffee€ 1,234.502026-12-25/);assert.match(await $('.fp-tools .fp-count',n=>n.textContent),/^5,001 rows . 3 columns/);
  await $('.fp-tools select',n=>{n.selectedIndex=1;n.dispatchEvent(new Event('change'));});await wait(()=>/42$/.test(document.querySelector('.fp-table')?.textContent??''));
  const sheet=n=>$('.fp-tools select',(node,n)=>{node.selectedIndex=n;node.dispatchEvent(new Event('change'));},n);
  await sheet(3);await shown('of 702 columns');await sheet(2);await shown('This sheet cannot be shown');await sheet(0);await shown('Tea & coffee');
  assert.equal(await $('.fp-stage:not(.fp-under)',n=>/cannot be shown|702 columns/.test(n.textContent)),false,'nothing of another sheet is left');
  await show('review.pptx');await shown('Results');await wait(()=>document.querySelector('.fp-slide img')?.naturalWidth===400);await screenshot(`${label}-slides`);
  assert.match(await $('.fp-deck',n=>n.textContent),/^Slide 1 \(hidden\)Yearly reviewHeadxySlide 2ResultsRevenue upCosts down/);assert.equal(await $('.fp-deck td',n=>n.colSpan),2);
  // The page keeps answering while a long table is built, and the table is complete.
  await page.evaluate(()=>{window.longest=window.ticks=0;let last=performance.now();const tick=()=>{const now=performance.now();window.longest=Math.max(window.longest,now-last);last=now;window.ticks++;window.ticking=setTimeout(tick);};tick();});
  await show('long table.docx');await wait(()=>document.querySelectorAll('.fp-word td').length===40000);
  const [longest,ticks]=await page.evaluate(()=>{clearTimeout(window.ticking);return [window.longest,window.ticks];});
  assert.ok(longest<1500&&ticks>10,`busy for ${Math.round(longest)} ms at most, ${ticks} pauses`);
  await show('long table.docx');await press('Close');await wait(()=>!document.querySelector('dialog'));
  await show('entities.docx');await shown('definitions that are not allowed');
  await show('old.doc');await shown('Older Word document');
  await show('empty.txt');await shown('This file is empty');
  assert.equal(await page.evaluate(()=>window.hacked),undefined,'no script from a file ran');
  await press('Close');const closed=async()=>{await wait(()=>!document.querySelector('dialog'));await new Promise(r=>setTimeout(r,300));};await closed();

  // Files passed quickly leave no controls behind, and nothing runs after Close.
  await show('Quarterly report.pdf');for(let i=0;i<3;i++)await press('Next file');
  await shown('Release notes');await new Promise(r=>setTimeout(r,1500));
  assert.deepEqual(await page.evaluate(()=>[...document.querySelectorAll('.fp-tools button')].map(b=>b.textContent)),['Source']);
  for(const delay of [0,30,150]){await show('Quarterly report.pdf');await new Promise(r=>setTimeout(r,delay));await press('Close');}
  await wait(()=>window.workers===0);await closed();

  // Back leaves the ZIP entry, then the viewer, and only then the page's own history.
  await page.evaluate(()=>{window.routed=0;addEventListener('popstate',()=>window.routed++);history.pushState(null,'','#chat');});
  await show('Report package.zip');await shown('nested.zip');await entry('nested.zip');await shown('readme.md');
  await page.evaluate(()=>history.back());await shown('nested.zip');
  await page.evaluate(()=>history.back());await closed();
  assert.deepEqual(await page.evaluate(()=>[location.hash,window.routed]),['#chat',0]);
  await show('Report package.zip');await shown('nested.zip');await entry('nested.zip');await shown('readme.md');await press('Close');await closed();
  await page.evaluate(()=>history.back());await wait(()=>window.routed===1&&location.hash==='');
  if(phone)assert.ok(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
}

if(process.argv[1]&&import.meta.url===pathToFileURL(process.argv[1]).href){
  assert.ok(process.env.UI_BUNDLE_DIR,'UI_BUNDLE_DIR is required');
  const {default:puppeteer}=await import('puppeteer');
  const browser=await puppeteer.launch({headless:true,args:['--no-sandbox']}),list=files();
  try{
    for(const [label,viewport,policy]of [['phone',{width:393,height:852,deviceScaleFactor:3,isMobile:true,hasTouch:true},null],['desktop',{width:1440,height:900},CSP]]){
      const {close,foreign,requests,origin}=await serve(process.env.UI_BUNDLE_DIR,list,policy),page=await browser.newPage(),errors=[];await page.setViewport(viewport);
      page.on('pageerror',error=>errors.push(error.message));
      page.on('console',message=>{if(['error','warn'].includes(message.type()))errors.push(message.text());});
      await page.goto(origin);await page.waitForFunction(()=>window.ready);
      assert.ok(!requests.some(path=>/pdf|cmaps|markdown/.test(path)),'a view is loaded when a file needs it');
      const screenshot=async name=>{if(!process.env.SCREENSHOT_DIR)return;await mkdir(process.env.SCREENSHOT_DIR,{recursive:true});await page.screenshot({path:join(process.env.SCREENSHOT_DIR,`file-preview-${name}.png`)});};
      await scenarios({page,label,screenshot,wait:(run,arg)=>page.waitForFunction(run,{timeout:20000},arg),phone:Boolean(viewport.isMobile)});
      assert.deepEqual(foreign,[],'nothing is asked of another server');
      // The frame reports what it refused: the page's scripts, styles and pictures. Nothing else is expected.
      assert.deepEqual(errors.filter(text=>!/default-src 'none'|style-src 'unsafe-inline'|img-src data:|'allow-scripts' permission is not set|(import\.css|background\.png)'/.test(text)),[],'no browser or content policy error');
      await page.close();await close();console.log(`File viewer: ${label} passed`);
    }
    // A part that cannot be loaded: a failed download offers a retry, an update a reload.
    const {close,origin}=await serve(process.env.UI_BUNDLE_DIR,list),page=await browser.newPage(),builds=['a','b'].map(digit=>digit.repeat(64));
    let missing=true,published=builds[0];
    await page.setRequestInterception(true);page.on('request',request=>{
      const {pathname}=new URL(request.url());
      if(missing&&pathname.startsWith('/file_preview_view_'))request.respond({status:404});
      else if(pathname==='/'&&request.resourceType()==='fetch')request.respond({status:200,contentType:'text/html',headers:{'x-orkestr-ui-build':published},body:''});
      else request.continue();
    });
    const open=async name=>{await page.goto(origin);await page.waitForFunction(()=>window.ready);await page.evaluate(({name,build})=>{document.head.append(Object.assign(document.createElement('meta'),{name:'orkestr-ui-build',content:build}));window.show(name);},{name,build:builds[0]});};
    const message=text=>page.waitForFunction(text=>document.querySelector('.fp-message')?.textContent.includes(text),{timeout:20000},text);
    const press=label=>page.evaluate(label=>[...document.querySelectorAll('.fp-message button')].find(b=>b.textContent===label).click(),label);
    await open('Quarterly report.pdf');await message('This file cannot be shown');missing=false;await press('Try again');
    await page.waitForFunction(()=>document.querySelector('.fp-pdf-page canvas'),{timeout:20000});
    missing=true;published=builds[1];
    for(const name of ['Quarterly report.pdf','notes.md']){await open(name);await message('Orkestr was updated. Reload the page.');}
    await Promise.all([page.waitForNavigation(),press('Reload')]);
    await page.close();await close();console.log('File viewer: update passed');
  }finally{await browser.close();}
}
