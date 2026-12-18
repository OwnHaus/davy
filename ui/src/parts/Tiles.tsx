// Four figures at the top of the usage page, each the last 7 UTC days against
// the 7 before, with a bar per day of the last 14 under it. They read the 90
// days the calendar reads, so they cost no request of their own.

import type { UsageDays } from "../api/types";
import { bytes } from "../lib/text";
import { dayOf } from "./Calendar";

const count = (n: number) => n.toLocaleString("en-US");
const WEEK = 7;
const BARS = 14;
const TRACK = 30;

type Counts = UsageDays["projects"][number];
type Pick = (c: Counts) => number[][];

/** Every project and Other summed per day, for the counts `pick` names. */
function series(d: UsageDays, pick: Pick): number[] {
  const each: Counts[] = [...d.projects, ...(d.other ? [d.other as unknown as Counts] : [])];
  return d.days.map((_, i) => each.reduce((t, c) => t + pick(c).reduce((s, list) => s + (list[i] ?? 0), 0), 0));
}

const TILES: { label: string; what: string; pick: Pick; fmt: (n: number) => string }[] = [
  { label: "Accepted", what: "records accepted", pick: (c) => [c.accepted], fmt: count },
  { label: "Stored", what: "bytes stored", pick: (c) => [c.stored], fmt: bytes },
  { label: "Dropped by rules", what: "records dropped by rules", pick: (c) => [c.filtered, c.discarded], fmt: count },
  { label: "Turned away", what: "items refused or rate limited", pick: (c) => [c.limited, c.refused], fmt: count },
];

/** How the last 7 days stand against the 7 before. */
export function versus(now: number, before: number): string {
  if (now === 0 && before === 0) return "none in 14 days";
  if (before === 0) return "none the week before";
  if (now === before) return "same as the week before";
  const pct = Math.round((Math.abs(now - before) / before) * 100);
  return `${now > before ? "up" : "down"} ${pct < 1 ? "under 1" : count(pct)}% on the week before`;
}

function Bars({ values, days, label, fmt }: { values: number[]; days: string[]; label: string; fmt: (n: number) => string }) {
  const max = Math.max(...values);
  const text = `${label} per day, ${dayOf(days[0]!)} to today: ${values.map(fmt).join(", ")}`;
  return (
    <div className="tbars" role="img" aria-label={text}>
      {values.map((v, i) => {
        // The busiest day fills the track; a day with nothing keeps a stub, so the row stays whole.
        const h = v <= 0 ? 2 : Math.max(3, Math.round((v / max) * TRACK));
        const today = i === BARS - 1;
        return <i key={days[i]} className={`tbar${v <= 0 ? " nil" : ""}${today ? " today" : ""}`} style={{ height: h }} />;
      })}
    </div>
  );
}

export function Tiles({ data }: { data: UsageDays }) {
  if (data.days.length < BARS) return <p className="none">Too few days yet.</p>;
  return (
    <ul className="tiles">
      {TILES.map((t) => {
        const all = series(data, t.pick);
        const last = all.slice(-BARS);
        const week = (from: number, to: number) => all.slice(from, to).reduce((a, b) => a + b, 0);
        const now = week(-WEEK, all.length);
        const before = week(-2 * WEEK, -WEEK);
        return (
          <li key={t.label} className="tile">
            <span className="tlabel">{t.label}</span>
            <b className="tnum">{t.fmt(now)}</b>
            <span className="tdelta">{versus(now, before)}</span>
            <Bars values={last} days={data.days.slice(-BARS)} label={t.what} fmt={t.fmt} />
          </li>
        );
      })}
    </ul>
  );
}
