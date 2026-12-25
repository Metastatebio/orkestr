// Excel number formats. What a format does is either reproduced or refused (null): the
// caller then shows the raw value and says so, rather than a value that looks right.
// Formats that Excel fills in from the user's language, such as id 44, stay unknown.
const BUILT_IN={0:'General',1:'0',2:'0.00',3:'#,##0',4:'#,##0.00',9:'0%',10:'0.00%',11:'0.00E+00',14:'yyyy-mm-dd',15:'yyyy-mm-dd',16:'yyyy-mm-dd',17:'yyyy-mm-dd',18:'h:mm',19:'h:mm:ss',20:'h:mm',21:'h:mm:ss',22:'yyyy-mm-dd h:mm',37:'#,##0;-#,##0',38:'#,##0;-#,##0',39:'#,##0.00;-#,##0.00',40:'#,##0.00;-#,##0.00',45:'mm:ss',46:'[h]:mm:ss',47:'mm:ss.0',49:'@'};
export const builtIn=id=>BUILT_IN[id]??null;

const TOKEN=/"([^"]*)"|\\(.)|_.|\*.|\[([^\]]*)\]|General|@|E[+-]0+|AM\/PM|A\/P|[ymdhs]+|\.0+(?=[^0#?]*$)|[0#?][0#?,]*(?:\.[0#?]*)?|\.[0#?]+|[^A-Za-z]/gi;
const COLOR=/^(black|blue|cyan|green|magenta|red|white|yellow|color ?\d+)$/i;
/** The sections between semicolons, each a list of [kind, text]; null when something is not understood. */
function parse(code){
  const sections=[[]];let end=0;TOKEN.lastIndex=0;
  for(let match;(match=TOKEN.exec(code));end=TOKEN.lastIndex){
    if(match.index!==end)return null;
    const [all,quoted,escaped,bracket]=match,out=sections.at(-1),add=(kind,text)=>out.push([kind,text]);
    if(quoted!==undefined||escaped!==undefined)add('text',quoted??escaped);
    else if(bracket!==undefined){
      if(/^(h+|m+|s+)$/i.test(bracket))add('elapsed',bracket);
      else if(bracket.startsWith('$'))add('text',bracket.slice(1).replace(/-[^-]*$/,''));
      else if(!COLOR.test(bracket))return null;
    }
    else if(all===';')sections.push([]);
    else if(all[0]==='_'&&all.length===2)add('text',' ');
    else if(all[0]==='*'&&all.length===2)continue;
    else if(/^general$/i.test(all))add('general',all);
    else if(all==='@')add('general',all);
    else if(/^E/i.test(all))add('power',all);
    else if(/^A/i.test(all))add('half',all);
    else if(/^[ymdhs]/i.test(all))add('date',all.toLowerCase());
    else if(/^[.]?[0#?]/.test(all))add('digits',all);
    else add('text',all);
  }
  return end===code.length&&sections.length<5?sections:null;
}
const two=n=>String(n).padStart(2,'0');
function moment(serial,tokens,base1904){
  const has=letter=>tokens.some(([kind,text])=>(kind==='date'||kind==='elapsed')&&text.includes(letter)),elapsed=tokens.some(([kind])=>kind==='elapsed');
  if(tokens.some(([kind])=>kind==='general'||kind==='power'))return null;
  const last=tokens.findLastIndex(([kind,text])=>(kind==='date'||kind==='elapsed')&&text.includes('s')),after=last<0?null:tokens[last+1];
  const places=after?.[0]==='digits'&&/^\.0+$/.test(after[1])?Math.min(3,after[1].length-1):0;
  if(tokens.some((token,i)=>token[0]==='digits'&&!(places&&i===last+1)))return null;
  if(serial<0&&!elapsed)return null;
  const unit=10**places,all=Math.round(Math.abs(serial)*86400*unit),day=Math.floor(all/unit/86400);
  const clock=(seconds,hours)=>`${two(hours)}:${two(Math.floor(seconds/60)%60)}${has('s')||elapsed?`:${two(Math.floor(seconds)%60)}`:''}${places?`.${String(all%unit).padStart(places,'0')}`:''}`;
  if(elapsed)return `${serial<0?'-':''}${clock(all/unit,Math.floor(all/unit/3600))}`;
  const rest=all/unit-day*86400,time=has('h')||has('s')?clock(rest,Math.floor(rest/3600)):'';
  if(!has('y')&&!has('d')&&time)return time;
  // Excel's calendar has a day 0 and a 29 February in 1900.
  const date=!base1904&&day===0?'1900-01-00':!base1904&&day===60?'1900-02-29':new Date((day+(base1904?1462:day<60?1:0)-25569)*86400000);
  if(typeof date!=='string'&&!(date.getTime()<253402300800000))return null;
  return `${typeof date==='string'?date:date.toISOString().slice(0,10)}${time?` ${time}`:''}`;
}
function amount(value,tokens,signed){
  const places=tokens.flatMap(([kind],i)=>kind==='digits'?[i]:[]),powers=tokens.filter(([kind])=>kind==='power');
  if(places.length>1||powers.length>1||tokens.some(([kind])=>['general','half'].includes(kind)))return null;
  if(!places.length)return powers.length?null:signed&&tokens.length?`-${tokens.map(token=>token[1]).join('')}`:tokens.map(token=>token[1]).join('');
  const [whole,fraction='']=tokens[places[0]][1].split('.'),count=text=>(text.match(/0/g)??[]).length,least=count(whole),scale=/,*$/.exec(whole)[0].length;
  const percent=tokens.filter(token=>token[0]==='text'&&token[1]==='%').length,number=Math.abs(value)*100**percent/1000**scale;
  if(least>21||fraction.length>20||fraction.includes(','))return null;
  let digits;
  if(powers.length){
    if(!/^0$/.test(whole)||tokens[places[0]+1]?.[0]!=='power')return null;
    const [mantissa,power]=number.toExponential(fraction.length).split('e'),width=powers[0][1].length-2;
    digits=`${mantissa}E${power[0]==='-'?'-':powers[0][1][1]==='+'?'+':''}${power.slice(1).padStart(width,'0')}`;
  }else{
    digits=new Intl.NumberFormat('en-US',{minimumIntegerDigits:Math.max(1,least),minimumFractionDigits:count(fraction),maximumFractionDigits:fraction.length,useGrouping:/[#0?],+[#0?]/.test(whole)}).format(number);
    if(!least&&!count(fraction)&&Number(digits)===0)digits='';
  }
  const text=tokens.map(([kind,part],i)=>i===places[0]?digits:kind==='power'?'':part).join('');
  return `${signed&&/[1-9]/.test(digits)?'-':''}${text}`;
}
const general=value=>String(Number(value.toPrecision(15)));
const parsed=new Map();
/** The value as its format shows it, or null when the format is not supported. */
export function formatValue(value,code,base1904=false){
  if(code===null)return null;
  if(!parsed.has(code))parsed.set(code,code===''?[[['general','General']]]:parse(code));
  const sections=parsed.get(code);if(!sections)return null;
  const timed=sections[0].some(([kind])=>kind==='date'||kind==='elapsed');
  if(timed)return moment(value,sections[0],base1904);
  const numbers=sections.filter((section,i)=>i<3&&!(i===sections.length-1&&i>0&&section.some(token=>token[1]==='@')));
  const index=value<0&&numbers.length>1?1:value===0&&numbers.length>2?2:0,tokens=numbers[index],own=index===1;
  if(!tokens.length)return null;
  if(tokens.some(([kind])=>kind==='general')){
    if(tokens.some(([kind])=>!['general','text'].includes(kind)))return null;
    return `${value<0&&!own?'-':''}${tokens.map(([kind,text])=>kind==='general'?general(Math.abs(value)):text).join('')}`.trim();
  }
  return amount(value,tokens,value<0&&!own)?.replace(/\s+/g,' ').trim()??null;
}
