// The sheets of an Excel workbook. Formulas show their saved result.
import {compute} from './compute.mjs';
import {attribute,kid,kids,linkId,openPackage} from './office.mjs';
import {isDate,letters} from './sheet.mjs';

const BUILT_IN={1:'0',2:'0.00',3:'#,##0',4:'#,##0.00',9:'0%',10:'0.00%',37:'#,##0',38:'#,##0',39:'#,##0.00',40:'#,##0.00'};
const NOTHING={count:0,columns:0,row:()=>[]};

/** [{name, load() -> a source for tableView, plus `cut`}] */
export async function openWorkbook(blob,signal){
  const files=await openPackage(blob,signal),book=await files.xml('xl/workbook.xml');if(!book)throw Error('the workbook is damaged.');
  const relations=await files.relations('xl/workbook.xml'),base1904=/^(1|true)$/.test(attribute(kid(book,'workbookPr'),'date1904')??'');
  const styles=await files.xml('xl/styles.xml'),codes=new Map(kids(kid(styles,'numFmts'),'numFmt').map(item=>[Number(attribute(item,'numFmtId')),attribute(item,'formatCode')??'']));
  const formats=kids(kid(styles,'cellXfs'),'xf').map(item=>{const id=Number(attribute(item,'numFmtId')??0),code=codes.get(id)??BUILT_IN[id]??'';return {code,date:isDate(id,code)};});
  const sheets=kids(kid(book,'sheets'),'sheet').map(item=>({
    name:`${attribute(item,'name')}${(attribute(item,'state')??'visible')==='visible'?'':' (hidden)'}`,
    load:async()=>{
      const target=relations.get(linkId(item))?.target,xml=target&&/worksheets\//i.test(target)?await files.text(target):null;
      if(!xml)return NOTHING;
      const {rows,count,columns,cut}=await compute('sheet',{xml,shared:await files.text('xl/sharedStrings.xml')??'',formats,base1904},signal,60000);
      // The first line names the columns A, B, C, so that rows keep their numbers.
      const head=Array.from({length:columns},(_,c)=>letters(c));
      return {count:count&&columns?count+1:0,columns,offset:0,cut,row:i=>i?rows[i-1]??[]:head};
    },
  }));
  if(!sheets.length)throw Error('the workbook has no sheets.');
  return sheets;
}
