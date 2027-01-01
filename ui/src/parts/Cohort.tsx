// One cohort of a comparison as a card: its errors, sessions and latency,
// and, after the first card, the change of each headline number against
// the baseline card, the first unless a gate names another. The sign and the words carry a change;
// colour only repeats it. Every card holds the same rows, so cards side by
// side line up row for row.

import { Link } from "@tanstack/react-router";
import type { RefObject } from "react";
import type { Cohort as Data } from "../api/types";
import { took } from "../pages/Trace";
import { shown } from "../lib/text";
import { day } from "../lib/time";
import { Distribution } from "./Distribution";

/** What a card needs to know of the whole comparison. */
export type Shared = {
  /** The blocks the dimension reads: errors and sessions, or spans only. */
  full: boolean;
  baseline: Data | undefined;
  edges: number[];
  /** The largest share of a bin in any cohort. */
  top: number;
  cut: { errors: boolean; sessions: boolean; spans: boolean };
  usersCut: boolean;
  /** Every source read keeps none of the window, so nothing could match. */
  noneKept: boolean;
  allSpans: boolean;
  /** Values seen in the window are listed under the builder. */
  listed: boolean;
};

/** No source holds a record of the cohort in the window, as Davy's notes decide it. */
export const nothing = (c: Data) => (c.errors?.events ?? 0) === 0 && (c.sessions?.started ?? 0) === 0 && c.users === undefined && (c.spans?.count ?? 0) === 0;

const count = (n: number) => n.toLocaleString("en-US");
export const decimal = (n: number) => n.toLocaleString("en-US", { maximumFractionDigits: 2 });
const percent = (n: number) => `${decimal(n)}%`;
/** `Dec 14 09:00` of an RFC 3339 hour. */
const hour = (iso: string) => `${day(Date.parse(iso))} ${iso.slice(11, 16)}`;

type Change = { text: string; worse: boolean | null };

const MINUS = "−";
/** `+20`, `−0.5`: the zeros after a decimal point go, those of a whole number stay. */
const signed = (n: number, digits: number) => {
  const fixed = Math.abs(n).toFixed(digits);
  return `${n > 0 ? "+" : MINUS}${fixed.includes(".") ? fixed.replace(/\.?0+$/, "") : fixed}`;
};

/** The change of `now` against `base` in percent of `base`. A larger number is worse when `upWorse`. */
export function relative(now: number | undefined, base: number | undefined, against: string, upWorse = true): Change | null {
  if (now === undefined || base === undefined) return null;
  if (base === 0) return now === 0 ? { text: `same as ${against}`, worse: null } : { text: `none in ${against}`, worse: upWorse };
  const change = ((now - base) / base) * 100;
  const digits = Math.abs(change) < 10 ? 1 : 0;
  if (Number(Math.abs(change).toFixed(digits)) === 0) return { text: `same as ${against}`, worse: null };
  return { text: `${signed(change, digits)}% vs ${against}`, worse: change > 0 === upWorse };
}

/** The change of a percentage in points. */
export function points(now: number | undefined, base: number | undefined, against: string, upWorse: boolean): Change | null {
  if (now === undefined || base === undefined) return null;
  const change = now - base;
  if (Number(Math.abs(change).toFixed(2)) === 0) return { text: `same as ${against}`, worse: null };
  return { text: `${signed(change, 2)} pt vs ${against}`, worse: change > 0 === upWorse };
}

/** The change, in a slot every card holds, the baseline's empty, cut to one line. */
function Delta({ change }: { change: Change | null }) {
  if (!change) return <span className="cmp-d" />;
  const tone = change.worse === null ? "same" : change.worse ? "worse" : "better";
  return (
    <span className={`cmp-d ${tone}`} title={change.text}>
      {change.text}
    </span>
  );
}

/** A number and its change, or the words for why it is missing. */
function Row({ name, value, change }: { name: string; value: string; change?: Change | null | undefined }) {
  return (
    <>
      <dt>{name}</dt>
      <dd>
        <span className="cmp-n" title={value}>
          {value}
        </span>
        <Delta change={change ?? null} />
      </dd>
    </>
  );
}

