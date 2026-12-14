// The disk forecast as a line: used bytes now and over the next 90 days
// against the limit Davy keeps free. The line is dashed because it is a
// projection, and it is the one the forecast finds `days_left` on, so it
// meets the limit on the day the page says. Pointer and arrow keys read a
// day, out loud too. The axis does not start at zero: the climb is small
// next to the disk, and the labels give the sizes.

import { useRef, useState, type KeyboardEvent, type PointerEvent } from "react";
import type { Disk } from "../api/usage";
import { bytes, plural } from "../lib/text";
import { useWidth } from "./Histogram";
import { dayLabel } from "./StackedArea";

const HEIGHT = 220;
const TOP = 16;
const BOTTOM = 24;
const LEFT = 64;
const RIGHT = 12;
const DAY = 86_400_000;

/** The UTC day `i` days from today, as `2026-12-14`. */
const dayAt = (i: number) => new Date(Math.floor(Date.now() / DAY) * DAY + i * DAY).toISOString().slice(0, 10);

/** Round steps of 1, 2 or 5 times a power of 10 that cover `lo` to `hi`. */
function scale(lo: number, hi: number): number[] {
  const rough = Math.max(1, hi - lo) / 4;
  const power = 10 ** Math.floor(Math.log10(rough));
  const step = ([1, 2, 5, 10].find((k) => k * power >= rough) ?? 10) * power;
  const out: number[] = [];
  for (let t = Math.floor(lo / step) * step; t < hi + step; t += step) out.push(t);
  return out;
}

export function Forecast({ disk }: { disk: Disk }) {
  const curve = disk.curve;
  const [box, width] = useWidth();
  const svg = useRef<SVGSVGElement>(null);
  const [at, setAt] = useState<number | null>(null);
  if (!curve || curve.length < 2) return null;

  const n = curve.length;
  // What may be used before the share of the disk Davy keeps free.
  const limit = disk.total - disk.headroom;
  const top = Math.max(limit, ...curve);
  const bottom = Math.min(limit, ...curve);
  const room = Math.max(top - bottom, top * 0.02);
  const grid = scale(Math.max(0, bottom - room * 0.2), top + room * 0.1);
  const lo = grid[0] ?? 0;
  const hi = grid.at(-1) || 1;
  const plotW = Math.max(1, width - LEFT - RIGHT);
  const plotH = HEIGHT - TOP - BOTTOM;
  const x = (i: number) => LEFT + (i * plotW) / (n - 1);
  const y = (v: number) => TOP + plotH - ((v - lo) / (hi - lo)) * plotH;
  const path = curve.map((v, i) => `${i ? "L" : "M"}${x(i).toFixed(1)},${y(v).toFixed(1)}`).join("");
  const full = disk.days_left !== null && disk.days_left < n ? disk.days_left : null;
  const flat = curve.at(-1) === curve.at(-2);
  const index = (clientX: number) => {
    const left = svg.current?.getBoundingClientRect().left ?? 0;
    return Math.max(0, Math.min(n - 1, Math.round(((clientX - left - LEFT) / plotW) * (n - 1))));
  };
  const onKey = (e: KeyboardEvent) => {
    const from = at ?? 0;
    const to = { ArrowLeft: from - 1, ArrowRight: from + 1, Home: 0, End: n - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    setAt(Math.max(0, Math.min(n - 1, to)));
  };
  const labels = [0, 30, 60, 90].filter((i) => i < n);
  const reach = full === null ? "staying under it" : full === 0 ? "at it today" : `reaching it in ${full} ${plural(full, "day")}`;
  return (
    <>
      <div className="fcast" ref={box}>
        {width > 0 ? (
          <svg
            ref={svg}
            width={width}
            height={HEIGHT}
            role="group"
            tabIndex={0}
            aria-label={`Disk used over the next ${n - 1} days against the limit of ${bytes(limit)}, ${reach}. The left and right arrow keys pick a day, Home and End the first and the last.`}
            onPointerMove={(e: PointerEvent<SVGSVGElement>) => setAt(index(e.clientX))}
            onPointerLeave={(e) => {
              if (!e.currentTarget.matches(":focus-visible")) setAt(null);
            }}
            onKeyDown={onKey}
            onFocus={(e) => {
              if (e.currentTarget.matches(":focus-visible")) setAt((a) => a ?? 0);
            }}
            onBlur={() => setAt(null)}
          >
            <g aria-hidden="true">
              {grid.map((t) => (
                <g key={t}>
                  <rect className={t === lo ? "base" : "gl"} x={LEFT} y={Math.round(y(t))} width={plotW} height={1} rx={0.5} />
                  <text x={LEFT - 8} y={y(t) + 4} textAnchor="end">
                    {bytes(t)}
                  </text>
                </g>
              ))}
              <rect className="limit" x={LEFT} y={Math.round(y(limit)) - 1} width={plotW} height={2} rx={1} />
              <text className="lim" x={LEFT + 4} y={y(limit) - 7}>
                limit {bytes(limit)}
              </text>
              <path className="proj" d={path} />
              {flat && disk.steady_state !== null ? (
                <text className="lim" x={x(n - 1)} y={y(curve[n - 1] ?? 0) - 9} textAnchor="end">
                  steady state {bytes(disk.steady_state)}
                </text>
              ) : null}
              <circle className="now" cx={x(0)} cy={y(curve[0] ?? 0)} r={4.5} />
              {full !== null ? (
                <>
                  <circle className="hit" cx={x(full)} cy={y(limit)} r={4.5} />
                  <text className="lim" x={x(full) + 9} y={y(limit) + 16}>
                    {full === 0 ? "full today" : `full on ${dayLabel(disk.full_on ?? dayAt(full))}`}
                  </text>
                </>
              ) : null}
              {labels.map((i) => (
                <text key={i} x={x(i)} y={HEIGHT - 6} textAnchor={i === 0 ? "start" : i === n - 1 ? "end" : "middle"}>
                  {i === 0 ? "today" : dayLabel(dayAt(i))}
                </text>
              ))}
              {at !== null ? (
                <>
                  <rect className="cross" x={x(at) - 0.5} y={TOP} width={1} height={plotH} rx={0.5} />
                  <circle className="dot" cx={x(at)} cy={y(curve[at] ?? 0)} r={4} />
                </>
              ) : null}
            </g>
          </svg>
        ) : null}
      </div>
      <p className={at === null ? "fread idle" : "fread"} aria-live="polite" aria-atomic="true">
        {at === null ? "Point at a day, or focus the chart and use the arrow keys, to read it here." : <Day at={at} used={curve[at] ?? 0} limit={limit} />}
      </p>
      {disk.worst_case ? <p className="hint">A worst case: projects keep logs for different days, so the line takes all logs as kept as long as the longest.</p> : null}
    </>
  );
}

function Day({ at, used, limit }: { at: number; used: number; limit: number }) {
  const left = limit - used;
  const day = at === 0 ? "Today" : `${dayLabel(dayAt(at))} UTC, in ${at} ${plural(at, "day")}`;
  return (
    <span className="sday">
      {day}: <b>{bytes(used)}</b> used, {left > 0 ? `${bytes(left)} to the limit` : "at the limit"}.
    </span>
  );
}
