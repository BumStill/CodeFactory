import { afterEach, expect, it, vi } from 'vitest';
const state = vi.hoisted(()=>({initialize: async()=>{}, currentVersion:'2', lastInstall:{id:'r1',state:'applied',target_version:'2',target_build:'B',observed_at:Date.now()}}));
vi.mock('../stores/updater',()=>({useUpdaterStore:{getState:()=>state}}));
vi.mock('../stores/chat',()=>({useChatStore:{getState:()=>({activeSession:{id:'s'},activeModel:'m'})}}));
function setup(){
  const items = new Map([['cf.updater.checkpoint','1']]);
  vi.stubGlobal('navigator',{platform:'MacIntel',userAgent:'Macintosh'});
  vi.stubGlobal('window',{localStorage:{getItem:(k:string)=>items.get(k)??null,setItem:(k:string,v:string)=>items.set(k,v),removeItem:(k:string)=>items.delete(k)}});
  const open=vi.fn(()=>{throw Error('denied')});
  vi.stubGlobal('indexedDB',{open});
  return {items,open};
}
afterEach(()=>{vi.unstubAllGlobals();vi.resetModules()});
it('does not repeat legacy authorization after restart or on a subsequent receipt',async()=>{
  const {items,open}=setup();
  for(const id of ['r1','r1','r2']){
    state.lastInstall.id=id;
    vi.resetModules();
    await (await import('./updateWorkspace')).pendingWorkspace().catch(()=>undefined);
  }
  expect(open).toHaveBeenCalledTimes(1);
  expect(items.get('cf.updater.checkpoint')).toBe('1');
});
it('cancel and a subsequent save cannot delete or overwrite a previous writer',async()=>{
  const {items,open}=setup();
  const w=await import('./updateWorkspace');
  await w.discardUpdateWorkspace().catch(()=>undefined);
  expect(items.get('cf.updater.checkpoint')).toBe('1');
  w.registerUpdateEditor('s',()=>({text:'new',attachments:[]}));
  await expect(w.saveUpdateWorkspace('3','C')).rejects.toThrow();
  expect(open).not.toHaveBeenCalled();
});
