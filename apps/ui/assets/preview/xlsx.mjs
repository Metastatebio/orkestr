// The sheets of an Excel workbook. Formulas show their saved result.
import {compute} from './compute.mjs';
import {attribute,kid,kids,linkId,openPackage} from './office.mjs';
import {builtIn} from './number_format.mjs';
import {sheetSource} from './sheet.mjs';
import {MAX_COLUMNS} from './views/view_table.mjs';

/** What the table leaves out or shows differently from Excel, in one line each. */
function remarks({cut,merged,mirrored,raw},left){
  const many=(n,what)=>`${n.toLocaleString()} hidden ${what}${n===1?'':'s'}`,gone=[...(left.rows?[many(left.rows,'row')]:[]),...(left.columns?[many(left.columns,'column')]:[])];
  return [
    cut&&'This sheet is very large; its last cells are not shown.',
    gone.length&&`Left out: ${gone.join(' and ')}.`,
    raw.count&&`${raw.count.toLocaleString()} ${raw.count===1?'cell has':'cells have'} a number format that is not supported here and ${raw.count===1?'shows':'show'} the raw value, first in ${raw.first}.`,
    (merged||mirrored)&&`Simplified view: ${[merged&&'merged cells show their text in the first cell',mirrored&&'columns run from left to right'].filter(Boolean).join(', ')}.`,
  ].filter(Boolean);
}
/** [{name, load(signal) -> a source for tableView, plus `remarks`}] */
export async function openWorkbook(blob,signal,breathe){
  const files=await openPackage(blob,signal,breathe),book=await files.xml('xl/workbook.xml');if(!book)throw Error('the workbook is damaged.');
  const relations=await files.relations('xl/workbook.xml'),base1904=/^(1|true)$/.test(attribute(kid(book,'workbookPr'),'date1904')??'');
  const styles=await files.xml('xl/styles.xml'),codes=new Map(kids(kid(styles,'numFmts'),'numFmt').map(item=>[Number(attribute(item,'numFmtId')),attribute(item,'formatCode')??'']));
  const formats=kids(kid(styles,'cellXfs'),'xf').map(item=>{const id=Number(attribute(item,'numFmtId')??0);return codes.get(id)??builtIn(id);});
  const sheets=kids(kid(book,'sheets'),'sheet').map(item=>({
    name:`${attribute(item,'name')}${(attribute(item,'state')??'visible')==='visible'?'':' (hidden)'}`,
    load:async signal=>{
      const target=relations.get(linkId(item))?.target,xml=target&&/worksheets\//i.test(target)?await files.text(target):null;
      if(!xml)return {count:0,remarks:[]};
      const sheet=await compute('sheet',{xml,shared:await files.text('xl/sharedStrings.xml')??'',formats,base1904},signal,60000),source=sheetSource(sheet,MAX_COLUMNS);
      return {...source,remarks:remarks(sheet,source.left)};
    },
  }));
  if(!sheets.length)throw Error('the workbook has no sheets.');
  return sheets;
}
