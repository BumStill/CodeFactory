import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const root = new URL('../', import.meta.url);

function* sources(dir) {
  for (const entry of readdirSync(new URL(`${dir}/`, root), { withFileTypes: true })) {
    const path = join(dir, entry.name).replaceAll('\\', '/');
    if (entry.isDirectory()) yield* sources(path);
    else if (/\.(?:rs|tsx?)$/.test(path)) yield path;
  }
}

test('reading a new conversation cannot synthesize an interrupted turn or persist a question', () => {
  const source = readFileSync(new URL('src-tauri/src/agent/thin_derive.rs', root), 'utf8');
  assert.doesNotMatch(source, /\bexecutor_missing_state\b/);
  const refresh = source.split('pub async fn refresh(')[1]?.split('#[cfg(test)]')[0];
  assert.ok(refresh, 'refresh entry point must exist');
  assert.doesNotMatch(refresh, /\b(?:ask_user|begin_write|INSERT|UPDATE|DELETE|repair_waiting_wake_source)\b/);
});

// Inline Rust test modules use aligned opening and closing braces. Keep scanning
// after each module: several production functions are declared below tests.
function runtimeSource(path, text) {
  if (!path.endsWith('.rs')) return text;
  const lines = text.split('\n');
  return lines.filter((line, i) => {
    const open = /^(\s*)mod \w+\s*\{$/.exec(line);
    if (open && i > 0 && lines[i - 1].trim() === '#[cfg(test)]') {
      const end = lines.indexOf(`${open[1]}}`, i + 1);
      assert.notEqual(end, -1, `Unclosed test module in ${path}:${i + 1}`);
      lines.fill('', i + 1, end);
    }
    return line;
  }).join('\n');
}

test('runtime has no scheduled conversation wakeups', () => {
  const hits = [];
  for (const path of [...sources('src-tauri/src'), ...sources('src')]) {
    const text = runtimeSource(path, readFileSync(new URL(path, root), 'utf8'));
    if (/\b(?:wakeup_schedules|schedule_wakeup|wakeup_list|wakeup_cancel|WakeReason|process_due_wakeups)\b/.test(text)) hits.push(path);
  }
  assert.deepEqual(hits, []);
});
