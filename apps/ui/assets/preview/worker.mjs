// The worker behind compute.mjs.
import {lexer} from 'marked';
import {formatJson} from './json.mjs';

const RUN={json:formatJson,markdown:text=>lexer(text,{gfm:true})};
self.onmessage=({data})=>{try{self.postMessage({value:RUN[data.kind](data.text)});}catch(error){self.postMessage({error:String(error?.message??error)});}};
