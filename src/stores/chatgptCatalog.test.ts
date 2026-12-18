import { expect, it, vi } from 'vitest';
import { syncChatGptCatalog } from './chatgptCatalog';
import { applyCodexModels, codexAccount, codexModels } from '../lib/tauri';
vi.mock('../lib/tauri', () => ({ codexAccount: vi.fn(), codexModels: vi.fn(), applyCodexModels: vi.fn() }));
vi.mock('./settings', () => ({ useSettingsStore: {getState: () => ({settings:{endpoints:{}}, load:vi.fn()})} }));
it('does not replace models when the passive credential probe becomes unknown', async () => {
  vi.mocked(codexModels).mockRejectedValueOnce('CHATGPT_PROBE_UNKNOWN');
  await syncChatGptCatalog(true);
  expect(applyCodexModels).not.toHaveBeenCalled();
});

it('retains the catalog when the passive account lookup is inconclusive', async () => {
  vi.clearAllMocks();
  vi.mocked(codexAccount).mockRejectedValueOnce('CHATGPT_PROBE_UNKNOWN');
  await syncChatGptCatalog();
  expect(codexModels).not.toHaveBeenCalled();
  expect(applyCodexModels).not.toHaveBeenCalled();
});
