// The durations of one cohort's spans as bars on the edges every cohort of a
// comparison shares, so the axes of the cards line up and a slower cohort
// sits further right. The edges are log-spaced buckets cut into even runs,
// so each bin takes an equal width, which is a log axis. A bar's height is
// its share of the cohort's spans, on one scale for every card, so cohorts
// of very different sizes compare by shape.

import { took } from "../pages/Trace";
import { useWidth } from "./Histogram";

const HEIGHT = 96;
const LABEL = 12;
const TOP = 30;
const PLOT = 48;
const BASE = TOP + PLOT;

type Props = {
  /** The value of the cohort, for the table's caption. */
  value: string;
  edges: number[];
  bins: number[];
  p50: number | undefined;
  p95: number | undefined;
  /** The largest share of any bin of any cohort, so every card has one scale. */
  top: number;
};

/** Where `ms` lies across `n` equal bins on `edges`, 0 to 1: log within a bin, linear in one from 0. */
export function place(edges: number[], ms: number): number {
  const n = edges.length - 1;
  if (n < 1) return 0;
  for (let i = 0; i < n; i++) {
    const lo = edges[i] ?? 0;
    const hi = edges[i + 1] ?? lo;
    if (ms < hi || i === n - 1) {
      const within = hi <= lo ? 0 : lo <= 0 ? ms / hi : Math.log(Math.max(ms, lo) / lo) / Math.log(hi / lo);
      return (i + Math.min(1, Math.max(0, within))) / n;
    }
  }
  return 1;
}

/** A bar anchored to the baseline with its top corners rounded. */
function bar(x: number, w: number, h: number): string {
  const r = Math.min(2, w / 2, h);
  const y = BASE - h;
  return `M${x},${BASE}V${y + r}Q${x},${y} ${x + r},${y}H${x + w - r}Q${x + w},${y} ${x + w},${y + r}V${BASE}Z`;
}

/** The words for the bins: where the spans start and end, and the median. */
export function described(edges: number[], bins: number[], p50: number | undefined, p95: number | undefined): string {
  const first = bins.findIndex((n) => n > 0);
  const last = bins.length - 1 - [...bins].reverse().findIndex((n) => n > 0);
  if (first < 0) return "No spans in this window";
  const from = took(edges[first] ?? 0);
  const to = took(edges[last + 1] ?? edges[last] ?? 0);
  const median = p50 === undefined ? "" : `, median ${took(p50)}`;
  const tail = p95 === undefined ? "" : `, p95 ${took(p95)}`;
  return `Durations from ${from} to ${to}${median}${tail}`;
}

export function Distribution({ value, edges, bins, p50, p95, top }: Props) {
  const [box, width] = useWidth();
  const count = bins.reduce((a, b) => a + b, 0);
  const n = bins.length;
  const step = n > 0 ? width / n : 0;
  const gap = step > 6 ? 1.5 : step > 3 ? 1 : 0;
  const x = (ms: number) => Math.round(place(edges, ms) * width) + 0.5;
  const marks: [string, number | undefined, string][] = [
    ["p50", p50, "mark"],
    ["p95", p95, "mark tail"],
  ];
  return (
    <div className="dist" ref={box}>
      {width > 0 ? (
        <svg width={width} height={HEIGHT} role="img" aria-label={described(edges, bins, p50, p95)}>
          <line className="axis" x1={0} x2={width} y1={BASE + 0.5} y2={BASE + 0.5} />
          {bins.map((b, i) => {
            if (b === 0 || count === 0 || top === 0) return null;
            const h = Math.max(1, Math.round((b / count / top) * PLOT));
            return <path key={i} className="bin" d={bar(i * step + gap / 2, Math.max(1, step - gap), h)} />;
          })}
          {marks.map(([name, ms, cls], row) =>
            ms === undefined ? null : (
              <g key={name} className={cls}>
                <line x1={x(ms)} x2={x(ms)} y1={LABEL * (row + 1) + 3} y2={BASE} />
                <text x={x(ms)} y={LABEL * (row + 1)} textAnchor={place(edges, ms) > 0.6 ? "end" : "start"} dx={place(edges, ms) > 0.6 ? -3 : 3}>
                  {name} {took(ms)}
                </text>
              </g>
            ),
          )}
          <text className="tick" x={0} y={HEIGHT - 2}>
            {took(edges[0] ?? 0)}
          </text>
          <text className="tick" x={width} y={HEIGHT - 2} textAnchor="end">
            {took(edges[n] ?? 0)}
          </text>
        </svg>
      ) : null}
      <DistributionTable value={value} edges={edges} bins={bins} />
    </div>
  );
}

/**
 * The bins as a table, for screen readers. Empty bins are left out. A table
 * is never narrower than its caption, so the hidden box is a div around it,
 * and a long value cannot widen the card.
 */
function DistributionTable({ value, edges, bins }: { value: string; edges: number[]; bins: number[] }) {
  return (
    <div className="sr-only">
      <table>
        <caption>Spans of {value} per duration</caption>
        <thead>
          <tr>
            <th scope="col">Duration</th>
            <th scope="col">Spans</th>
          </tr>
        </thead>
        <tbody>
          {bins.map((b, i) =>
            b === 0 ? null : (
              <tr key={i}>
                <th scope="row">
                  {took(edges[i] ?? 0)} to {took(edges[i + 1] ?? 0)}
                </th>
                <td>{b.toLocaleString("en-US")}</td>
              </tr>
            ),
          )}
        </tbody>
      </table>
    </div>
  );
}
