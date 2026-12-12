import { describe, expect, it } from "vitest";
import { suspiciousInstructionCategories } from "./suspiciousInstruction";

describe("suspiciousInstructionCategories", () => {
  it("decodes category bits without retaining detected text", () => {
    expect(suspiciousInstructionCategories(5)).toEqual([
      "instructionOverride",
      "secretOrExfil",
    ]);
    expect(suspiciousInstructionCategories(2)).toEqual(["shellOrNetwork"]);
  });

  it("rejects empty or malformed flags", () => {
    expect(suspiciousInstructionCategories(0)).toEqual([]);
    expect(suspiciousInstructionCategories(-1)).toEqual([]);
    expect(suspiciousInstructionCategories(Number.NaN)).toEqual([]);
  });
});
