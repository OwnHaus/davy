import { useQuery } from "@tanstack/react-query";
import { get } from "./client";
import type { Me } from "./types";

/** The person logged in, and whether this server runs with traces. */
export const meQuery = { queryKey: ["me"], queryFn: () => get<Me>("/me"), staleTime: Infinity };

/** Whether trace ids link to the trace page: only under `--unstable-traces`. */
export const useTraces = () => useQuery(meQuery).data?.traces === true;
