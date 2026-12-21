import { render } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { MessageInput } from './MessageInput';

it('keeps the editor and actions together in the 752px reading column', () => {
  const { container } = render(<MessageInput onSend={vi.fn()} onCancel={vi.fn()} streaming={false} disabled={false} />);
  const editor = container.querySelector('textarea')!;
  expect(editor.closest('.max-w-\\[752px\\]')).not.toBeNull();
  expect(editor.closest('.rounded-2xl')?.querySelector('button')).toBeTruthy();
});
