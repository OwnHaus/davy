// What each project stored per UTC day: a stacked area, or the same numbers
// as a table. Each project keeps the hue it has in the issue list, the same
// one when picked alone. Other is gray.

import { useState } from "react";
import type { UsageDays } from "../api/types";
import { projectHue } from "../lib/hues";
import { plural, shown } from "../lib/text";
import { StackLegend, StackTable, StackedArea, type Series } from "./StackedArea";

const some = (values: number[]) => values.some((v) => v > 0);

/**
 * The bands of the chart, in the order of the rail: each project, then
 * Other. A project's key starts `p:` and Other's is empty, so no slug can
 * take Other's place. A band that stored nothing in the window is left out.
 */
export function bands(d: UsageDays): Series[] {
  const out: Series[] = d.projects.map((p) => ({ key: `p:${p.project}`, name: p.project, color: projectHue(d.names, p.project), values: p.stored }));
  const o = d.other;
  if (o) {
    const parts = o.top.map((t) => ({ name: t.project, values: t.stored }));
    out.push({ key: "", name: `Other, ${o.projects} ${plural(o.projects, "project")}`, color: "var(--s0)", values: o.stored, parts });
  }
  return out.filter((s) => some(s.values));
}

type Props = { data: UsageDays; project: string | undefined; wide: boolean; onDays: (n: "90" | undefined) => void };

export function Stored({ data, project, wide, onDays }: Props) {
  const [table, setTable] = useState(false);
  const series = bands(data);
  const caption = `Stored bytes per day${project ? ` of ${shown(project)}` : " by project"}, UTC`;
  return (
    <>
      <div className="chead">
        {series.length > 1 ? <StackLegend series={series} /> : <span />}
        <div className="ctl">
          <div className="seg" role="group" aria-label="Days shown">
            <button type="button" aria-pressed={!wide} onClick={() => onDays(undefined)} data-text="30 days">
              30 days
            </button>
            <button type="button" aria-pressed={wide} onClick={() => onDays("90")} data-text="90 days">
              90 days
            </button>
          </div>
          {series.length > 0 ? (
            <button type="button" className="btn" aria-pressed={table} onClick={() => setTable((t) => !t)}>
              {table ? "Show chart" : "Show table"}
            </button>
          ) : null}
        </div>
      </div>
      {data.names.length === 0 ? (
        <p className="none">No projects yet.</p>
      ) : series.length === 0 ? (
        <p className="none">Nothing stored in these days.</p>
      ) : table ? (
        <StackTable days={data.days} series={series} caption={caption} partial />
      ) : (
        <StackedArea days={data.days} series={series} label={caption} partial />
      )}
    </>
  );
}