/** Events per 1,000 sessions, unrounded, or none without sessions. */
const per1k = (c: Data | undefined) => (c?.errors?.per_1k_sessions === undefined || !c.sessions?.started ? undefined : c.errors.events / c.sessions.started);

type Props = { c: Data; index: number; shared: Shared; head?: RefObject<HTMLHeadingElement | null> | undefined };

export function CohortCard({ c, index, shared, head }: Props) {
  const id = `cmp-c${index}`;
  const isBase = c === shared.baseline;
  const base = isBase ? undefined : shared.baseline;
  const against = base ? shown(base.value) : "";
  const empty = nothing(c);
  const rows = shared.full ? 4 : 2;
  return (
    <section className="cmp-card" aria-labelledby={id} style={{ gridRow: `span ${rows}` }}>
      <header className="cmp-head">
        <h2 id={id} ref={head} tabIndex={-1} title={c.value}>
          {shown(c.value)}
        </h2>
        <p className="cmp-sub">
          {isBase ? "Baseline. " : null}
          {c.seen ? `Seen ${hour(c.seen.from)} to ${hour(c.seen.to)} UTC` : shared.full ? "Not seen in errors or sessions" : null}
        </p>
      </header>
      {empty ? (
        <Empty shared={shared} rows={rows - 1} />
      ) : (
        <>
          {shared.full ? <Errors c={c} base={base} against={against} cut={shared.cut.errors} /> : null}
          {shared.full ? <Sessions c={c} base={base} against={against} cut={shared.cut.sessions} usersCut={shared.usersCut} /> : null}
          <Latency c={c} base={base} against={against} shared={shared} />
        </>
      )}
    </section>
  );
}

/**
 * Why a cohort matched nothing, as the server's note says it: no source keeps
 * the window, a budget cut the read, or the value is not in the window.
 */
function Empty({ shared, rows }: { shared: Shared; rows: number }) {
  const style = { gridRow: `span ${rows}` };
  if (shared.noneKept) {
    return (
      <div className="cmp-empty" style={style}>
        <p>Nothing kept of this window.</p>
        <p>Retention deleted what is older, so no value can match here. A later window reads what is kept.</p>
      </div>
    );
  }
  const cut = shared.cut.errors || shared.cut.sessions || shared.cut.spans || shared.usersCut;
  return (
    <div className="cmp-empty" style={style}>
      <p>{cut ? "Nothing in what was read of this window." : "Nothing in this window."}</p>
      <p>
        {cut ? "A budget ran out before the whole window was read, and a shorter window reads it all. " : null}A value matches exactly, case included, so check
        its spelling
        {shared.listed ? (
          <>
            {" "}
            against <a href="#cmp-seen">the values seen in this window</a>
          </>
        ) : null}
        .
      </p>
    </div>
  );
}

type Block = { c: Data; base: Data | undefined; against: string };

/** The words beside a block's name: how much of the window it holds, on one line. */
function Part({ cut, sub }: { cut: boolean; sub: string }) {
  const text = cut ? `${sub}, part of the window` : sub;
  return <span title={text}>{text}</span>;
}

function Errors({ c, base, against, cut }: Block & { cut: boolean }) {
  const e = c.errors;
  const b = base?.errors;
  return (
    <div className="cmp-block">
      <h3>
        Errors <Part cut={cut} sub="events of any level" />
      </h3>
      <dl className="kv cmp-kv">
        <Row name="Events" value={e ? count(e.events) : "none"} />
        <Row name="Errors" value={e ? count(e.errors) : "none"} />
        {/* Every cohort covers the same hours, so the change per hour is that of the events, unrounded. */}
        <Row name="Per hour" value={e ? decimal(e.per_hour) : "none"} change={base && relative(e?.events, b?.events, against)} />
        <Row
          name="Per 1,000 sessions"
          value={e?.per_1k_sessions === undefined ? "no sessions" : decimal(e.per_1k_sessions)}
          change={base && relative(per1k(c), per1k(base), against)}
        />
        <Row name="Issues" value={e ? count(e.issues) : "none"} />
      </dl>
      {e && e.top_issues.length ? (
        <ol className="cmp-issues" aria-label={`Issues with the most events in ${c.value}`}>
          {e.top_issues.slice(0, 3).map((i) => (
            <li key={i.id}>
              <Link to="/issues/$id" params={{ id: String(i.id) }} title={i.title}>
                {shown(i.title)}
              </Link>
              <span className="cmp-meta">
                {count(i.events)} {i.events === 1 ? "event" : "events"}
                {i.only_here ? ", only here" : ""}
              </span>
            </li>
          ))}
        </ol>
      ) : null}
    </div>
  );
}

