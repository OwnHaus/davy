// The waterfall of one trace, there only with --unstable-traces. Every string
// in a span came from an SDK, so each passes through `shown` before React
// renders it as text.

import { useQuery } from "@tanstack/react-query";
import { Link, getRouteApi, useNavigate } from "@tanstack/react-router";
import { type CSSProperties, useEffect, useState } from "react";
import { get, query } from "../api/client";
import { meQuery } from "../api/me";
import type { JsonValue, LogLine, SpanPage, SpanRow, TraceError, TracePage } from "../api/types";
import { cutText } from "../lib/cold";
import { useKeys } from "../lib/keys";
import { useSettled } from "../lib/live";
import { plural, shown } from "../lib/text";
import { clock, stamp } from "../lib/time";
import { CopyButton } from "../parts/Event";
import { LogRowView, sameness, type LogRow } from "../parts/LogRows";
import { Level } from "../parts/Marks";
import { NotFound, Shell, type KeyHint } from "./Shell";
import "../trace.css";

const route = getRouteApi("/traces/$id");

const KEYS: KeyHint[] = [
  ["j", "k", "next, previous span"],
  ["Esc", null, "close the span"],
];

/** How long, in milliseconds: `0.4 ms`, `30 ms`, `1.84 s`, `2m 5s`. */
export function took(ms: number): string {
  if (ms < 10) return `${Number(ms.toFixed(ms < 1 ? 2 : 1))} ms`;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${Number((ms / 1000).toFixed(ms < 10_000 ? 2 : 1))} s`;
  const s = Math.round(ms / 1000);
  return `${Math.floor(s / 60)}m ${s % 60}s`;
}

/** A tick step of 1, 2 or 5 times a power of ten, so `length` holds 3 to 6 of them. */
function tickStep(length: number): number {
  const rough = length / 5;
  const power = 10 ** Math.floor(Math.log10(rough));
  return [1, 2, 5, 10].map((m) => m * power).find((s) => s >= rough) ?? power * 10;
}

const startOf = (s: SpanRow) => s.start_ms ?? 0;

export function Trace() {
  const { id } = route.useParams();
  const { at, project, span } = route.useSearch();
  const navigate = useNavigate();
  const me = useQuery(meQuery);
  const on = me.data?.traces === true;
  const view = useQuery({
    queryKey: ["trace", id, at ?? "", project ?? ""],
    queryFn: () => get<TracePage>(`/traces/${encodeURIComponent(id)}${query({ at, project })}`),
    enabled: on,
  });
  const spans = view.data?.spans ?? [];
  const index = spans.findIndex((s) => s.id === span);

  useEffect(() => {
    document.title = `Trace ${id.slice(0, 8)} - Davy`;
  }, [id]);

  const pick = (to: string | undefined) =>
    void navigate({ to: "/traces/$id", params: { id }, search: (s) => ({ ...s, span: to }), replace: true });

  useKeys((e) => {
    const step = e.key === "j" ? 1 : e.key === "k" ? -1 : 0;
    if (step !== 0 && spans.length > 0) {
      const next = spans[index < 0 ? 0 : Math.min(spans.length - 1, Math.max(0, index + step))];
      if (next) {
        pick(next.id);
        document.querySelector<HTMLElement>(`[data-span="${next.id}"]`)?.focus();
      }
    } else if (e.key === "Escape" && span !== undefined) {
      pick(undefined);
    } else return;
    e.preventDefault();
  });

  // Until the server says whether it runs with traces, nothing; without
  // them, the page that is not there, as in 0.5.2.
  if (!me.data) return null;
  if (!on) return <NotFound />;

  const crumb = (
    <>
      <span className="sep" aria-hidden="true" />
      <b>Trace {id.slice(0, 8)}</b>
    </>
  );
  return (
    <Shell crumb={crumb} keys={KEYS} note="Times are UTC" inspector={false}>
      <main className="page" id="vtrace" aria-label={`Trace ${id}`} aria-busy={view.isFetching}>
        {view.error ? (
          <p className="none">{view.error.message}</p>
        ) : !view.data ? (
          <p className="none">Loading trace {id}</p>
        ) : (
          <Body t={view.data} span={span} index={index} at={at} project={project} onPick={pick} />
        )}
      </main>
    </Shell>
  );
}

type BodyProps = {
  t: TracePage;
  span: string | undefined;
  index: number;
  at: string | undefined;
  project: string | undefined;
  onPick: (id: string | undefined) => void;
};

function Body({ t, span, index, at, project, onPick }: BodyProps) {
  const root = t.spans[0];
  const length = Math.max(0, ...t.spans.map((s) => startOf(s) + s.duration_ms));
  const failed = t.spans.filter((s) => s.status === "error").length;
  const owners = [...new Set(t.spans.map((s) => s.project).filter((p): p is string => p !== undefined))];
  return (
    <>
      <header className="ihead">
        <div>
          <div className="tags">
            {failed > 0 ? <Level level="error" /> : null}
            <span className="hint">
              {t.total.toLocaleString("en-US")} {plural(t.total, "span")}
              {failed > 0 ? `, ${failed} failed` : ""}
            </span>
          </div>
          <h1>{root ? shown(root.name) : `Trace ${t.trace_id}`}</h1>
          <div className="sub">
            <span className="tid">
              <span className="mono">{t.trace_id}</span>
              <CopyButton text={t.trace_id} label="trace id" />
            </span>
            {t.start !== null ? <span className="mono">{stamp(t.start)}</span> : null}
            {root ? <span>lasted {took(length)}</span> : null}
            {owners.length > 0 ? <span>{owners.map(shown).join(", ")}</span> : null}
          </div>
        </div>
      </header>
      <Notes t={t} at={at} />
      {t.spans.length === 0 ? null : (
        <div className="trgrid">
          <Waterfall spans={t.spans} length={length} span={span} onPick={onPick} />
          <SpanPanel
            trace={t.trace_id}
            row={index < 0 ? undefined : t.spans[index]}
            at={at ?? t.start ?? undefined}
            project={project}
            errors={t.errors}
            has={(s) => t.spans.some((r) => r.id === s)}
            onPick={onPick}
          />
        </div>
      )}
      {t.truncated ? <Slowest rows={t.truncated.slowest} rest={t.truncated.spans - t.spans.length} /> : null}
      <Errors errors={t.errors} spans={t.spans} onPick={onPick} />
      <Logs t={t} />
    </>
  );
}

/** What the read could not show: spans past 500, a read cut short, files left out. */
function Notes({ t, at }: { t: TracePage; at: string | undefined }) {
  const notes: string[] = [];
  if (t.spans.length === 0) {
    notes.push(
      at === undefined
        ? "No span of this trace was found. It may be older than the trace retention, or not sent yet. A link with the time of the trace reads from that day."
        : "No span of this trace was found near that time. It may be older than the trace retention, or not sent yet.",
    );
  }
  if (t.truncated) {
    notes.push(
      `The trace has ${t.total.toLocaleString("en-US")} spans. These are the ${t.spans.length} that started first; the slowest of the other ${(t.total - t.spans.length).toLocaleString("en-US")} are listed below the waterfall.`,
    );
  }
  if (t.unscanned_to !== null) {
    notes.push(`The read stopped before it was done, so spans that end up to ${stamp(t.unscanned_to)} may be missing.`);
  }
  if (t.left_out > 0) {
    notes.push(
      `${t.left_out} cold ${plural(t.left_out, "file or block", "files or blocks")} that may hold spans of this trace failed a check and ${plural(t.left_out, "was", "were")} left out, so spans may be missing anywhere. davy doctor names them.`,
    );
  }
  if (notes.length === 0) return null;
  return (
    <div className="tnotes" role="note">
      {notes.map((n) => (
        <p key={n}>{n}</p>
      ))}
    </div>
  );
}

function Waterfall({ spans, length, span, onPick }: { spans: SpanRow[]; length: number; span: string | undefined; onPick: (id: string | undefined) => void }) {
  const step = tickStep(length || 1);
  const ticks = Array.from({ length: Math.floor((length || 1) / step) + 1 }, (_, i) => i * step);
  const pct = (ms: number) => (length > 0 ? (ms / length) * 100 : 0);
  const grid = { "--tick": `${pct(step)}%` } as CSSProperties;
  return (
    <section className="sec wfall" aria-label="Spans">
      <h3>
        Spans<span>{took(length)} from the first start to the last end</span>
      </h3>
      <div className="whead" aria-hidden="true">
        <span>Span</span>
        <span className="wtrack wticks">
          {ticks
            .filter((ms) => pct(ms) <= 90)
            .map((ms) => (
              <span key={ms} className="wtick" style={{ left: `${pct(ms)}%` }}>
                {ms === 0 ? "0" : took(ms)}
              </span>
            ))}
        </span>
        <span className="wd">Duration</span>
      </div>
      <ol className="wrows" style={grid}>
        {spans.map((s) => (
          <WaterfallRow key={s.id} s={s} open={s.id === span} left={pct(startOf(s))} width={pct(s.duration_ms)} onPick={onPick} />
        ))}
      </ol>
    </section>
  );
}

type RowProps = { s: SpanRow; open: boolean; left: number; width: number; onPick: (id: string | undefined) => void };

function WaterfallRow({ s, open, left, width, onPick }: RowProps) {
  const failed = s.status === "error";
  const owner = s.service ?? s.project;
  const depth = s.depth ?? 0;
  // The row is named by its own words, so what is seen is what is heard; the
  // hidden parts add the owner of a child span, the depth and the start.
  return (
    <li className={open ? "cur" : undefined}>
      <button type="button" className="wrow" data-span={s.id} aria-pressed={open} onClick={() => onPick(open ? undefined : s.id)}>
        <span className="wn" style={{ paddingLeft: `${Math.min(depth, 16) * 14}px` }}>
          <span className={s.segment ? "nm entry" : "nm"}>{shown(s.name)}</span>
          {owner === undefined ? null : s.segment ? (
            <span className="ow">
              <span className="sr-only">, </span>
              {shown(owner)}
            </span>
          ) : (
            <span className="sr-only">, {shown(owner)}</span>
          )}
          {failed ? (
            <>
              <span className="sr-only">, </span>
              <Level level="error" />
            </>
          ) : null}
        </span>
        <span className="wtrack">
          <span className="sr-only">{`, level ${depth + 1}, starts at +${took(startOf(s))}, lasts `}</span>
          <span className={failed ? "wbar err" : "wbar"} style={{ left: `${Math.min(left, 99.5)}%`, width: `max(2px, ${width}%)` }} />
        </span>
        <span className="wd mono">{took(s.duration_ms)}</span>
      </button>
    </li>
  );
}

type PanelProps = {
  trace: string;
  row: SpanRow | undefined;
  at: string | undefined;
  project: string | undefined;
  errors: TraceError[];
  /** Whether a span is in the waterfall, so its parent can be opened. */
  has: (span: string) => boolean;
  onPick: (id: string | undefined) => void;
};

/** The span under the cursor: what the row knows at once, every attribute once j rests. */
function SpanPanel({ trace, row, at, project, errors, has, onPick }: PanelProps) {
  const id = useSettled(row?.id, 120);
  const full = useQuery({
    queryKey: ["span", trace, id ?? "", project ?? ""],
    queryFn: () => get<SpanPage>(`/traces/${trace}/spans/${id ?? ""}${query({ at, project })}`),
    enabled: id !== undefined,
    staleTime: Infinity,
  });
  if (!row) {
    return (
      <aside className="panel spanp" aria-label="Selected span">
        <p className="none">Pick a span to read its attributes. j and k move through the spans, Esc closes.</p>
      </aside>
    );
  }
  const shownSpan = id === row.id && full.data ? full.data.span : row;
  const failed = errors.filter((e) => e.span === row.id);
  const attrs = Object.entries(shownSpan.attributes ?? {});
  return (
    <aside className="panel spanp" aria-label={`Span ${shown(row.name)}`}>
      <div className="meta">
        {row.status === "error" ? <Level level="error" /> : <span className="hint">{row.status === "ok" ? "ok" : "status not set"}</span>}
        <span className="hint">{row.kind}</span>
      </div>
      <h2>{shown(row.name)}</h2>
      <dl className="kv">
        {row.service !== undefined ? <Pair label="Service" value={shown(row.service)} /> : null}
        {shownSpan.project !== undefined ? <Pair label="Project" value={shown(shownSpan.project)} /> : null}
        {row.op !== undefined ? <Pair label="Operation" value={shown(row.op)} mono /> : null}
        <Pair label="Starts" value={`+${took(startOf(row))}`} mono />
        <Pair label="Lasts" value={took(row.duration_ms)} mono />
        {shownSpan.end !== undefined ? <Pair label="Ended" value={stamp(shownSpan.end)} mono /> : null}
        <dt>Span id</dt>
        <dd>
          <span className="mono">{row.id}</span>
          <CopyButton text={row.id} label="span id" />
        </dd>
        {row.parent !== undefined ? (
          <>
            <dt>Parent</dt>
            <dd>
              {has(row.parent) ? (
                <button type="button" className="tl mono" onClick={() => onPick(row.parent)}>
                  {row.parent}
                </button>
              ) : (
                <span className="mono">{row.parent}</span>
              )}
            </dd>
          </>
        ) : null}
      </dl>
      {failed.length > 0 ? (
        <div className="sect">
          <h3>Errors in this span</h3>
          {failed.map((e) => (
            <ErrorLink key={e.id} e={e} />
          ))}
        </div>
      ) : null}
      <div className="sect">
        <h3>
          Attributes<span>{attrs.length}</span>
        </h3>
        {attrs.length > 0 ? (
          <dl className="kv tonal">
            {attrs.map(([k, v]) => (
              <Pair key={k} label={shown(k)} value={shown(valueText(v))} mono />
            ))}
          </dl>
        ) : (
          <p className="none">{id !== row.id || full.isPending ? "Loading" : full.error ? full.error.message : "This span has no attributes."}</p>
        )}
      </div>
    </aside>
  );
}

const valueText = (v: JsonValue) => (typeof v === "string" ? v : JSON.stringify(v));

function Pair({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  // Attribute keys are dotted names; they wrap after a dot or an underscore,
  // not in the middle of a word.
  const parts = label.split(/(?<=[._])/);
  return (
    <>
      <dt>{parts.flatMap((part, i) => (i === 0 ? [part] : [<wbr key={i} />, part]))}</dt>
      <dd className={mono ? "mono" : undefined}>{value}</dd>
    </>
  );
}

function ErrorLink({ e }: { e: TraceError }) {
  return (
    <Link className="tl" to="/issues/$id" params={{ id: String(e.issue) }} search={{ event: e.id }}>
      {shown(e.title)}
    </Link>
  );
}

/** The slowest spans past the 500 shown, which the page names but cannot open. */
function Slowest({ rows, rest }: { rows: SpanRow[]; rest: number }) {
  return (
    <section className="sec">
      <h3>
        Slowest of the other spans<span>{rows.length} of {rest.toLocaleString("en-US")}</span>
      </h3>
      <div className="rowlist">
        {rows.map((s) => (
          <div key={s.id} className="rl sl">
            <span className="t">+{took(startOf(s))}</span>
            <span className="m">
              {shown(s.name)}
              {s.status === "error" ? <Level level="error" /> : null}
            </span>
            <span className="c">{s.service === undefined ? "" : shown(s.service)}</span>
            <span className="t r">{took(s.duration_ms)}</span>
          </div>
        ))}
      </div>
    </section>
  );
}

function Errors({ errors, spans, onPick }: { errors: TraceError[]; spans: SpanRow[]; onPick: (id: string | undefined) => void }) {
  const known = new Set(spans.map((s) => s.id));
  return (
    <section className="sec">
      <h3>
        Errors<span>{errors.length === 0 ? "none" : `${errors.length}${errors.length === 20 ? ", the first 20" : ""}`}</span>
      </h3>
      {errors.length === 0 ? (
        <div className="none">No error event of this trace.</div>
      ) : (
        <div className="rowlist">
          {errors.map((e) => (
            <div key={e.id} className="rl er">
              <span className="t">{clock(e.at)}</span>
              <span className="m">
                <ErrorLink e={e} />
              </span>
              <span className="c">{e.project === undefined ? "" : shown(e.project)}</span>
              <span>
                {e.span !== undefined && known.has(e.span) ? (
                  <button type="button" className="tl" onClick={() => onPick(e.span)}>
                    Show span
                  </button>
                ) : null}
              </span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}

function Logs({ t }: { t: TracePage }) {
  const navigate = useNavigate();
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  const rows: LogRow[] = t.logs.map((l: LogLine, k) => ({ ...l, key: `${sameness(l)}|${k}`, fresh: false }));
  const owners = new Set(t.logs.map((l) => l.project)).size > 1;
  const stopped = cutText(t.logs_cut, "The read of the logs");
  const q = `trace_id:${t.trace_id}`;
  const range = t.logs_from !== null && t.logs_to !== null ? { from: t.logs_from, to: t.logs_to } : {};
  const toggle = (key: string) =>
    setOpen((o) => {
      const n = new Set(o);
      if (!n.delete(key)) n.add(key);
      return n;
    });
  return (
    <section className="sec">
      <h3>
        Logs<span>{t.logs.length === 100 ? "the first 100 with this trace id" : `${t.logs.length} with this trace id`}</span>
        <Link className="link" to="/logs" search={{ q, ...range }}>
          Search them in Logs
        </Link>
      </h3>
      {stopped ? <div className="none">{stopped}</div> : null}
      {rows.length === 0 ? (
        <div className="none">No log with this trace id from an hour before the trace to an hour after it.</div>
      ) : (
        <ul className="lrows" aria-label="Logs of the trace">
          {rows.map((r) => (
            <LogRowView
              key={r.key}
              row={r}
              cur={false}
              open={open.has(r.key)}
              project={owners}
              days={false}
              onToggle={toggle}
              onFilter={(term) => void navigate({ to: "/logs", search: { q: `${q} ${term}`, ...range } })}
            />
          ))}
        </ul>
      )}
    </section>
  );
}
