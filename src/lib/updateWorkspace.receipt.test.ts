import { afterEach, expect, it, vi } from 'vitest';
import { pendingWorkspace } from './updateWorkspace';
const state = vi.hoisted(() => ({initialize: async () => {}, currentVersion:'2', lastInstall: {} as unknown}));
vi.mock('../stores/updater', () => ({useUpdaterStore:{getState:()=>state}}));
afterEach(()=>vi.unstubAllGlobals());
const valid = {state:'applied',target_version:'2',target_build:'B'};
it.each([null,{...valid,state:'failed'},{...valid,target_version:'1'},{...valid,target_build:''},valid])('gates legacy reads: %j', async receipt=>{
  state.lastInstall=receipt;
  const removeItem=vi.fn();
  vi.stubGlobal('window',{localStorage:{getItem:()=> '1',removeItem}});
  const open=vi.fn(()=>{throw Error('isolated read');});
  vi.stubGlobal('indexedDB',{open});
  if(receipt===valid) await expect(pendingWorkspace()).rejects.toThrow('isolated read');
  else await expect(pendingWorkspace()).resolves.toBeUndefined();
  expect(open).toHaveBeenCalledTimes(receipt===valid?1:0);
  expect(removeItem).not.toHaveBeenCalled();
});
