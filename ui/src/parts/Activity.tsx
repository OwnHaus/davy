// A calendar of what a server accepted per UTC day: a column per week, a row
// per weekday from Monday, the darker the busier. The step is the day's share
// of the busiest day shown, so the calendar reads the same on a quiet server
// and a loud one; the legend says what the top step is. Pointer and keys read
// a day, out loud too.

import { useState } from "react";
import type { UsageDays } from "../api/types";
import { plural } from "../lib/text";
import { Calendar, Steps } from "./Calendar";
import { dayLabel } from "./StackedArea";

const count = (n: number) => n.toLocaleString("en-US");

/** Step 1 to 5 of `n` against the busiest day `max`, or 0 for a day with nothing. */
export const step = (n: number, max: number) => (n <= 0 || max <= 0 ? 0 : Math.min(5, Math.ceil((n * 5) / max)));

type Cell = { day: string; n: number; filtered: number; discarded: number; refused: number };

/** Every project and Other summed per day. */
function cells(d: UsageDays): Cell[] {
  const each = [...d.projects, ...(d.other ? [d.other] : [])];
  const sum = (pick: (p: (typeof each)[number]) => number[], i: number) => each.reduce((t, p) => t + (pick(p)[i] ?? 0), 0);
  return d.days.map((day, i) => ({
    day,
    n: sum((p) => p.accepted, i),
    filtered: sum((p) => p.filtered, i),
    discarded: sum((p) => p.discarded, i),
    refused: sum((p) => p.refused, i),
  }));
}

export function Activity({ data }: { data: UsageDays }) {
  const [at, setAt] = useState<number | null>(null);
  const all = cells(data);
  if (all.length === 0) return <p className="none">No days yet.</p>;
  const max = Math.max(...all.map((c) => c.n));
  const picked = at === null ? undefined : all[at];
  return (
    <>
      <Calendar
        days={data.days}
        steps={all.map((c) => step(c.n, max))}
        label={`Records accepted per day, ${dayLabel(all[0]?.day ?? "")} to ${dayLabel(all.at(-1)?.day ?? "")} UTC, at most ${count(max)} in a day. The arrow keys pick a day, left and right a week.`}
        at={at}
        onPick={setAt}
      />
      <p className={picked ? "aread" : "aread idle"} aria-live="polite" aria-atomic="true">
        {picked ? <Day c={picked} today={at === all.length - 1} /> : "Point at a day, or focus the calendar and use the arrow keys, to read it here."}
      </p>
      <div className="alegend" aria-hidden="true">
        <span>none</span>
        <Steps />
        <span>{count(max)} a day</span>
      </div>
    </>
  );
}

function Day({ c, today }: { c: Cell; today: boolean }) {
  const more = (
    [
      [c.filtered, "filtered by drop rules"],
      [c.discarded, "discarded"],
      [c.refused, "refused"],
    ] as const
  )
    .filter(([n]) => n > 0)
    .map(([n, what]) => `${count(n)} ${what}`);
  return (
    <span className="sday">
      {dayLabel(c.day)} UTC{today ? ", today so far" : ""}: <b>{count(c.n)}</b> {plural(c.n, "record")} accepted{more.length > 0 ? `, ${more.join(", ")}` : ""}.
    </span>
  );
}
