// An HTML file in a frame that runs no scripts, has no origin and loads nothing.
import {el} from './dom.mjs';

const POLICY="default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; form-action 'none'; base-uri 'none'";
export function inertPage(text){
  const page=new DOMParser().parseFromString(text,'text/html');
  for(const node of page.querySelectorAll('script,base,link,meta,iframe,frame,frameset,object,embed,portal'))node.remove();
  // A tapped link would load a page into the frame.
  for(const node of page.querySelectorAll('[href],[ping],[action],[formaction]'))for(const name of ['href','xlink:href','ping','action','formaction','target'])if(!(node.getAttribute(name)??'').startsWith('#'))node.removeAttribute(name);
  for(const node of page.querySelectorAll('[src],[srcset],[poster],[background]'))for(const name of ['src','srcset','poster','background'])if(!/^data:/i.test(node.getAttribute(name)??''))node.removeAttribute(name);
  const policy=page.createElement('meta');policy.httpEquiv='Content-Security-Policy';policy.content=POLICY;
  const view=page.createElement('meta');view.name='viewport';view.content='width=device-width';
  page.head.prepend(policy,view);
  return `<!doctype html>${page.documentElement.outerHTML}`;
}
export function pageView({stage,notice},text){
  notice('Shown without scripts, links or content from the network.');
  const frame=el('iframe',{className:'fp-frame',title:'File content'});
  frame.setAttribute('sandbox','');frame.setAttribute('referrerpolicy','no-referrer');frame.srcdoc=inertPage(text);
  stage.replaceChildren(frame);
}
