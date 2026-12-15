// What the Uptime pages show with --unstable-uptime: every kind of monitor
// as the `monitors` tool shows it, and the maintenance windows. The UI
// learns of the flag from `uptime` in the monitor list, which only a
// server with it sends.
import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { get } from "../api/client";
import type { MaintenanceListed, MaintenancePage, MaintenanceWindow, MonitorRow, UptimeDomain, UptimeIncident, UptimeMonitor } from "../api/types";
import { useNow } from "../lib/live";
import { plural, shown } from "../lib/text";
import { every, span } from "../lib/time";
import { Stale } from "../pages/Tokens";
import { Icon } from "./Icon";

/** The windows, asked for only while `enabled`. */
export function useWindows(enabled: boolean) {
  return useQuery({
    queryKey: ["maintenance"],
    enabled,
    queryFn: () => get<MaintenancePage>("/maintenance"),
    refetchInterval: 30_000,
  });
}

/** What a monitor checks, for the Target column. */
export const target = (row: MonitorRow) => row.url ?? row.tool?.target ?? null;

/** The window whose hold still keeps the incident's alert back. One whose hold ended keeps `held_by` only. */
export const holder = (i: UptimeIncident | null | undefined) => (i?.held_until == null ? null : i.held_by);

type Dated = { days_left: number | null; warns_at: string | null } | null;

const warned = (d: Dated, now: number) => d?.warns_at != null && Date.parse(d.warns_at) <= now;

/** Days left, with a warning mark at or past the warning point. */
function Days({ what, d, now }: { what: string; d: Dated; now: number }) {
  const n = d?.days_left;
  if (n == null) return null;
  const words = `${what}${n < 0 ? `expired ${-n} ${plural(-n, "day")} ago` : `${n} ${plural(n, "day")} left`}`;
  if (!warned(d, now)) return <span>{words}</span>;
  return (
    <span className="lv lv-warning">
      <Icon name="warning" />
      {words}
    </span>
  );
}

/** The marks of a list row: a held incident, and a certificate or domain at its warning point. */
export function RowMarks({ t, now }: { t: UptimeMonitor | undefined; now: number }) {
  if (!t) return null;
  const by = holder(t.incident);
  return (
    <>
      {by != null ? <span className="dim since">held by maintenance {by}</span> : null}
      {warned(t.certificate, now) ? <Days what="cert " d={t.certificate} now={now} /> : null}
      {warned(t.domain, now) ? <Days what="domain " d={t.domain} now={now} /> : null}
    </>
  );
}

const list = (items: string[], none: string) => (items.length ? items.map(shown).join(", ") : none);

const LOOKUP: Record<UptimeDomain["state"], string> = {
  pending: "not looked up yet",
  ok: "",
  no_data: "no expiry from its registry",
  failed: "lookup failed",
};

/** A domain's days left, and what its lookup says when that is not all. */
function domainWords(d: UptimeDomain, now: number): ReactNode {
  const said = [LOOKUP[d.state], d.error ? shown(d.error) : ""].filter(Boolean).join(": ");
  if (d.days_left === null) return said || "no expiry known";
  return (
    <>
      <Days what="" d={d} now={now} />
      {said ? `, ${said}` : null}
    </>
  );
}

/** The fields of the monitor's kind, its certificate, domain and covering windows. */
export function Facts({ t, windows, now }: { t: UptimeMonitor; windows: MaintenanceListed[]; now: number }) {
  const rows: [string, ReactNode][] =
    "unreadable" in t
      ? [["Unreadable", shown(t.unreadable)]]
      : "method" in t
        ? [
            ["Method", t.method],
            ["Headers", list(t.headers, "none")],
            ["Statuses", t.statuses ?? "any below 400"],
            ["Redirects", t.redirects],
          ]
        : "port" in t
          ? [
              ["Port", t.port],
              ["TLS", t.tls ? "yes" : "no"],
            ]
          : "dns_name" in t
            ? [
                ["Type", t.type],
                ["Expect", list(t.expect, "any answer")],
                ["Resolver", t.resolver ?? "system"],
              ]
            : [];
  const { certificate: c, domain: d } = t;
  if (c) rows.push(["Certificate", c.never_expires ? "never expires" : <Days what="" d={c} now={now} />]);
  if (d) rows.push([`Domain ${shown(d.name)}`, domainWords(d, now)]);
  for (const id of t.windows) {
    const w = windows.find((l) => l.id === id);
    rows.push([`Maintenance ${id}`, w && !("unreadable" in w) ? when(w) : ""]);
  }
  return rows.length ? (
    <section className="sec" aria-labelledby="facts">
      <h3 id="facts">What it checks</h3>
      <dl className="kv tonal">
        {rows.map(([k, v]) => [<dt key={k}>{k}</dt>, <dd key={`${k}.`}>{v}</dd>])}
      </dl>
    </section>
  ) : null;
}

