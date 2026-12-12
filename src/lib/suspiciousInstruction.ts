export const SUSPICIOUS_INSTRUCTION_FLAGS = {
  instructionOverride: 1,
  shellOrNetwork: 2,
  secretOrExfil: 4,
} as const;

export type SuspiciousInstructionCategory =
  keyof typeof SUSPICIOUS_INSTRUCTION_FLAGS;

export function suspiciousInstructionCategories(
  flags: number,
): SuspiciousInstructionCategory[] {
  if (!Number.isSafeInteger(flags) || flags <= 0) return [];
  return (
    Object.keys(SUSPICIOUS_INSTRUCTION_FLAGS) as SuspiciousInstructionCategory[]
  ).filter(
    (category) => (flags & SUSPICIOUS_INSTRUCTION_FLAGS[category]) !== 0,
  );
}
