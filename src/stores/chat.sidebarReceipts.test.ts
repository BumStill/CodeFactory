// SPDX-License-Identifier: Apache-2.0
import { expect, it, vi } from "vitest";
import { useChatStore } from "./chat";
import { invoke } from "../lib/tauri";

vi.mock("../lib/tauri", async (original) => ({
  ...await original<typeof import("../lib/tauri")>(), invoke: vi.fn(),
}));

it("keeps the newer interruption when an expired pre-lock session list arrives last", async () => {
  let release!: (rows: unknown[]) => void;
  const prior = new Promise<unknown[]>(resolve => { release = resolve; });
  const old = { id: "s", sidebar_receipt: { root_turn_id: "old", state: "running", expires_at: 1 } };
  const current = { id: "s", sidebar_receipt: { root_turn_id: "new", state: "interrupted", expires_at: Date.now() + 4000 } };
  vi.mocked(invoke).mockReturnValueOnce(prior).mockResolvedValueOnce([current]);
  const store = useChatStore.getState();
  const slow = store.loadSessions();
  await store.loadSessions();
  release([old]);
  expect(await slow).toEqual([current]);
  expect(useChatStore.getState().sessions).toEqual([current]);
  expect(useChatStore.getState().activeSession).toBe(store.activeSession);
});