/** A window of listed monitors with none left holds nothing, as `davy maintenance list` says. */
const empty = (w: MaintenanceWindow) => w.scope === "monitors" && !w.monitors?.length;

/** Its state and its run now or next, in the words of `davy maintenance list`. */
const when = (w: MaintenanceWindow) => {
  if (empty(w)) return "-";
  if (!w.next) return "ended";
  return `${w.active ? "active" : "scheduled"} ${span(Date.parse(w.next.from), Date.parse(w.next.until), false)}`;
};

/** Active first, then by the start of the next run, then the rest by id. */
const rank = (l: MaintenanceListed) => ("unreadable" in l || !l.next ? Infinity : l.active ? 0 : Date.parse(l.next.from));

/** The Maintenance list under the monitors, while the server runs with the flag. */
export function Maintenance({ on, names }: { on: boolean; names: Map<number, string> }) {
  const q = useWindows(on);
  const now = useNow();
  if (!on || (!q.data && !q.error)) return null;
  // Two windows that never run again rank NaN apart, which falls to the id.
  const all = [...(q.data?.windows ?? [])].sort((a, b) => rank(a) - rank(b) || a.id - b.id);
  return (
    <section className="sec mnt" aria-labelledby="maintenance">
      <h3 id="maintenance">
        Maintenance<span>{all.length ? `${all.length} ${plural(all.length, "window")}` : ""}</span>
      </h3>
      {q.error && q.data ? <Stale error={q.error} at={q.dataUpdatedAt} now={now} busy={q.isFetching} onRetry={() => void q.refetch()} /> : null}
      {!q.data ? (
        <p className="none">{q.error?.message}</p>
      ) : all.length ? (
        <table className="iss plain">
          <thead>
            <tr>
              <th scope="col">Window</th>
              <th scope="col">Covers</th>
              <th scope="col">When</th>
              <th scope="col">Notice</th>
              <th scope="col">Note</th>
            </tr>
          </thead>
          <tbody>
            {all.map((l) => (
              <tr key={l.id}>{"unreadable" in l ? [<td key="i">{l.id}</td>, <td key="u" colSpan={4}>unreadable</td>] : <Window w={l} names={names} />}</tr>
            ))}
          </tbody>
        </table>
      ) : (
        <div className="none">
          <p>No maintenance window. Add one on the server to hold down alerts, as in</p>
          <pre className="cmd">davy maintenance add --project my-app --for 30m</pre>
        </div>
      )}
    </section>
  );
}

/** At most five names, then how many more, as `davy maintenance list` names ids. */
const named = (names: string[]) => (names.length > 5 ? `${names.slice(0, 5).join(", ")} and ${names.length - 5} more` : names.join(", "));

/** What a window covers, `project shop` or the monitors by name. */
function covers(w: MaintenanceWindow, names: Map<number, string>) {
  if (w.scope === "project") return w.project === null ? "a project Davy cannot name" : `project ${shown(w.project)}`;
  if (empty(w)) return "no monitor left";
  return named((w.monitors ?? []).map((id) => shown(names.get(id) ?? `monitor ${id}`)));
}

function Window({ w, names }: { w: MaintenanceWindow; names: Map<number, string> }) {
  const sched = w.cron ? `cron ${w.cron}, ${w.zone ?? "UTC"}, for ${every(w.length_s ?? 0)}, ` : "";
  const holds = w.holds.length ? `, holds ${w.holds.length} ${plural(w.holds.length, "incident")}` : "";
  return (
    <>
      <td>{w.id}</td>
      <td>{covers(w, names)}</td>
      <td className={w.active ? "problem" : undefined}>{shown(sched) + when(w) + holds}</td>
      <td>{w.notice === null ? "none" : w.notice_published === false ? `${w.notice}, draft` : w.notice}</td>
      <td>{w.note === null ? "none" : shown(w.note)}</td>
    </>
  );
}
