// SPDX-License-Identifier: Apache-2.0
import { readFileSync } from "node:fs";
import { expect, it } from "vitest";

it("requires an authoritative view for the workspace and forbids the anonymous waiting fallback", () => {
  const workspace = readFileSync("src/pages/Workspace/WorkspacePage.tsx", "utf8");
  const messages = readFileSync("src/components/MessageList.tsx", "utf8");
  expect(workspace).not.toMatch(/is_chat_running|durableTurnActive|systemHoldsTurn|persistedRunActive|currentTurnOwnership/);
  expect(messages).not.toMatch(/等待推进|function inlineTurnPhase|sessionTurnState/);
  expect(workspace).toMatch(/turnView=\{turnView\}/);
});
