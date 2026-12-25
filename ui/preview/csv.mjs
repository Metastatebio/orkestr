// Rows of a delimited text. Only record offsets are kept; a row is split into
// cells when it is shown, so a file with a million rows stays small in memory.
const NEWLINE=10,QUOTE=34,PIECE=4e6,MAX_CELLS=10000;

export function delimiter(text,extension){
  if(extension==='tsv')return '\t';
  const lines=text.slice(0,20000).split('\n',20).filter(line=>line.trim());
  let best=',',score=0;
  for(const candidate of [',',';','\t','|']){
    const counts=lines.map(line=>line.replace(/"[^"]*"/g,'').split(candidate).length-1);
    const value=Math.min(...counts)*1000+counts.reduce((a,b)=>a+b,0)/(lines.length||1);
    if(value>score){best=candidate;score=value;}
  }
  return best;
}
/** Start offsets of each record; a quote counts only at the start of a cell. */
export async function recordStarts(text,separator,pause=async()=>{},quotes=true){
  const starts=[0],cut=separator.charCodeAt(0);let cell=true,quoted=false,stop=PIECE;
  for(let i=0;i<text.length;i++){
    if(i>=stop){stop=i+PIECE;await pause();}
    const code=text.charCodeAt(i);
    if(quoted){if(code===QUOTE){if(text.charCodeAt(i+1)===QUOTE)i++;else quoted=false;}continue;}
    if(code===NEWLINE){if(i+1<text.length)starts.push(i+1);cell=true;}
    else if(code===cut)cell=true;
    else{if(cell&&quotes&&code===QUOTE)quoted=true;cell=false;}
  }
  // A quote that never closes would swallow the rest of the file.
  return quoted?recordStarts(text,separator,pause,false):starts;
}
export function cells(line,separator){
  line=line.replace(/\r?\n$/,'').replace(/\r$/,'');
  if(!line.includes('"'))return line.split(separator,MAX_CELLS);
  const out=[];let at=0;
  while(at<=line.length&&out.length<MAX_CELLS){
    if(line[at]==='"'){
      let value='',i=at+1;
      for(;i<line.length;i++){if(line[i]!=='"')value+=line[i];else if(line[i+1]==='"'){value+='"';i++;}else break;}
      const end=line.indexOf(separator,i+1),stop=end<0?line.length:end;
      out.push(value+line.slice(i+1,stop));at=stop+1;
    }else{const end=line.indexOf(separator,at),stop=end<0?line.length:end;out.push(line.slice(at,stop));at=stop+1;}
  }
  return out;
}
/** `pause` is awaited between pieces of a large file. */
export async function openCsv(text,extension,pause){
  const separator=delimiter(text,extension),starts=await recordStarts(text,separator,pause);
  return {count:starts.length,row:i=>cells(text.slice(starts[i],starts[i+1]??text.length),separator)};
}
