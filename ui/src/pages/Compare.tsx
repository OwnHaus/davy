// The compare page: 2 to 6 cohorts of one dimension side by side, the first
// as the baseline unless the gate names the other, each a card of its errors, sessions and latency. The URL
// holds the whole comparison and the page reads only the URL, so a link
// shows what its sender saw. Davy answers it as `compare_cohorts` does.

import { useQuery } from "@tanstack/react-query";
import { getRouteApi, useNavigate } from "@tanstack/react-router";
import { useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { Refused, get, query } from "../api/client";
import type { ColdNote, ComparePage, CompareValues, PerSource } from "../api/types";
import { plural, shown } from "../lib/text";
import { day } from "../lib/time";
import { useSettled } from "../lib/live";
import { Gate } from "../parts/Gate";
import { CohortCard, decimal, nothing, type Shared } from "../parts/Cohort";
import { CompareBuilder, draftOf, searchOf, untilOf, type Draft } from "../parts/CompareBuilder";
import { ATTRIBUTES, type CompareSearch } from "../search";
import { Shell, type KeyHint } from "./Shell";
import "../compare.css";

const route = getRouteApi("/compare");

const KEYS: KeyHint[] = [];

type Project = { slug: string };

/** The request of a comparison, each value once per cohort. */
function asked(s: CompareSearch): string {
  const q = new URLSearchParams();
  if (s.project) q.set("project", s.project);
  if (s.dimension) q.set("dimension", s.dimension);
  for (const v of s.value ?? []) q.append("value", v);
  if (s.since) q.set("since", s.since);
  if (s.until) q.set("until", s.until);
  if (s.all === "1") q.set("segment", "false");
  return `/compare?${q.toString()}`;
}

/** `Dec 14 09:00 UTC` of an RFC 3339 time. */
const at = (iso: string) => `${day(Date.parse(iso))} ${iso.slice(11, 16)} UTC`;

/** Errors and sessions are kept per release, environment and project, and nothing else. */
const spansOnly = (dimension: string) => dimension === "service" || dimension.startsWith(ATTRIBUTES);

type Listing = { project: string | undefined; dimension: string; since: string | undefined; until: string | undefined };

/** The values seen in a window, for a dimension that lists them. */
function useValues(l: Listing, wanted: boolean) {
  return useQuery({
    queryKey: ["compare-values", l.project, l.dimension, l.since, l.until],
    queryFn: () => get<CompareValues>(`/compare/values${query(l)}`),
    enabled: wanted && !l.dimension.startsWith(ATTRIBUTES) && l.dimension !== "attributes" && l.project !== "",
    retry: false,
    refetchOnWindowFocus: false,
    staleTime: 60_000,
  });
}

function useCompare(search: CompareSearch, draft: Draft) {
  const projects = useQuery({ queryKey: ["projects"], queryFn: () => get<Project[]>("/projects"), staleTime: 60_000 });
  const page = useQuery({
    queryKey: ["compare", search.project, search.dimension, search.value, search.since, search.until, search.all],
    queryFn: () => get<ComparePage>(asked(search)),
    enabled: search.dimension !== undefined,
    // A refusal stays a refusal, and a 429 shows with Try again rather than asking 10 times.
    retry: false,
    refetchOnWindowFocus: false,
    staleTime: 5 * 60_000,
  });
  // The suggestions follow the draft once it holds still, as each read holds one of the 8 search places.
  const listing: Listing = {
    project: draft.dimension === "project" ? undefined : draft.project,
    dimension: draft.dimension,
    since: draft.since,
    until: untilOf(draft.since, search),
  };
  const settled = useSettled(JSON.stringify(listing), 300);
  const values = useValues(JSON.parse(settled) as Listing, true);
  // The values seen under the cards are those of the comparison shown, read only when a card is empty.
  const shownDimension = search.dimension ?? "";
  const seen = useValues(
    { project: shownDimension === "project" ? undefined : search.project, dimension: shownDimension, since: search.since, until: search.until },
    !!page.data?.cohorts.some(nothing) && !page.data.none_kept,
  );
  return { projects, page, values, seen };
}

export function Compare() {
  const search = route.useSearch();
  const navigate = useNavigate();
  const [draft, setDraft] = useState<Draft>(() => draftOf(search, []));
  // Whether the person changed the draft since the URL last set it.
  const edited = useRef(false);
  const { projects, page, values, seen } = useCompare(search, draft);
  const slugs = useMemo(() => projects.data?.map((p) => p.slug) ?? [], [projects.data]);
  const head = useRef<HTMLHeadingElement>(null);
  const go = useRef<HTMLDivElement>(null);

  useEffect(() => {
    document.title = "Compare - Davy";
  }, []);
  // The URL is the comparison: a new one starts the draft again. The project
  // list arriving fills only a draft without a project, and the two releases
  // Davy picked when Release alone asks with no values fill only a draft the
  // person has not changed.
  const key = JSON.stringify(search);
  const known = useRef(slugs);
  known.current = slugs;
  useEffect(() => {
    edited.current = false;
    setDraft(draftOf(JSON.parse(key) as CompareSearch, known.current));
  }, [key]);
  const first = slugs[0];
  useEffect(() => {
    if (first !== undefined) setDraft((d) => (d.project === "" ? { ...d, project: first } : d));
  }, [first]);
  const picked = page.data && !(search.value?.length ?? 0) ? JSON.stringify(page.data.cohorts.map((c) => c.value)) : "";
  useEffect(() => {
    if (picked && !edited.current) setDraft((d) => ({ ...d, values: JSON.parse(picked) as string[] }));
  }, [picked, key]);
  // The answer takes focus only from Compare or from nowhere, never from a field being edited.
  useEffect(() => {
    if (!page.data?.cohorts.length) return;
    const at = document.activeElement;
    if (at === null || at === document.body || (at instanceof HTMLButtonElement && at.type === "submit" && go.current?.contains(at))) {
      head.current?.focus();
    }
  }, [page.data]);

  const change = (d: Draft) => {
    edited.current = true;
    setDraft(d);
  };
  const compare = () => void navigate({ to: "/compare", search: searchOf(draft, search) });
  const listed = values.data?.values ?? [];
  const busy = (e: unknown) => e instanceof Refused && e.status === 429;

  return (
    <Shell keys={KEYS} inspector={false}>
      <main className="page" aria-label="Compare" aria-busy={page.isFetching}>
        <div className="col cmp">
          <h1 className="ph">Compare</h1>
          <div ref={go}>
            <CompareBuilder
              draft={draft}
              projects={slugs}
              known={listed.map((v) => v.value)}
              knownCut={values.data?.unscanned_to !== undefined}
              knownBusy={busy(values.error)}
              onDraft={change}
              onCompare={compare}
            />
          </div>
          <Answer
            search={search}
            page={page}
            seen={{ list: seen.data?.values.map((v) => v.value) ?? [], busy: busy(seen.error), retry: () => void seen.refetch() }}
            head={head}
          />
        </div>
      </main>
    </Shell>
  );
}

/** The values seen in the window of the comparison shown, or a 429 refusing them. */
type Seen = { list: string[]; busy: boolean; retry: () => void };

type AnswerProps = {
  search: CompareSearch;
  page: { data: ComparePage | undefined; error: Error | null; isFetching: boolean; refetch: () => unknown };
  seen: Seen;
  head: RefObject<HTMLHeadingElement | null>;
};

/** What is under the builder: a prompt, a refusal, or the cards. */
function Answer({ search, page, seen, head }: AnswerProps) {
  if (search.dimension === undefined) return <p className="lede cmp-ask">Pick a dimension and 2 to 6 values to compare them side by side.</p>;
  const e = page.error;
  if (e instanceof Refused && e.status === 429) {
    return (
      <div className="cmp-ask" role="alert">
        <p className="problem">Too many comparisons at once.</p>
        <button type="button" className="btn" disabled={page.isFetching} onClick={() => void page.refetch()}>
          Try again
        </button>
      </div>
    );
  }
  if (e) {
    return (
      <p className="problem cmp-ask" role="alert">
        {shown(e.message)}
      </p>
    );
  }
  if (!page.data) return <p className="none cmp-ask">Comparing…</p>;
  return <Cards data={page.data} picked={!(search.value?.length ?? 0)} all={search.all === "1"} seen={seen} head={head} />;
}

/** A number in words, `1,234 rows`. */
const many = (n: number, one: string) => `${n.toLocaleString("en-US")} ${plural(n, one)}`;

/** The cold spans read, as `davy compare` and `compare_cohorts` say it: what was read, and what a stop or a failed check left out. */
function coldText(c: ColdNote): string {
  const parts = [`Cold spans from ${at(c.cold_from)} to ${at(c.cold_to)} were read: ${many(c.rows_read, "row")} in ${c.scan_ms.toLocaleString("en-US")} ms.`];
  if (c.unscanned_to) {
    const to = at(c.unscanned_to);
    parts.push(
      c.store_failed
        ? `The cold store did not answer, so spans up to ${to} may be missing. davy doctor checks the store.`
        : `The time budget ran out, so spans up to ${to} may be missing. A shorter window reads them all.`,
    );
  }
  const [blocks, files] = [c.corrupt_blocks ?? 0, c.corrupt_files ?? 0];
  if (blocks + files > 0) {
    const what = [blocks > 0 ? many(blocks, "block") : null, files > 0 ? many(files, "file") : null].filter((w) => w !== null).join(" and ");
    const rows = c.corrupt_rows ?? 0;
    parts.push(`${many(rows, "row")} of ${what} ${plural(rows, "was", "were")} left out, as ${plural(rows, "it", "they")} failed a check. davy doctor names them.`);
  }
  return parts.join(" ");
}

/** The notes above the cards: what a dimension reads, and where a source starts late or was cut. */
function notesOf(data: ComparePage, full: boolean): string[] {
  const notes: string[] = [];
  if (!full) {
    notes.push("Services and span attributes are compared by their spans only. Errors and sessions are counted per release, environment and project.");
  }
  if (data.none_kept) {
    notes.push("Davy keeps none of this window: retention deleted what is older, and a later window reads what is kept.");
  }
  const sources: [keyof PerSource, string][] = full
    ? [
        ["errors", "Errors"],
        ["sessions", "Sessions"],
        ["spans", "Spans"],
      ]
    : [["spans", "Spans"]];
  for (const [source, name] of sources) {
    const from = data.from?.[source];
    if (from) notes.push(`${name} are kept from ${at(from)}, so they count from there.`);
  }
  // A cut of the cold spans is said once, by the cold note, which says why.
  const coldCut = !!data.cold?.unscanned_to;
  for (const [source, name] of sources) {
    const cut = data.unscanned_to?.[source];
    if (cut && !(source === "spans" && coldCut)) notes.push(`${name} that ${source === "spans" ? "end" : "arrived"} before ${at(cut)} were not all read: a shorter window reads them all.`);
  }
  if (data.users_cut) {
    notes.push("Users are left out: counting them took longer than 1 s, and a shorter window brings them back.");
  }
  if (data.cold) notes.push(coldText(data.cold));
  const rate = data.sample_rate;
  if (rate && rate.low < 1) {
    const kept = rate.low === rate.high ? `${decimal(rate.low * 100)}%` : `${decimal(rate.low * 100)}% to ${decimal(rate.high * 100)}%`;
    notes.push(`Spans were kept at ${kept}: counts are of the spans stored, never scaled.`);
  }
  return notes;
}

/** The window the answer covers, in words. */
function windowOf(data: ComparePage, picked: boolean, full: boolean): string {
  const hours = `${data.hours.toLocaleString("en-US")} ${data.hours === 1 ? "hour" : "hours"}`;
  const users =
    full && data.users_days ? ` Users count over whole UTC days, ${day(Date.parse(data.users_days.from))} to ${day(Date.parse(data.users_days.to))}.` : "";
  const releases = picked && data.project ? ` No values were given, so these are the two newest releases of ${shown(data.project)}.` : "";
  return `${at(data.since)} to ${at(data.until)}, ${hours}.${users}${releases}`;
}

type CardsProps = { data: ComparePage; picked: boolean; all: boolean; seen: Seen; head: AnswerProps["head"] };

/** The cohort the others are read against: the one the gate calls the baseline, else the first. */
function baselineOf(data: ComparePage): ComparePage["cohorts"][number] | undefined {
  return data.cohorts.find((c) => c.value === data.gate?.baseline) ?? data.cohorts[0];
}

function Cards({ data, picked, all, seen, head }: CardsProps) {
  const full = !spansOnly(data.dimension);
  const notes = notesOf(data, full);
  const empty = data.cohorts.some(nothing) && !data.none_kept;
  const listed = seen.list;
  const shared: Shared = {
    full,
    baseline: baselineOf(data),
    edges: data.edges_ms ?? [],
    top: Math.max(0, ...data.cohorts.map((c) => (c.bins && c.spans?.count ? Math.max(...c.bins) / c.spans.count : 0))),
    cut: { errors: !!data.unscanned_to?.errors, sessions: !!data.unscanned_to?.sessions, spans: !!data.unscanned_to?.spans },
    usersCut: data.users_cut,
    noneKept: data.none_kept,
    allSpans: all,
    listed: listed.length > 0,
  };
  return (
    <div className="cmp-answer">
      <p className="lede">{windowOf(data, picked, full)}</p>
      {notes.length ? (
        <ul className="cmp-notes">
          {notes.map((n) => (
            <li key={n}>{n}</li>
          ))}
        </ul>
      ) : null}
      {data.gate ? <Gate gate={data.gate} /> : null}
      <div className="cmp-grid">
        {data.cohorts.map((c, i) => (
          <CohortCard key={`${i}:${c.value}`} c={c} index={i} shared={shared} head={i === 0 ? head : undefined} />
        ))}
      </div>
      {empty && seen.busy ? (
        <div className="sec cmp-seen" role="alert">
          <p className="problem">Too many reads at once, so the values seen in this window could not be listed.</p>
          <button type="button" className="btn" onClick={seen.retry}>
            Try again
          </button>
        </div>
      ) : null}
      {empty && shared.listed ? (
        <section className="sec cmp-seen" aria-labelledby="cmp-seen">
          <h3 id="cmp-seen" tabIndex={-1}>
            Values seen in this window
          </h3>
          <ul>
            {listed.map((v) => (
              <li key={v}>{shown(v)}</li>
            ))}
          </ul>
        </section>
      ) : null}
    </div>
  );
}
