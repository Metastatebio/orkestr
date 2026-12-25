// Decides how a file is shown from its first bytes, then its name and declared
// type. A declared type alone never selects a viewer for active content.
const RASTER={png:'image/png',jpg:'image/jpeg',jpeg:'image/jpeg',gif:'image/gif',webp:'image/webp',bmp:'image/bmp',avif:'image/avif',heic:'image/heic',heif:'image/heif',ico:'image/x-icon',tif:'image/tiff',tiff:'image/tiff'};
const MEDIA={mp4:'video/mp4',m4v:'video/mp4',mov:'video/quicktime',webm:'video/webm',mkv:'video/x-matroska',ogv:'video/ogg',mp3:'audio/mpeg',m4a:'audio/mp4',aac:'audio/aac',wav:'audio/wav',ogg:'audio/ogg',oga:'audio/ogg',opus:'audio/ogg',flac:'audio/flac'};
// Read by the viewer; macro-enabled files are the same with the macros left aside.
const READABLE={docx:'docx',docm:'docx',xlsx:'xlsx',xlsm:'xlsx',pptx:'pptx',pptm:'pptx'};
const OFFICE={docx:'Word document',docm:'Word document',xlsx:'Excel workbook',xlsm:'Excel workbook',pptx:'PowerPoint presentation',pptm:'PowerPoint presentation',doc:'Older Word document',xls:'Older Excel workbook',ppt:'Older PowerPoint presentation',odt:'OpenDocument text',ods:'OpenDocument spreadsheet',odp:'OpenDocument presentation'};
const SOURCE={md:'markdown',markdown:'markdown',csv:'table',tsv:'table',json:'json',html:'html',htm:'html',svg:'svg'};
const BY_TYPE={'text/markdown':'markdown','text/csv':'table','text/tab-separated-values':'table','application/json':'json','text/html':'html','image/svg+xml':'svg'};

export const extension=name=>/\.([A-Za-z0-9]{1,10})$/.exec(name??'')?.[1].toLowerCase()??'';
const ascii=(head,from,to)=>String.fromCharCode(...head.subarray(from,to));

function brand(head){
  const name=ascii(head,8,12);
  if(/^(heic|heix|hevc|hevx|heim|heis|mif1|msf1)$/.test(name))return RASTER.heic;
  if(/^avi[fs]$/.test(name))return RASTER.avif;
  if(name==='M4A '||name==='M4B ')return MEDIA.m4a;
  return name==='qt  '?MEDIA.mov:MEDIA.mp4;
}
function magic(head){
  const start=ascii(head,0,16),hex=[...head.subarray(0,4)].map(b=>b.toString(16).padStart(2,'0')).join('');
  if(start.startsWith('%PDF-'))return ['pdf','application/pdf'];
  if(hex==='504b0304'||hex==='504b0506')return ['zip','application/zip'];
  if(hex==='89504e47')return ['image',RASTER.png];
  if(hex.startsWith('ffd8ff'))return ['image',RASTER.jpg];
  if(start.startsWith('GIF8'))return ['image',RASTER.gif];
  if(start.startsWith('RIFF')&&start.slice(8,12)==='WEBP')return ['image',RASTER.webp];
  if(start.startsWith('RIFF')&&start.slice(8,12)==='WAVE')return ['audio',MEDIA.wav];
  if(hex==='49492a00'||hex==='4d4d002a')return ['image',RASTER.tif];
  if(start.slice(4,8)==='ftyp'){const type=brand(head);return [type.split('/')[0],type];}
  if(hex==='1a45dfa3')return ['video',MEDIA.webm];
  if(start.startsWith('OggS'))return ['audio',MEDIA.ogg];
  if(start.startsWith('fLaC'))return ['audio',MEDIA.flac];
  if(start.startsWith('ID3'))return ['audio',MEDIA.mp3];
  // Some PDFs start with other bytes. Last, because a ZIP may begin with an unpacked PDF.
  return ascii(head,0,1024).includes('%PDF-')?['pdf','application/pdf']:null;
}
/** Bytes that read as text: a UTF-16 mark, or no NUL and few control characters. */
export function looksTextual(head){
  if(head.length>=2&&((head[0]===0xff&&head[1]===0xfe)||(head[0]===0xfe&&head[1]===0xff)))return true;
  let control=0;
  for(const byte of head){if(byte===0)return false;if(byte<32&&byte!==9&&byte!==10&&byte!==12&&byte!==13&&byte!==27)control++;}
  return control<=head.length/100;
}
/** {kind, type, label?}: kind is one of pdf zip image video audio markdown table json html svg text office binary. */
export function detect(head,name,declared=''){
  const ext=extension(name),found=magic(head);
  if(found){
    const [kind,type]=found;
    if(kind==='zip'&&OFFICE[ext])return {kind:'office',type:declared,label:OFFICE[ext],format:READABLE[ext]};
    if(kind==='audio'&&MEDIA[ext]?.startsWith('video/'))return {kind:'video',type:MEDIA[ext]};
    return {kind,type};
  }
  if(!looksTextual(head)){
    if(OFFICE[ext])return {kind:'office',type:declared,label:OFFICE[ext]};
    const known=RASTER[ext]??MEDIA[ext];
    return known?{kind:known.split('/')[0],type:known}:{kind:'binary',type:declared};
  }
  return {kind:SOURCE[ext]??BY_TYPE[declared]??'text',type:'text/plain'};
}

/** Pixel size read from an image header, before the browser decodes it; null when unknown. */
export function pixels(head,type){
  const view=new DataView(head.buffer,head.byteOffset,head.byteLength);
  try{
    if(type===RASTER.png)return [view.getUint32(16),view.getUint32(20)];
    if(type===RASTER.gif)return [view.getUint16(6,true),view.getUint16(8,true)];
    if(type===RASTER.bmp)return [view.getInt32(18,true),Math.abs(view.getInt32(22,true))];
    if(type===RASTER.webp&&ascii(head,12,16)==='VP8X')return [1+(view.getUint32(24,true)&0xffffff),1+(view.getUint32(26,true)>>>8)];
    if(type===RASTER.jpg)for(let at=2;;at+=2+view.getUint16(at+2)){
      const marker=view.getUint8(at+1);
      if(view.getUint8(at)!==0xff)return null;
      if(marker>=0xc0&&marker<=0xcf&&![0xc4,0xc8,0xcc].includes(marker))return [view.getUint16(at+7),view.getUint16(at+5)];
    }
  }catch{/* Header beyond the bytes read. */}
  return null;
}