function Sessions({ c, base, against, cut, usersCut }: Block & { cut: boolean; usersCut: boolean }) {
  const s = c.sessions;
  const b = base?.sessions;
  const u = c.users;
  const missingUsers = usersCut ? "left out" : "none sent";
  return (
    <div className="cmp-block">
      <h3>
        Sessions <Part cut={cut} sub="crash-free" />
      </h3>
      <p className="cmp-big">
        <span className="cmp-n">{s?.crash_free === undefined ? "No sessions" : percent(s.crash_free)}</span>
        <Delta change={base ? points(s?.crash_free, b?.crash_free, against, false) : null} />
      </p>
      <dl className="kv cmp-kv">
        <Row
          name="Errored"
          value={s?.errored_share === undefined ? "none" : percent(s.errored_share)}
          change={base && points(s?.errored_share, b?.errored_share, against, true)}
        />
        <Row name="Started" value={s ? count(s.started) : "none"} />
        <Row name="Users" value={u ? count(u.users) : missingUsers} />
        <Row name="Errored users" value={u ? count(u.errored_users) : missingUsers} />
        <Row name="Crashed users" value={u ? count(u.crashed_users) : missingUsers} />
        <Row
          name="Crash-free users"
          value={u ? percent(u.crash_free_users) : missingUsers}
          change={base && points(u?.crash_free_users, base.users?.crash_free_users, against, false)}
        />
      </dl>
    </div>
  );
}

/** p95 or p99, or why a cohort with spans has none. */
function tail(ms: number | undefined, fewer: number) {
  return ms === undefined ? `fewer than ${fewer} spans` : took(ms);
}

function Latency({ c, base, against, shared }: Block & { shared: Shared }) {
  const s = c.spans;
  const b = base?.spans;
  const kind = shared.allSpans ? "spans" : "entry spans";
  if (!s || s.count === 0) {
    return (
      <div className="cmp-block">
        <h3>
          Latency <Part cut={shared.cut.spans} sub={`no ${kind}`} />
        </h3>
        <p className="none">
          No {kind} in this window. <Link to="/setup">Send traces</Link> to see latency here.
        </p>
      </div>
    );
  }
  return (
    <div className="cmp-block">
      <h3>
        Latency <Part cut={shared.cut.spans} sub={`${count(s.count)} ${s.count === 1 ? kind.slice(0, -1) : kind}`} />
      </h3>
      <dl className="kv cmp-kv">
        <Row name="p50" value={s.p50_ms === undefined ? "none" : took(s.p50_ms)} change={base && relative(s.p50_ms, b?.p50_ms, against)} />
        <Row name="p95" value={tail(s.p95_ms, 20)} change={base && relative(s.p95_ms, b?.p95_ms, against)} />
        <Row name="p99" value={tail(s.p99_ms, 100)} change={base && relative(s.p99_ms, b?.p99_ms, against)} />
        <Row name="Error rate" value={percent(s.error_rate * 100)} change={base && points(s.error_rate * 100, b && b.error_rate * 100, against, true)} />
      </dl>
      {c.bins && shared.edges.length > 1 ? (
        <Distribution value={c.value} edges={shared.edges} bins={c.bins} p50={s.p50_ms} p95={s.p95_ms} top={shared.top} />
      ) : null}
    </div>
  );
}
