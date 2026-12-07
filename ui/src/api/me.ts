import { get } from "./client";
import type { Me } from "./types";

/** The person logged in. */
export const meQuery = { queryKey: ["me"], queryFn: () => get<Me>("/me"), staleTime: Infinity };
