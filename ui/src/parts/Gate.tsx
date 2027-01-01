// The release gate of a comparison of two releases: one verdict in words,
// and per check the number of the release, the one before it and the limit
// Davy set from it, on a short track. The words carry the result; the
// colour of the track only repeats them.

import type { CompareGate, GateCheck, GateMetric, GateVerdict } from "../api/types";
import { shown } from "../lib/text";

const TITLES: Record<GateVerdict, string> = {
  holding: "Holding",
  worse: "Looks worse: roll back",
  fine: "Looks fine",
};

const NAMES: Record<GateMetric, string> = {
  crash_free: "Crash-free sessions",
  session_errors: "Errors per 1,000 sessions",
  span_error_rate: "Spans that failed",
  p95_ms: "p95 latency",
};

const decimal = (n: number) => n.toLocaleString("en-US", { maximumFractionDigits: 2 });

/** A number of a metric, as the cards show it. */
function value(metric: GateMetric, n: number): string {
  switch (metric) {
    case "crash_free":
      return `${decimal(n)}%`;
    case "span_error_rate":
      return `${decimal(n * 100)}%`;
    case "p95_ms":
      return `${decimal(n)} ms`;
    case "session_errors":
      return decimal(n);
  }
}

/** Where `n` sits on the track, 0 to 100 percent. */
function place(n: number, [lo, hi]: [number, number]): number {
  return Math.min(100, Math.max(0, ((n - lo) / (hi - lo)) * 100));
}

/** The span a track covers: the three numbers and some room on each side. */
function domain(c: GateCheck): [number, number] {
  const all = [c.release, c.baseline, c.limit].filter((n): n is number => n !== undefined);
  const lo = Math.min(...all);
  const hi = Math.max(...all);
  const pad = (hi - lo || Math.abs(hi) || 1) * 0.2;
  return [c.metric === "crash_free" ? lo - pad : Math.max(0, lo - pad), hi + pad];
}

function Row({ c }: { c: GateCheck }) {
  const name = NAMES[c.metric];
  if (c.status === "unread" || c.limit === undefined || c.release === undefined || c.baseline === undefined) {
    return (
      <li className="gate-row unread">
        <span className="gate-name">{name}</span>
        <span className="gate-word">Not judged: too little data</span>
      </li>
    );
  }
  const span = domain(c);
  const limit = place(c.limit, span);
  const low = c.metric === "crash_free";
  const bound = `${low ? "at least" : "at most"} ${value(c.metric, c.limit)}`;
  const word = c.status === "worse" ? "Over the limit" : "Within the limit";
  return (
    <li className={`gate-row ${c.status}`}>
      <span className="gate-name">{name}</span>
      <span className="gate-word">{word}</span>
      <span className="gate-nums">
        {value(c.metric, c.release)} <span className="gate-vs">now, {value(c.metric, c.baseline)} before, limit {bound}</span>
      </span>
      <span className="gate-track" aria-hidden="true">
        <span className="gate-zone" style={low ? { left: 0, width: `${limit}%` } : { left: `${limit}%`, right: 0 }} />
        <span className="gate-line" style={{ left: `${limit}%` }} />
        <span className="gate-dot before" style={{ left: `${place(c.baseline, span)}%` }} />
        <span className="gate-dot now" style={{ left: `${place(c.release, span)}%` }} />
      </span>
    </li>
  );
}

export function Gate({ gate }: { gate: CompareGate }) {
  return (
    <section className={`gate ${gate.verdict}`} aria-labelledby="gate-title">
      <h2 id="gate-title">{TITLES[gate.verdict]}</h2>
      <p className="gate-sub">
        {shown(gate.release)} against {shown(gate.baseline)}, the release before it. {gate.reason}
      </p>
      <ul className="gate-rows">
        {gate.checks.map((c) => (
          <Row key={c.metric} c={c} />
        ))}
      </ul>
      <p className="gate-key">Filled dot: this release. Hollow dot: the one before. Dashed line: the limit.</p>
    </section>
  );
}
