import { expect, it, vi } from 'vitest';
import { screen } from '@testing-library/react';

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
  expect(await screen.findByText('等模型')).toBeVisible();
  expect(await screen.findByTestId('inline-turn-status')).toHaveTextContent('充值后自动继续');
  const { useChatStore } = await import('../stores/chat');
  const messages = useChatStore.getState().runtime.synthetic.messages;
  expect(messages[1].rootTurnId).toBe(messages[0].id);
  expect(messages[1].startupAcknowledged).toBeUndefined();
});
