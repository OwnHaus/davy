// A calendar of what a server accepted per UTC day: a column per week, a row
// per weekday from Monday, the darker the busier. The step is the day's share
// of the busiest day shown, so the calendar reads the same on a quiet server
// and a loud one; the legend says what the top step is. Pointer and keys read
// a day, out loud too.

import { useState, type KeyboardEvent } from "react";
import type { UsageDays } from "../api/types";
import { plural } from "../lib/text";
import { dayLabel } from "./StackedArea";

const WEEKDAYS = ["Mon", "", "Wed", "", "Fri", "", ""];
const count = (n: number) => n.toLocaleString("en-US");

/** The weekday of the UTC day `2026-12-14`, 0 for Monday. */
const weekday = (iso: string) => (new Date(`${iso}T00:00:00Z`).getUTCDay() + 6) % 7;

/** Step 1 to 5 of `n` against the busiest day `max`, or 0 for a day with nothing. */
export const step = (n: number, max: number) => (n <= 0 || max <= 0 ? 0 : Math.min(5, Math.ceil((n * 5) / max)));

type Cell = { day: string; col: number; row: number; n: number; filtered: number; discarded: number; refused: number };

/** Every project and Other summed per day. */
function cells(d: UsageDays): Cell[] {
  const each = [...d.projects, ...(d.other ? [d.other] : [])];
  const sum = (pick: (p: (typeof each)[number]) => number[], i: number) => each.reduce((t, p) => t + (pick(p)[i] ?? 0), 0);
  const first = d.days[0] ? weekday(d.days[0]) : 0;
  return d.days.map((day, i) => ({
    day,
    col: Math.floor((i + first) / 7),
    row: (i + first) % 7,
    n: sum((p) => p.accepted, i),
    filtered: sum((p) => p.filtered, i),
    discarded: sum((p) => p.discarded, i),
    refused: sum((p) => p.refused, i),
  }));
}

const SIZE = 20;
const GAP = 5;
const LEFT = 34;
const TOP = 18;

export function Activity({ data }: { data: UsageDays }) {
  const [at, setAt] = useState<number | null>(null);
  const all = cells(data);
  if (all.length === 0) return <p className="none">No days yet.</p>;
  const max = Math.max(...all.map((c) => c.n));
  const cols = (all.at(-1)?.col ?? 0) + 1;
  const x = (c: Cell) => LEFT + c.col * (SIZE + GAP);
  const y = (c: Cell) => TOP + c.row * (SIZE + GAP);
  const onKey = (e: KeyboardEvent) => {
    const from = at ?? all.length - 1;
    const to = { ArrowLeft: from - 7, ArrowRight: from + 7, ArrowUp: from - 1, ArrowDown: from + 1, Home: 0, End: all.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    setAt(Math.max(0, Math.min(all.length - 1, to)));
  };
  const picked = at === null ? undefined : all[at];
  // A month is named above the first column it starts in.
  const months = all.filter((c, i) => i === 0 || c.day.slice(5, 7) !== all[i - 1]?.day.slice(5, 7));
  return (
    <>
      <div className="act">
        <svg
          width={LEFT + cols * (SIZE + GAP) - GAP}
          height={TOP + 7 * (SIZE + GAP) - GAP}
          role="group"
          tabIndex={0}
          aria-label={`Records accepted per day, ${dayLabel(all[0]?.day ?? "")} to ${dayLabel(all.at(-1)?.day ?? "")} UTC, at most ${count(max)} in a day. The arrow keys pick a day, left and right a week.`}
          onKeyDown={onKey}
          onFocus={(e) => {
            if (e.currentTarget.matches(":focus-visible")) setAt((a) => a ?? all.length - 1);
          }}
          onBlur={() => setAt(null)}
        >
          <g aria-hidden="true">
            {WEEKDAYS.map((w, r) =>
              w ? (
                <text key={w} x={0} y={TOP + r * (SIZE + GAP) + SIZE - 3}>
                  {w}
                </text>
              ) : null,
            )}
            {months.map((c) => (
              <text key={c.day} x={x(c)} y={10}>
                {dayLabel(c.day).split(" ")[0]}
              </text>
            ))}
            {all.map((c, i) => (
              <rect
                key={c.day}
                className={`sq a${step(c.n, max)}${at === i ? " on" : ""}`}
                x={x(c)}
                y={y(c)}
                width={SIZE}
                height={SIZE}
                rx={4}
                onPointerEnter={() => setAt(i)}
                onPointerLeave={() => setAt(null)}
              />
            ))}
          </g>
        </svg>
      </div>
      <p className={picked ? "aread" : "aread idle"} aria-live="polite" aria-atomic="true">
        {picked ? <Day c={picked} today={at === all.length - 1} /> : "Point at a day, or focus the calendar and use the arrow keys, to read it here."}
      </p>
      <div className="alegend" aria-hidden="true">
        <span>none</span>
        <svg width={5 * (SIZE + 4) - 4} height={SIZE}>
          {[1, 2, 3, 4, 5].map((k) => (
            <rect key={k} className={`sq a${k}`} x={(k - 1) * (SIZE + 4)} y={0} width={SIZE} height={SIZE} rx={4} />
          ))}
        </svg>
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
