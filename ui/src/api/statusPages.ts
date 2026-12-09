import { get } from "./client";
import type { StatusPages } from "./types";

/** The status pages and their drafts. Agents draft at any time, so it refreshes. */
export const statusPagesQuery = {
  queryKey: ["status-pages"],
  queryFn: () => get<StatusPages>("/status"),
  refetchInterval: 15_000,
};

/** A component's or a page's state, as a reader's page words it. */
export const STATE_WORDS: Record<string, string> = {
  operational: "Operational",
  degraded_performance: "Degraded performance",
  partial_outage: "Partial outage",
  major_outage: "Major outage",
  under_maintenance: "Under maintenance",
  no_data: "No data yet",
};

/** The class that colors a state: quiet when fine, loud when down. */
export const stateClass = (state: string) =>
  state === "major_outage" || state === "partial_outage" ? "ms-down" : state === "degraded_performance" ? "ms-failing" : state === "no_data" ? "ms-pending" : "ms-up";
