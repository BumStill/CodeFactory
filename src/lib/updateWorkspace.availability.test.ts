import {afterEach,expect,it,vi} from 'vitest';
const {invoke,state}=vi.hoisted(()=>({invoke:vi.fn(),state:{activeModel:'m',draftSession:null as null|Record<string,unknown>,activeSession:null as null|{id:string}}}));
vi.mock('@tauri-apps/api/core',()=>({invoke}));
vi.mock('../stores/chat',()=>({useChatStore:{getState:()=>state}}));
vi.mock('../stores/updater',()=>({useUpdaterStore:{getState:()=>({initialize:async()=>{},currentVersion:'2',lastInstall:{id:'r',state:'applied',target_version:'2',target_build:'B'}})}}));
afterEach(()=>{vi.unstubAllGlobals();vi.resetModules();invoke.mockReset()});
async function setup(){
  vi.stubGlobal('navigator',{platform:'MacIntel'});
  vi.stubGlobal('indexedDB',{open:vi.fn(()=>{throw Error('IDB')})});
  const kv=new Map([['cf.updater.checkpoint','1']]);
  vi.stubGlobal('window',{__TAURI_INTERNALS__:{},dispatchEvent:vi.fn(),localStorage:{getItem:(key:string)=>kv.get(key)??null,setItem:(key:string,value:string)=>kv.set(key,value),removeItem:vi.fn()}});
  return import('./updateWorkspace');
}
it.each(['empty','cached','session','draft','input','attachment','whitespace','unmounted'])('unsupported device: %s',async kind=>{
  const w=await setup();
  state.activeSession=kind==='session'?{id:'s'}:null;
  state.draftSession=state.activeSession?null:{id:'s',cwd:null,anonymous:false,permissionMode:'standard',modelId:'m',text:['draft','unmounted'].includes(kind)?'draft':''};
  const input={text:kind==='input'?'text':kind==='whitespace'?' ':'',attachments:kind==='attachment'?[{id:'a',name:'n',path:'fixture',sizeBytes:0}]:[]};
  if(kind!=='unmounted'){
    const release=w.registerUpdateEditor('s',()=>input);
    if(kind==='cached')release();
  }
  invoke.mockRejectedValue(Error('device unavailable'));
  if(['empty','cached','session'].includes(kind)){
    await expect(w.saveUpdateWorkspace('2','B')).resolves.toBeUndefined();
  }else{
    await expect(w.saveUpdateWorkspace('2','B')).rejects.toThrow('device unavailable');
    expect(invoke).toHaveBeenCalledWith('update_workspace',{op:'prepare',data:expect.objectContaining({id:'s'})});
  }
  expect(indexedDB.open).not.toHaveBeenCalled();
  expect(window.localStorage.removeItem).not.toHaveBeenCalled();
});
it('does not open legacy on ordinary startup with an old applied receipt',async()=>{
  const w=await setup();invoke.mockResolvedValue(null);
  await w.pendingWorkspace().catch(()=>undefined);
  expect(indexedDB.open).not.toHaveBeenCalled();
});
it('only ACKs after applying scroll to the matching editor',async()=>{
  const w=await setup();const area=document.createElement('div');area.dataset.conversationScroll='';document.body.append(area);
  const frame=vi.fn();vi.stubGlobal('requestAnimationFrame',frame);
  invoke.mockResolvedValueOnce({generation:'g',snapshot:{id:'s',model:'m',draft:null,saved:Date.now(),version:'2',build:'B',scrollTop:41}}).mockResolvedValue(null);
  const saved=await w.pendingWorkspace();w.stageWorkspace(saved!);w.registerUpdateEditor('s',()=>({text:'',attachments:[]}));
  w.finishWorkspaceRestore('s');expect(invoke).toHaveBeenCalledTimes(1);
  frame.mock.calls[0][0]();expect(area.scrollTop).toBe(41);expect(invoke).toHaveBeenCalledTimes(2);area.remove();
});
