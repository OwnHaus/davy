import { useQuery } from "@tanstack/react-query";
import { get } from "./client";
import type { Level, Me } from "./types";

/** The person logged in. */
export const meQuery = { queryKey: ["me"], queryFn: () => get<Me>("/me"), staleTime: Infinity };

const RANK: Record<Level, number> = { read: 0, triage: 1, full: 2 };

/**
 * Whether the person reaches `need`. A control the server would refuse is
 * disabled, and the server decides: "Roles" in docs/design.md.
 */
export function reaches(have: Level | undefined, need: Level): boolean {
  return have !== undefined && RANK[have] >= RANK[need];
}

/** The level of the person logged in, or undefined until `/me` answers. */
export function useLevel(): Level | undefined {
  return useQuery(meQuery).data?.level;
}
