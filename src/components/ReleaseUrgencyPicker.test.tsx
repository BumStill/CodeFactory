// SPDX-License-Identifier: Apache-2.0
import { expect, it } from "vitest";
import * as retiredPicker from "./ReleaseUrgencyPicker";

it("does not export a user-facing release cadence control", () => {
  expect(retiredPicker).not.toHaveProperty("ReleaseUrgencyPicker");
});
