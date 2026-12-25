/** Re-indents valid JSON without changing a value: long numbers and key order stay as written. */
export function formatJson(text){
  JSON.parse(text);
  let out='',depth=0;const line=()=>'\n'+'  '.repeat(depth);
  const token=/"[^"\\]*(?:\\.[^"\\]*)*"|[{}[\],:]|[^\s{}[\],:"]+/g;
  let match,previous='';
  while((match=token.exec(text))){
    const value=match[0],closes=value==='}'||value===']';
    if(closes){depth--;if(previous!=='{'&&previous!=='[')out+=line();}
    else if(previous==='{'||previous==='['||previous===',')out+=line();
    out+=value===':'?': ':value;
    if(value==='{'||value==='[')depth++;
    previous=value;
  }
  return out;
}
