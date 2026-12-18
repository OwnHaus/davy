// Which projects stopped sending. The 90 days of accepted records the usage
// page already reads say it: a project that sent something in the window and
// nothing on the last days. One that never sent in the window cannot be told
// from a new project, so it is not named.

import type { UsageDays } from "../api/types";

/** The quiet days that make a project silent: today and the two before it. */
export const QUIET_DAYS = 3;

/** For each named project that went silent, the whole UTC days since it last sent. Other is not broken down. */
export function silent(d: UsageDays): Map<string, number> {
  const out = new Map<string, number>();
  const today = d.days.length - 1;
  for (const p of d.projects) {
    const last = p.accepted.findLastIndex((n) => n > 0);
    if (last >= 0 && today - last >= QUIET_DAYS) out.set(p.project, today - last);
  }
  return out;
}
