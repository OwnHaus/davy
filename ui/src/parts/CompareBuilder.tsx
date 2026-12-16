// The row that asks for a comparison: the project, the dimension, the window,
// all spans or entry spans only, and 2 to 6 values. It holds a draft and
// writes the URL only on Compare, so the page reads only the URL.

import { useEffect, useRef } from "react";
import { ATTRIBUTES, DIMENSIONS, WINDOWS, type CompareSearch } from "../search";

export const MAX_VALUES = 6;

/** What the builder holds before Compare writes it to the URL. */
export type Draft = {
  project: string;
  /** One of DIMENSIONS, or `attributes` with the path in `path`. */
  dimension: string;
  path: string;
  since: string;
  all: boolean;
  values: string[];
};

export function draftOf(s: CompareSearch, projects: string[]): Draft {
  const attribute = s.dimension?.startsWith(ATTRIBUTES) ?? false;
  const values = s.value ?? [];
  return {
    project: s.project ?? projects[0] ?? "",
    dimension: attribute ? "attributes" : (s.dimension ?? "release"),
    path: attribute ? (s.dimension ?? "").slice(ATTRIBUTES.length) : "",
    since: s.since ?? "7d",
    all: s.all === "1",
    values: values.length >= 2 ? values : [...values, "", ""].slice(0, 2),
  };
}

/** The dimension as Davy takes it: `release`, or `attributes.<path>`. */
export const dimensionOf = (d: Draft) => (d.dimension === "attributes" ? `${ATTRIBUTES}${d.path.trim()}` : d.dimension);

/** The values given, in order, without the empty fields. */
export const givenOf = (d: Draft) => d.values.map((v) => v.trim()).filter((v) => v !== "");

/** The indexes of the fields whose value an earlier field already holds. */
export function twice(values: string[]): Set<number> {
  const seen = new Set<string>();
  const again = new Set<number>();
  values.forEach((raw, i) => {
    const v = raw.trim();
    if (v === "") return;
    if (seen.has(v)) again.add(i);
    seen.add(v);
  });
  return again;
}

/** Why Compare cannot ask yet, or null when it can. */
export function whyNot(d: Draft): string | null {
  if (d.dimension === "attributes" && d.path.trim() === "") return "Name the span attribute";
  if (d.dimension !== "project" && d.project === "") return "Pick a project";
  if (twice(d.values).size > 0) return "A value is given twice";
  const n = givenOf(d).length;
  // Release alone may leave the values out: Davy compares the two newest.
  if (d.dimension === "release" && n === 0) return null;
  return n < 2 ? "Pick at least 2 values" : null;
}

/**
 * The linked `until` while the window is still the linked one, so a shared
 * window stays put. A window picked from WINDOWS ends now, so it drops it.
 */
export const untilOf = (since: string, linked: CompareSearch) => (since === linked.since && !WINDOWS.some(([w]) => w === since) ? linked.until : undefined);

/** The URL of the draft. */
export function searchOf(d: Draft, linked: CompareSearch): CompareSearch {
  const given = givenOf(d);
  return {
    project: d.dimension === "project" ? undefined : d.project,
    dimension: dimensionOf(d),
    value: given.length ? given : undefined,
    since: d.since,
    until: untilOf(d.since, linked),
    all: d.all ? "1" : undefined,
  };
}

/** `listed`, with `value` added at the end when it is not among them, so a select shows what the draft sends. */
function offered(listed: readonly (readonly [string, string])[], value: string): readonly (readonly [string, string])[] {
  return value === "" || listed.some(([v]) => v === value) ? listed : [...listed, [value, value]];
}

const DIMENSION_OPTIONS = [...DIMENSIONS, ["attributes", "Span attribute"]] as const;

type Props = {
  draft: Draft;
  projects: string[];
  /** Values seen in the window, offered in each field. */
  known: string[];
  /** The list of known values was cut by its time budget. */
  knownCut: boolean;
  /** The list of known values was refused with a 429. */
  knownBusy: boolean;
  onDraft: (d: Draft) => void;
  onCompare: () => void;
};

export function CompareBuilder({ draft, projects, known, knownCut, knownBusy, onDraft, onCompare }: Props) {
  const set = (change: Partial<Draft>) => onDraft({ ...draft, ...change });
  const why = whyNot(draft);
  return (
    <form
      className="cmp-builder"
      aria-label="Comparison"
      onSubmit={(e) => {
        e.preventDefault();
        if (why === null) onCompare();
      }}
    >
      <Fields draft={draft} projects={projects} set={set} />
      <Values draft={draft} known={known} set={set} />
      <div className="cmp-go">
        <button type="button" className="btn" disabled={draft.values.length >= MAX_VALUES} onClick={() => set({ values: [...draft.values, ""] })}>
          Add value
        </button>
        <button type="submit" className="btn primary" disabled={why !== null} aria-describedby={why ? "cmp-why" : undefined}>
          Compare
        </button>
        <span className="hint" id="cmp-why" role="status">
          {why}
        </span>
        {knownCut ? <span className="hint">The suggestions were cut short, so type a value missing from them.</span> : null}
        {knownBusy ? <span className="hint">Too many reads at once, so there are no suggestions now. Type the values.</span> : null}
      </div>
    </form>
  );
}

