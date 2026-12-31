// Rows as a table with fixed-height rows, so only the rows near the screen exist in
// the page. A tap on a cell shows its whole text.
import {button,el,watchBlocks} from '../dom.mjs';

const ROW=34,MAX_ROWS=500000;
export const MAX_COLUMNS=200;

/** A number, an amount or a percentage by its characters; one pass, whatever the cell holds. */
export const numeric=cell=>/^[-+\d.,\s%\p{Sc}]*$/u.test(cell.slice(0,64));

/** `source` is {count, row(i) -> string[]}; row 0 is the header. A source with number(i) names
 * its rows itself and row 0 only names the columns; `columns` is then its full width. */
export function tableView({stage,tools,notice},source){
  const sample=Array.from({length:Math.min(source.count,200)},(_,i)=>source.row(i));
  const wanted=Math.max(1,source.columns??0,...sample.map(row=>row.length)),number=source.number??(i=>i+1),first=source.number?2:1,columns=Math.min(wanted,MAX_COLUMNS),rows=Math.min(source.count,MAX_ROWS);
  if(wanted>columns)notice(`Shows the first ${columns} of ${wanted.toLocaleString()} columns.`);
  if(source.count>rows)notice(`Shows the first ${rows.toLocaleString()} of ${source.count.toLocaleString()} rows.`);
  const widths=Array.from({length:columns},(_,c)=>Math.min(320,Math.max(56,24+8*Math.max(...sample.map(row=>Math.min(40,(row[c]??'').length))))));
  const right=widths.map((_,c)=>sample.length>first&&sample.slice(first).every(row=>numeric(row[c]??'')));
  const gutter=Math.max(40,18+9*String(number(rows-1)).length),per=Math.min(200,Math.max(20,Math.floor(2000/columns)));
  const width=gutter+widths.reduce((a,b)=>a+b,0);
  const line=i=>{
    const values=source.row(i),node=el('div',{className:'fp-row',role:'row'},el('span',{className:'fp-number'},i?String(number(i)):''));
    node.firstChild.style.width=`${gutter}px`;
    for(let c=0;c<columns;c++){
      const cell=el('span',{className:i&&right[c]?'fp-cell fp-right':'fp-cell',role:i?'cell':'columnheader'},(values[c]??'').slice(0,300));
      cell.style.width=`${widths[c]}px`;cell.dataset.at=`${i},${c}`;node.append(cell);
    }
    return node;
  };
  const scroller=el('div',{className:'fp-scroll fp-table',tabIndex:0,role:'table'}),head=el('div',{className:'fp-head'},line(0)),blocks=[];
  for(let from=1;from<rows;from+=per){const block=el('div');block.style.height=`${Math.min(per,rows-from)*ROW}px`;blocks.push(block);}
  const sheet=el('div',{className:'fp-sheet'},head,...blocks);sheet.style.width=`${width}px`;
  const detail=el('div',{className:'fp-detail',hidden:true});
  scroller.append(sheet);stage.replaceChildren(scroller,detail);
  let chosen=null;
  scroller.addEventListener('click',event=>{
    const cell=event.target.closest?.('.fp-cell');if(!cell)return;
    chosen?.classList.remove('fp-chosen');chosen=cell;cell.classList.add('fp-chosen');
    const [r,c]=cell.dataset.at.split(',').map(Number);
    detail.replaceChildren(el('div',{className:'fp-detail-head'},el('strong',{},`${source.row(0)[c]||`Column ${c+1}`}, row ${number(r).toLocaleString()}`),button('Close',()=>{detail.hidden=true;chosen?.classList.remove('fp-chosen');})),el('p',{},source.row(r)[c]||'(empty)'));
    detail.hidden=false;
  });
  tools.append(el('span',{className:'fp-count'},`${(source.count-1).toLocaleString()} rows \u00b7 ${wanted.toLocaleString()} columns`));
  const watch=watchBlocks(scroller,blocks,i=>{const from=1+i*per;blocks[i].replaceChildren(...Array.from({length:Math.min(per,rows-from)},(_,n)=>line(from+n)));},i=>blocks[i].replaceChildren());
  return ()=>watch.close();
}
