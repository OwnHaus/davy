// The last 14 weeks of an issue, a square per UTC day. The step follows the
// log of the count against the busiest day, so a day of 100,000 events
// leaves a day of 10 visible. The page's readout shows a day under the
// pointer or the keys, a live region says it, and a hidden table holds all
// 98.

import { useState } from "react";
import type { IssueDay, IssueView } from "../api/types";
import { plural, shown } from "../lib/text";
import { stamp } from "../lib/time";
import { Calendar, Square, dayOf } from "./Calendar";
import { hideReadout, readout } from "./HeatStrip";

const DAY = 86_400_000;
const count = (n: number) => n.toLocaleString("en-US");

/** Step 1 to 5 of `n` by its log against the busiest day `max`, 0 for none. */
export const logStep = (n: number, max: number) =>
  n <= 0 || max <= 0 ? 0 : Math.max(1, Math.min(5, Math.ceil((5 * Math.log1p(n)) / Math.log1p(max))));

/** Each step `max` reaches, with the least count that takes it. */
export function legend(max: number): [number, number][] {
  const out: [number, number][] = [];
  for (let k = 1; k <= 5; k++) {
    // The steps rise with the count, so the least count of a step is found
    // by halving, which agrees with logStep where floats round.
    let lo = 1;
    let hi = max;
    while (lo < hi) {
      const mid = Math.floor((lo + hi) / 2);
      if (logStep(mid, max) >= k) hi = mid;
      else lo = mid + 1;
    }
    if (max > 0 && logStep(lo, max) === k) out.push([k, lo]);
  }
  return out;
}

type Day = IssueDay & { day: string; gone: boolean; today: boolean };

function daysOf(view: IssueView): Day[] {
  const from = Date.parse(view.days_from);
  const kept = view.kept_from === null ? null : Date.parse(view.kept_from);
  return view.days.map((d, i) => ({
    ...d,
    day: new Date(from + i * DAY).toISOString().slice(0, 10),
    // A late event can still count on a day before retention, so only an
    // empty day reads as outside it.
    gone: kept !== null && d.count === 0 && from + (i + 1) * DAY <= kept,
    today: i === view.days.length - 1,
  }));
}

/** What follows a day's count. */
const also = (d: Day) =>
  d.gone
    ? ", outside retention"
    : `${d.count === 0 ? "" : d.release === null ? ", no release" : `, most in ${shown(d.release)}`}${d.today ? ", today so far" : ""}`;

export function IssueDays({ view }: { view: IssueView }) {
  const [at, setAt] = useState<number | null>(null);
  const days = daysOf(view);
  const max = Math.max(0, ...days.map((d) => d.count));
  const total = days.reduce((t, d) => t + d.count, 0);
  const busiest = days.find((d) => d.count === max && max > 0);
  const first = days[0];
  const last = days.at(-1);
  const picked = at === null ? undefined : days[at];
  const pick = (i: number | null, square?: SVGRectElement) => {
    setAt(i);
    if (i !== null && square) readout(square);
    else hideReadout();
  };
  if (!first || !last) return null;
  const range = `${dayOf(first.day)} to ${dayOf(last.day)} UTC`;
  return (
    <div className="panel weeks">
      <h2>
        Last 14 weeks
        <span>
          UTC days, {total ? `${count(total)} ${plural(total, "event")}${busiest ? `, most ${count(max)} on ${dayOf(busiest.day)}` : ""}` : "no events"}
        </span>
      </h2>
      <Calendar
        days={days.map((d) => d.day)}
        steps={days.map((d) => logStep(d.count, max))}
        label={`Events per day, ${range}, at most ${count(max)} in a day. The arrow keys pick a day, left and right a week.`}
        at={at}
        onPick={pick}
        more={(i) => {
          const d = days[i];
          return d ? { className: d.gone ? "gone" : undefined, "data-n": d.count, "data-when": `${dayOf(d.day)} UTC`, "data-also": also(d) } : {};
        }}
      />
      <p className="sr-only" aria-live="polite" aria-atomic="true">
        {picked ? `${dayOf(picked.day)} UTC: ${count(picked.count)} ${plural(picked.count, "event")}${also(picked)}.` : ""}
      </p>
      <div className="alegend dlegend" aria-hidden="true">
        {[[0, 0] as [number, number], ...legend(max)].map(([k, least]) => (
          <span key={k}>
            <svg width={20} height={20}>
              <Square step={k} />
            </svg>
            {k === 0 ? "none" : `${count(least)}+`}
          </span>
        ))}
        {view.kept_from !== null ? (
          <span>
            <svg width={20} height={20}>
              <Square step={0} gone />
            </svg>
            outside retention
          </span>
        ) : null}
      </div>
      {view.kept_from !== null ? <p className="kept">The project's error retention keeps events from {stamp(view.kept_from)}. Events received before it are not kept.</p> : null}
      <table className="sr-only">
        <caption>Events per UTC day, {range}</caption>
        <thead>
          <tr>
            <th scope="col">Day</th>
            <th scope="col">Events</th>
            <th scope="col">Release with the most</th>
          </tr>
        </thead>
        <tbody>
          {days.map((d) => (
            <tr key={d.day}>
              <th scope="row">{dayOf(d.day)}</th>
              <td>{d.gone ? "outside retention" : count(d.count)}</td>
              <td>{d.count === 0 ? "" : d.release === null ? "no release" : shown(d.release)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
