// Excel number formats. A format is applied only when every part of it is known here;
// otherwise the answer is null, and the caller shows the raw value and says so.
// Formats that Excel fills in from the user's language, such as id 44, stay unknown.
const BUILT_IN={0:'General',1:'0',2:'0.00',3:'#,##0',4:'#,##0.00',9:'0%',10:'0.00%',11:'0.00E+00',14:'yyyy-mm-dd',15:'yyyy-mm-dd',16:'yyyy-mm-dd',17:'yyyy-mm-dd',18:'h:mm AM/PM',19:'h:mm:ss AM/PM',20:'h:mm',21:'h:mm:ss',22:'yyyy-mm-dd h:mm',37:'#,##0;-#,##0',38:'#,##0;-#,##0',39:'#,##0.00;-#,##0.00',40:'#,##0.00;-#,##0.00',45:'mm:ss',46:'[h]:mm:ss',47:'mm:ss.0',49:'@'};
export const builtIn=id=>BUILT_IN[id]??null;

// Named groups are the parts that are understood; anything else refuses the format.
// `mark` belongs to dates only: in a number a loose comma scales and a slash is a fraction.
const TOKEN=/"(?<quoted>[^"]*)"|\\(?<escaped>.)|(?<gap>_.)|(?<fill>\* )|\[(?:(?<elapsed>hh?)|\$(?<currency>[^\]-]*)(?:-[\da-f]{1,4})?|(?<color>black|blue|cyan|green|magenta|red|white|yellow|color ?\d+))\]|(?<general>General|@)|(?<power>E[+-]0+)|(?<date>[ymdhs]+)|(?<digits>\.0+(?=[^0#?]*$)|[0#?][0#?,]*(?:\.[0#?]*)?|\.[0#?]+)|(?<percent>%)|(?<next>;)|(?<mark>[.,/])|(?<plain>[-+$()!^&'~{}<>=:\s\u00a3\u00a5\u20ac\u20ba])/giy;
/** The sections between semicolons, each a list of [kind, text]; null when something is not understood. */
function parse(code){
  const sections=[[]];let end=0;TOKEN.lastIndex=0;
  for(let match;end<code.length&&(match=TOKEN.exec(code));end=TOKEN.lastIndex){
    const [kind,text]=Object.entries(match.groups).find(([,value])=>value!==undefined);
    if(kind==='next')sections.push([]);
    else if(kind==='gap')sections.at(-1).push(['text',' ']);
    else if(['quoted','escaped','currency','plain'].includes(kind))sections.at(-1).push(['text',text]);
    else if(kind!=='fill'&&kind!=='color')sections.at(-1).push([kind,text]);
  }
  return end===code.length&&sections.length<5?sections:null;
}
const two=n=>String(n).padStart(2,'0');
const MOMENT=/^([ymd](?:[ymd\s.,/-]*[ymd])?)?[\s.,]*(?:(\[)?(hh?)\]?:mm(:ss(?:\.(0{1,3}))?)?)?$/;
/** A date as year-month-day, whatever its order in the format, and a time as the format has it. */
function moment(serial,tokens,base1904){
  const shape=tokens.map(([kind,text])=>kind==='elapsed'?`[${text}]`:['date','digits','mark'].includes(kind)||kind==='text'&&/^[\s.,/:-]*$/.test(text)?text:'"').join('').toLowerCase().trim();
  const [,date,elapsed,hour,seconds,fraction='']=MOMENT.exec(shape)??[],runs=date?.match(/y+|m+|d+/g)??[];
  if(!date&&!hour||date&&elapsed||serial<0)return null;
  if(runs.some(run=>!/^(yy|yyyy|m{1,4}|d{1,4})$/.test(run))||['y','m'].some(letter=>runs.filter(run=>run[0]===letter).length>1))return null;
  // Seconds are rounded as shown; without them a minute that is not over does not count.
  const unit=seconds?10**fraction.length:1000,all=Math.round(serial*86400*unit),total=Math.floor(all/unit),day=Math.floor(total/86400);
  const hours=Math.floor((elapsed?total:total-day*86400)/3600);
  const time=hour?`${hour==='hh'?two(hours):hours}:${two(Math.floor(total/60)%60)}${seconds?`:${two(total%60)}`:''}${fraction?`.${String(all%unit).padStart(fraction.length,'0')}`:''}`:'';
  if(!date)return time;
  // Excel's calendar has a day 0 and a 29 February in 1900.
  const known=!base1904&&day===0?'1900-01-00':!base1904&&day===60?'1900-02-29':new Date((day+(base1904?1462:day<60?1:0)-25569)*86400000);
  if(typeof known!=='string'&&!(known.getTime()<253402300800000))return null;
  return `${typeof known==='string'?known:known.toISOString().slice(0,10)}${time?` ${time}`:''}`;
}
function amount(value,tokens,signed){
  const of=kind=>tokens.filter(token=>token[0]===kind),[place,...more]=of('digits'),[power]=of('power'),percent=of('percent').length;
  if(more.length||tokens.some(([kind])=>!['text','digits','power','percent'].includes(kind)))return null;
  const join=digits=>tokens.map(token=>token===place?digits:token===power?'':token[1]).join('');
  if(!place)return power||percent?null:`${signed?'-':''}${join('')}`;
  const [whole,fraction]=place[1].split('.'),count=text=>(text.match(/0/g)??[]).length,least=count(whole),scale=/,*$/.exec(whole)[0].length;
  if(least>21||fraction?.length>20||fraction?.includes(','))return null;
  // Excel counts with 15 digits; the text form keeps 1.005 from becoming 1.00499\u2026
  const [digits15,exponent]=Math.abs(value).toExponential(14).split('e');
  const write=number=>new Intl.NumberFormat('en-US',{minimumIntegerDigits:Math.max(1,least),minimumFractionDigits:count(fraction??''),maximumFractionDigits:fraction?.length??0,useGrouping:/[#0?],+[#0?]/.test(whole)}).format(number);
  let digits;
  if(power){
    if(!/^0(\.0+)?$/.test(place[1])||percent||tokens[tokens.indexOf(place)+1]!==power)return null;
    let raised=Number(exponent);digits=write(digits15);if(digits.startsWith('10')){digits=write(1);raised++;}
    digits+=`E${raised<0?'-':power[1][1]==='+'?'+':''}${String(Math.abs(raised)).padStart(power[1].length-2,'0')}`;
  }else{
    digits=write(`${digits15}e${Number(exponent)+2*percent-3*scale}`);
    if(!least)digits=digits.replace(/^0(?=\.|$)/,'');
    if(fraction!==undefined&&!digits.includes('.'))digits+='.';
  }
  return `${signed&&/[1-9]/.test(digits)?'-':''}${join(digits)}`;
}
const general=value=>String(Number(value.toPrecision(15)));
const parsed=new Map();
/** The value as its format shows it, or null when the format is not supported. */
export function formatValue(value,code,base1904=false){
  if(code===null)return null;
  if(!parsed.has(code))parsed.set(code,code===''?[[['general','General']]]:parse(code));
  const sections=parsed.get(code);if(!sections)return null;
  if(sections[0].some(([kind])=>kind==='date'||kind==='elapsed'))return sections.slice(1).every(section=>section.length===1&&section[0][1]==='@')?moment(value,sections[0],base1904):null;
  const numbers=sections.filter((section,i)=>i<3&&!(i===sections.length-1&&i>0&&section.some(token=>token[0]==='general'&&token[1]==='@')));
  const index=value<0&&numbers.length>1?1:value===0&&numbers.length>2?2:0,tokens=numbers[index],own=index===1;
  if(!tokens.length)return null;
  if(tokens.some(([kind])=>kind==='general')){
    if(tokens.some(([kind])=>!['general','text'].includes(kind)))return null;
    return `${value<0&&!own?'-':''}${tokens.map(([kind,text])=>kind==='general'?general(Math.abs(value)):text).join('')}`.trim();
  }
  return amount(value,tokens,value<0&&!own)?.replace(/\s+/g,' ').trim()??null;
}
