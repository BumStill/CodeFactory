import { expect, it, vi } from 'vitest';
import { screen, within } from '@testing-library/react';

it.each(['model-no-reset', 'model', 'settled'])('renders %s without relying on a startup acknowledgment', async (scenario) => {
  vi.resetModules();
  history.replaceState(null, '', `/settled-turn-status-acceptance.html?theme=dark&case=${scenario}`);
  document.body.innerHTML = '<div id="root"></div>';
  await import('./settled-turn-status');
  expect(await screen.findByText(/合成回答/)).toBeVisible();
  if (scenario === 'settled') {
    expect(await screen.findByTestId('settled-turn-status')).toBeVisible();
    expect(screen.queryByTestId('thin-state')).toBeNull();
    return;
  }
  const row = screen.getByRole('complementary').querySelector<HTMLElement>('[data-session-row="synthetic"]')!;
  expect(row).toBeVisible();
  const slot = await within(row).findByRole('img', { name: '等模型' });
  expect(slot).toBe(row.querySelector('[data-session-slot]'));
  expect(slot).toBeVisible();
  expect(slot).toBeEmptyDOMElement();
  expect(row.querySelector('.animate-spin, [aria-label="运行中"]')).toBeNull();
  expect(within(row).getByText('模型等待合成会话')).toBeVisible();
  expect(row.textContent).toBe('模型等待合成会话');
  expect(await screen.findByTestId('inline-turn-status')).toHaveTextContent('充值后自动继续');
  const { useChatStore } = await import('../stores/chat');
  const messages = useChatStore.getState().runtime.synthetic.messages;
  expect(messages[1].rootTurnId).toBe(messages[0].id);
  expect(messages[1].startupAcknowledged).toBeUndefined();
});