type Part = { draft: Draft; set: (change: Partial<Draft>) => void };

/** The project, the dimension, the attribute path, the window and All spans. */
function Fields({ draft, projects, set }: Part & { projects: string[] }) {
  const windows = offered(WINDOWS, draft.since);
  const projectOptions = offered(
    projects.map((p) => [p, p] as const),
    draft.project,
  );
  const dimensions = offered(DIMENSION_OPTIONS, draft.dimension);
  return (
    <div className="cmp-fields">
      {draft.dimension === "project" ? null : (
        <div className="cmp-field">
          <label htmlFor="cmp-project">Project</label>
          <select id="cmp-project" value={draft.project} onChange={(e) => set({ project: e.target.value, values: ["", ""] })}>
            {projectOptions.length === 0 ? <option value="">No projects yet</option> : null}
            {projectOptions.map(([p]) => (
              <option key={p} value={p}>
                {p}
              </option>
            ))}
          </select>
        </div>
      )}
      <div className="cmp-field">
        <label htmlFor="cmp-dimension">Compare by</label>
        <select id="cmp-dimension" value={draft.dimension} onChange={(e) => set({ dimension: e.target.value, values: ["", ""] })}>
          {dimensions.map(([d, label]) => (
            <option key={d} value={d}>
              {label}
            </option>
          ))}
        </select>
      </div>
      {draft.dimension === "attributes" ? (
        <div className="cmp-field wide">
          <label htmlFor="cmp-path">Attribute</label>
          <input
            id="cmp-path"
            value={draft.path}
            placeholder="resource.cloud.region"
            autoComplete="off"
            spellCheck={false}
            maxLength={200}
            onChange={(e) => set({ path: e.target.value })}
          />
        </div>
      ) : null}
      <div className="cmp-field">
        <label htmlFor="cmp-since">Window</label>
        <select id="cmp-since" value={draft.since} onChange={(e) => set({ since: e.target.value })}>
          {windows.map(([w, label]) => (
            <option key={w} value={w}>
              {label}
            </option>
          ))}
        </select>
      </div>
      <label className="cmp-check">
        <input type="checkbox" checked={draft.all} onChange={(e) => set({ all: e.target.checked })} />
        All spans
      </label>
    </div>
  );
}

/** A field per value, the first the baseline, each with its Remove. */
function Values({ draft, known, set }: Part & { known: string[] }) {
  const setValue = (i: number, v: string) => set({ values: draft.values.map((old, j) => (j === i ? v : old)) });
  // After a Remove, focus goes to the field that took its place, or the one before.
  const refocus = useRef<number | null>(null);
  const remove = (i: number) => {
    const values = draft.values.length > 1 ? draft.values.filter((_, j) => j !== i) : [""];
    refocus.current = Math.min(i, values.length - 1);
    set({ values });
  };
  useEffect(() => {
    if (refocus.current === null) return;
    document.getElementById(`cmp-v${refocus.current}`)?.focus();
    refocus.current = null;
  });
  const again = twice(draft.values);
  return (
    <div className="cmp-values">
      {draft.values.map((v, i) => (
        <div className="cmp-value" key={i}>
          <label htmlFor={`cmp-v${i}`}>{i === 0 ? "Baseline" : `Value ${i + 1}`}</label>
          <div className="cmp-in">
            <input
              id={`cmp-v${i}`}
              value={v}
              list={known.length ? "cmp-known" : undefined}
              autoComplete="off"
              spellCheck={false}
              maxLength={1000}
              aria-invalid={again.has(i) || undefined}
              aria-describedby={again.has(i) ? `cmp-v${i}-twice` : undefined}
              onChange={(e) => setValue(i, e.target.value)}
            />
            <button type="button" className="btn" aria-label={`Remove ${i === 0 ? "the baseline" : `value ${i + 1}`}`} onClick={() => remove(i)}>
              Remove
            </button>
          </div>
          {again.has(i) ? (
            <span className="problem cmp-twice" id={`cmp-v${i}-twice`}>
              Given twice
            </span>
          ) : null}
        </div>
      ))}
      {known.length ? (
        <datalist id="cmp-known">
          {known.map((k) => (
            <option key={k} value={k} />
          ))}
        </datalist>
      ) : null}
    </div>
  );
}
