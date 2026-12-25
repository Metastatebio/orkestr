// The worker behind compute.mjs.
import {lexer} from 'marked';
import {formatJson} from './json.mjs';
import {parseSheet,sharedStrings} from './sheet.mjs';

const RUN={json:formatJson,markdown:text=>lexer(text,{gfm:true}),sheet:({shared,...sheet})=>parseSheet({...sheet,strings:sharedStrings(shared)})};
self.onmessage=({data})=>{try{self.postMessage({value:RUN[data.kind](data.input)});}catch(error){self.postMessage({error:String(error?.message??error)});}};
