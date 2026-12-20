import { describe, expect, it } from "vitest";
import {
  normalizeCodexTrafficPolicy,
  resolveCodexTrafficPolicy,
} from "./codexTrafficPolicy";

describe("codex traffic policy", () => {
  it("allows long streams to finish but retains an explicit queue limit", () => {
    expect(normalizeCodexTrafficPolicy({}).maxQueueWaitMs).toBe(240_000);
    expect(
      normalizeCodexTrafficPolicy({ maxQueueWaitMs: 3000 }).maxQueueWaitMs,
    ).toBe(3000);
  });

  it("uses the maintained Zen recommendation", () => {
    const policy = resolveCodexTrafficPolicy("https://opencode.ai/zen/go/v1");
    expect(policy.source).toBe("recommended");
    expect(policy.admissionEnabled).toBe(true);
    expect(policy.maxInFlight).toBe(4);
  });

  it("also recognizes paid Zen outside the Go endpoint", () => {
    const policy = resolveCodexTrafficPolicy("https://opencode.ai/zen/v1");
    expect(policy.source).toBe("recommended");
    expect(policy.admissionEnabled).toBe(true);
  });

  it("clamps custom values and disables dependent retries", () => {
    const policy = normalizeCodexTrafficPolicy({
      maxInFlight: 999,
      maxQueueWaitMs: 1,
      rejectionRetryMode: "disabled",
      rejectionMaxRetries: 5,
    });
    expect(policy.maxInFlight).toBe(64);
    expect(policy.maxQueueWaitMs).toBe(100);
    expect(policy.rejectionMaxRetries).toBe(0);
  });
});
