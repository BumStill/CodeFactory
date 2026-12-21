// SPDX-License-Identifier: Apache-2.0
import { describe, expect, it } from "vitest";
import { matchesReceipt, protectInput } from "./updateWorkspace";

describe("升级草稿保护", () => {
  it("同版本其他构建、安装结果不明或旧快照不能覆盖当前会话", () => {
    const receipt = { state: "applied", target_version: "1", target_build: "sha" };
    const draft = { version: "1", build: "sha", saved: Date.now() };
    expect(matchesReceipt(draft, receipt)).toBe(true);
    expect(matchesReceipt(draft, {...receipt, state:"still_unknown"})).toBe(false);
    expect(matchesReceipt(draft, {...receipt, target_build:"other"})).toBe(false);
    expect(matchesReceipt({...draft, saved: 0},receipt)).toBe(false);
  });
  it("匿名会话、登录回复和未完成附件不能写入快照", () => {
    for (const field of ["anonymous", "secret", "uploading"]) {
      expect(()=>protectInput({[field]: true})).toThrow();
    }
    expect(()=>protectInput({})).not.toThrow();
  });
});
