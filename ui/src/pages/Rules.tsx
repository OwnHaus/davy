import { useMutation, useQuery } from "@tanstack/react-query";
import { Link, getRouteApi, useNavigate } from "@tanstack/react-router";
import { useEffect, useRef, useState } from "react";
import { Refused, get, post, queries, query } from "../api/client";
import { reaches, useLevel } from "../api/me";
import type { Channel, FiringView, Project, RuleChanged, RuleDelivery, RuleDetail, RuleList, RuleStateChange, RuleTarget, RuleView } from "../api/types";
import { announce, useNow } from "../lib/live";
import { plural, shown } from "../lib/text";
import { agoLong, nsOf, span, stamp } from "../lib/time";
import { MakeLive } from "../parts/MakeLive";
import { DeliveryMark } from "../parts/Marks";
import { KINDS } from "./Alerts";
import { RailButton, Shell, type KeyHint } from "./Shell";

const listRoute = getRouteApi("/rules");
const oneRoute = getRouteApi("/rules/$id");

const KEYS: KeyHint[] = [];

/** The channels, for the host of each target: the rules API names a channel by id and kind only. */
export const channelsQuery = { queryKey: ["channels"], queryFn: () => get<Channel[]>("/channels"), refetchInterval: 30_000 };

/** A target as the Alerts page names its channel, with its number: `Slack hooks.slack.com, channel 2`. */
function told(t: RuleTarget | RuleDelivery, named: Map<number, Channel>): string {
  const c = named.get(t.channel);
  return c ? `${KINDS[t.kind]} ${shown(c.to)}, channel ${t.channel}` : `${KINDS[t.kind]}, channel ${t.channel}`;
}

/** How long until `iso`, in its largest whole unit. */
function until(iso: string, now: number): string {
  const minutes = Math.round((Date.parse(iso) - now) / 60_000);
  if (minutes < 1) return "now";
  if (minutes < 60) return `in ${minutes} ${plural(minutes, "minute")}`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return `in ${hours} ${plural(hours, "hour")}`;
  const days = Math.round(hours / 24);
  return `in ${days} ${plural(days, "day")}`;
}

export function Rules() {
  const { project } = listRoute.useSearch();
  const navigate = useNavigate();
  const now = useNow();
  const list = useQuery({ queryKey: ["rules", project ?? null], queryFn: () => get<RuleList>(`/rules${query({ project })}`), refetchInterval: 30_000 });
  const channels = useQuery(channelsQuery);
  const projects = useQuery({ queryKey: ["projects"], queryFn: () => get<Project[]>("/projects"), staleTime: 60_000 });
  const named = new Map((channels.data ?? []).map((c) => [c.id, c]));
  const rows = list.data?.rules ?? [];

  useEffect(() => {
    document.title = "Rules - Davy";
  }, []);

  const pick = (slug: string | undefined, close: () => void) => {
    close();
    void navigate({ to: "/rules", search: slug === undefined ? {} : { project: slug } });
  };
  const rail = (close: () => void) => (
    <div className="rgroup">
      <h2>Projects</h2>
      <RailButton label="All projects" on={!project} onClick={() => pick(undefined, close)} />
      {projects.data?.map((p) => (
        <RailButton key={p.slug} label={p.slug} on={project === p.slug} onClick={() => pick(p.slug, close)} />
      ))}
    </div>
  );

  return (
    <Shell keys={KEYS} rail={rail} inspector={false}>
      <main className="page" aria-label="Rules" aria-busy={list.isFetching}>
        <h1 className="ph">Rules</h1>
        <p className="lede">
          A rule tells its channels when an issue opens or comes back, or when issues or logs pass a count. Agents draft rules over MCP. A person reads a draft and makes it live
          here. <Link to="/alerts">Alerts</Link> lists what was sent.
        </p>
        <section className="sec" aria-labelledby="rules">
          <h3 id="rules">
            {project ? `Rules of ${shown(project)}` : "Rules"}
            <span>{rows.length ? `${rows.length}${list.data?.more ? "+" : ""} ${plural(rows.length, "rule")}` : ""}</span>
          </h3>
          {list.error ? (
            <p className="none" role="alert">
              {list.error instanceof Refused && list.error.status === 404 ? `There is no project ${shown(project ?? "")}.` : list.error.message}
            </p>
          ) : list.isPending ? (
            <p className="none">Loading rules</p>
          ) : rows.length === 0 ? (
            <NoRules project={project} />
          ) : (
            <>
              <RuleTable rows={rows} named={named} now={now} />
              {list.data.more ? <p className="none">Davy shows the first 100 rules by number. Pick a project to see the rest.</p> : null}
            </>
          )}
        </section>
      </main>
    </Shell>
  );
}

function NoRules({ project }: { project: string | undefined }) {
  return (
    <div className="none">
      <p>{project ? `${shown(project)} has no rule yet.` : "No rule yet."} Add one on the server, or ask an agent to draft one over MCP and make it live here.</p>
      <pre className="cmd">{`davy rule add --project ${project ? shown(project) : "<project>"} --name "new errors" --when issue.new --to 1 --data /var/lib/davy`}</pre>
    </div>
  );
}

/**
 * A draft whose removal stopped half way: paused, with the expiry it had. The server neither resumes
 * it nor makes it live; `davy rule remove` or the sweep at its expiry ends the removal.
 */
function halfRemoved(rule: RuleView | RuleDetail): boolean {
  return rule.state === "paused" && rule.expires_at !== undefined;
}

/** A rule's state in words, with who drafted a draft and when it expires. */
function StateWords({ rule, now }: { rule: RuleView | RuleDetail; now: number }) {
  if (halfRemoved(rule) && rule.expires_at)
    return (
      <span className="problem">
        removal stopped half way
        <span className="dim">
          , <span title={stamp(rule.expires_at)}>expires {until(rule.expires_at, now)}</span>
        </span>
      </span>
    );
  if (rule.state !== "draft") return <span className={rule.state === "paused" ? "dim" : undefined}>{rule.state}</span>;
  return (
    <span>
      draft{" "}
      <span className="dim">
        by {shown(rule.by)}
        {rule.expires_at ? <span title={stamp(rule.expires_at)}>, expires {until(rule.expires_at, now)}</span> : null}
      </span>
    </span>
  );
}

/** A pass cut short or capped, in words, or nothing. */
function Passes({ rule, now }: { rule: RuleView | RuleDetail; now: number }) {
  return (
    <>
      {rule.cut ? (
        <span className="problem" title={stamp(rule.cut)}>
          cut short {agoLong(rule.cut, now)}: the pass ran out of time before it read this rule
        </span>
      ) : null}
      {rule.capped ? (
        <span className="problem" title={stamp(rule.capped)}>
          capped {agoLong(rule.capped, now)}: the window held more issues than one pass reads
        </span>
      ) : null}
    </>
  );
}

function RuleTable({ rows, named, now }: { rows: RuleView[]; named: Map<number, Channel>; now: number }) {
  return (
    <div className="tscroll">
      <table className="iss plain rules">
        <colgroup>
          <col className="w-rname" />
          <col />
          <col className="w-rstate" />
          <col className="w-target" />
          <col className="w-num" />
          <col className="w-num-wide" />
          <col className="w-when" />
        </colgroup>
        <thead>
          <tr>
            <th scope="col">Name</th>
            <th scope="col">Rule</th>
            <th scope="col">State</th>
            <th scope="col">Tells</th>
            <th scope="col" className="r">
              Open
            </th>
            <th scope="col" className="r" title="Firings of the last 24 hours, and those of them past the cap, which sent nothing">
              24 hours
            </th>
            <th scope="col">Evaluated</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.id}>
              <th scope="row">
                <Link to="/rules/$id" params={{ id: String(r.id) }}>
                  {shown(r.name)}
                </Link>
                <span className="dim"> {shown(r.project)}</span>
              </th>
              <td className="words">{shown(r.in_words)}</td>
              <td>
                <StateWords rule={r} now={now} />
              </td>
              <td>
                {r.targets.length === 0 ? (
                  <span className="dim">none</span>
                ) : (
                  r.targets.map((t) => (
                    <div key={t.channel} title={told(t, named)}>
                      {told(t, named)}
                    </div>
                  ))
                )}
              </td>
              <td className="r">{r.open}</td>
              <td className="r">
                {r.fired_24h}
                {r.suppressed_24h ? <span className="problem">, {r.suppressed_24h} past the cap</span> : null}
              </td>
              <td className="rel">
                <div className="rstack">
                {r.evaluated_at ? <span title={stamp(r.evaluated_at)}>{agoLong(r.evaluated_at, now)}</span> : <span className="dim">{r.kind.startsWith("issue.") && r.kind !== "issue.frequency" ? "with each event" : "not yet"}</span>}
                  <Passes rule={r} now={now} />
                </div>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export function Rule() {
  const { id } = oneRoute.useParams();
  const now = useNow();
  const path = `/rules/${encodeURIComponent(id)}`;
  const rule = useQuery({ queryKey: ["rule", id], queryFn: () => get<RuleDetail>(path), refetchInterval: 30_000 });
  const channels = useQuery(channelsQuery);
  const named = new Map((channels.data ?? []).map((c) => [c.id, c]));
  const [asking, setAsking] = useState(false);
  const [said, setSaid] = useState<string | null>(null);
  const status = useRef<HTMLSpanElement>(null);
  const change = useMutation({
    mutationFn: (body: RuleStateChange) => post<RuleChanged>(`${path}/state`, body),
    // What the last change said goes once another one starts.
    onMutate: () => setSaid(null),
    onSuccess: (done) => {
      setAsking(false);
      setSaid(done.summary);
      announce(done.summary);
      void queries.invalidateQueries({ queryKey: ["rule", id] });
      void queries.invalidateQueries({ queryKey: ["rules"] });
      void queries.invalidateQueries({ queryKey: ["ledger"] });
    },
  });
  const r = rule.data;
  // A rule's state needs full, so a person below it sees the buttons disabled.
  const level = useLevel();
  const busy = change.isPending || !reaches(level, "full");

  useEffect(() => {
    document.title = `${r ? shown(r.name) : `Rule ${id}`} - Davy`;
  }, [id, r]);
  // Another rule's page says nothing of this one's last change.
  useEffect(() => setSaid(null), [id]);
  // The button a change pressed is gone once the rule's state moves on, so focus waits on what the
  // change said.
  useEffect(() => {
    if (said) status.current?.focus();
  }, [said]);
  const ask = () => {
    setSaid(null);
    change.reset();
    setAsking(true);
  };

  const crumb = (
    <>
      <Link className="up" to="/rules">
        Rules
      </Link>
      <span className="sep" aria-hidden="true" />
      <b>{r ? shown(r.name) : `Rule ${id}`}</b>
    </>
  );

  return (
    <Shell crumb={crumb} keys={KEYS} inspector={false}>
      <main className="page" aria-label={`Rule ${id}`} aria-busy={rule.isFetching || change.isPending}>
        {rule.error && !r ? (
          <p className="none" role="alert">
            {rule.error instanceof Refused && rule.error.status === 404 ? `There is no rule ${id}.` : rule.error.message}
          </p>
        ) : !r ? (
          <p className="none">Loading rule {id}</p>
        ) : (
          <>
            <h1 className="ph">{shown(r.name)}</h1>
            <p className="lede">{shown(r.in_words)}</p>
            <div className="acts racts">
              {r.state === "draft" ? (
                <button type="button" className="btn primary" disabled={busy} onClick={ask}>
                  Make live
                </button>
              ) : halfRemoved(r) ? (
                <span className="dim">
                  Its removal stopped half way. <code>{`davy rule remove ${r.id}`}</code> on the server ends it, or it goes when it expires.
                </span>
              ) : r.state === "live" ? (
                <button type="button" className="btn" disabled={busy} onClick={() => change.mutate({ state: "paused" })}>
                  Pause
                </button>
              ) : (
                <button type="button" className="btn" disabled={busy} onClick={() => change.mutate({ state: "live" })}>
                  Resume
                </button>
              )}
              {change.error && !asking ? (
                <span className="problem" role="alert">
                  {change.error.message}
                </span>
              ) : said ? (
                <span className="dim" role="status" tabIndex={-1} ref={status}>
                  {said}
                </span>
              ) : null}
            </div>
            <About rule={r} named={named} now={now} />
            <section className="sec" aria-labelledby="firings">
              <h3 id="firings">
                Firings<span>{r.firings.length ? `newest ${r.firings.length}` : ""}</span>
              </h3>
              {r.firings.length === 0 ? (
                <p className="none">{r.state === "draft" ? "It has not matched yet. A draft sends nothing and lists here what it would have sent." : "It has not fired yet."}</p>
              ) : (
                <Firings rule={r} named={named} />
              )}
            </section>
            {asking ? (
              <MakeLive
                rule={r}
                channels={channels.data ?? null}
                channelsError={channels.data ? null : (channels.error?.message ?? null)}
                busy={busy}
                error={change.error?.message ?? null}
                onLive={(targets) => change.mutate({ state: "live", targets })}
                onClose={() => {
                  setAsking(false);
                  change.reset();
                }}
              />
            ) : null}
          </>
        )}
      </main>
    </Shell>
  );
}

function About({ rule: r, named, now }: { rule: RuleDetail; named: Map<number, Channel>; now: number }) {
  return (
    <dl className="kv rkv">
      <dt>Project</dt>
      <dd>{shown(r.project)}</dd>
      <dt>State</dt>
      <dd>
        <StateWords rule={r} now={now} />
      </dd>
      <dt>Severity</dt>
      <dd>{r.severity}</dd>
      <dt>Cap</dt>
      <dd>{`${r.max_per_hour} ${plural(r.max_per_hour, "send")} an hour`}</dd>
      <dt>Tells</dt>
      <dd>{r.targets.length === 0 ? <span className="dim">no channel yet</span> : r.targets.map((t) => <div key={t.channel}>{told(t, named)}</div>)}</dd>
      <dt>Made by</dt>
      <dd>{shown(r.by)}</dd>
      <dt>24 hours</dt>
      <dd>
        {`fired ${r.fired_24h} ${plural(r.fired_24h, "time")}`}
        {r.suppressed_24h ? <span className="problem">, {r.suppressed_24h} past the cap</span> : null}
        {r.open ? `, ${r.open} open now` : ""}
      </dd>
      <dt>Evaluated</dt>
      <dd className="rstack">
        {r.evaluated_at ? <span title={stamp(r.evaluated_at)}>{agoLong(r.evaluated_at, now)}</span> : <span className="dim">{r.kind === "issue.new" || r.kind === "issue.regressed" ? "with each event" : "not yet"}</span>}
        <Passes rule={r} now={now} />
      </dd>
    </dl>
  );
}

/**
 * Why a suppressed firing sent nothing. Davy stores only that it was held, so the page counts the
 * firings sent in the hour before it: the cap's worth of them means the cap held it, fewer means no
 * target could hear it, and a list cut at the most firings the answer gives, too short to reach back
 * an hour, says both.
 */
function held(f: FiringView, r: RuleDetail): string {
  const all = r.firings;
  const cap = r.max_per_hour;
  const at = Date.parse(f.opened_at);
  const before = all.filter((o) => o.id < f.id && Date.parse(o.opened_at) >= at - 3_600_000);
  const sent = before.filter((o) => o.outcome === "sent").length;
  if (sent >= cap) return `held by the cap of ${cap} an hour`;
  const oldest = all[all.length - 1];
  const reaches = all.length < r.firings_shown || (oldest !== undefined && Date.parse(oldest.opened_at) < at - 3_600_000);
  return reaches ? "sent nothing: no target could hear it" : `sent nothing: past the cap of ${cap} an hour, or no target could hear it`;
}

function outcome(f: FiringView, r: RuleDetail): string {
  if (f.outcome === "draft") return "would have sent";
  if (f.outcome === "suppressed") return held(f, r);
  return "sent";
}

function counted(r: RuleDetail, value: number): string {
  if (r.kind === "span.latency") return `${value.toLocaleString("en-US")} ms`;
  if (r.kind === "span.error_rate") return `${value}%`;
  if (r.kind === "log.count") return `${value.toLocaleString("en-US")} ${plural(value, "log")}`;
  return `${value.toLocaleString("en-US")} ${plural(value, "event")}`;
}

/** The window a firing read: the log search over it, its issue, or plain for a rule on spans. */
function Window({ rule: r, firing: f }: { rule: RuleDetail; firing: FiringView }) {
  const from = Date.parse(f.read.since);
  const to = Date.parse(f.read.until);
  const words = span(from, to, false);
  if (r.kind === "log.count") {
    const search = { q: r.condition.query, project: r.project, from: nsOf(from).toString(), to: nsOf(to).toString() };
    return (
      <Link to="/logs" search={search} title={`The logs of ${words}`}>
        {words}
      </Link>
    );
  }
  if (f.issue) {
    return (
      <Link to="/issues/$id" params={{ id: String(f.issue.id) }} title={`Issue ${f.issue.id}`}>
        {words}
      </Link>
    );
  }
  return <span>{words}</span>;
}

/** A tracker ticket's page, only an https one. */
function Ticket({ url }: { url: string }) {
  if (!url.startsWith("https://")) return <span className="fn">{shown(url)}</span>;
  return (
    <a href={url} target="_blank" rel="noreferrer noopener">
      ticket
    </a>
  );
}

function Firings({ rule: r, named }: { rule: RuleDetail; named: Map<number, Channel> }) {
  return (
    <div className="tscroll">
      <table className="iss plain firings">
        <colgroup>
          <col className="w-when" />
          <col className="w-fout" />
          <col className="w-num-wide" />
          <col />
          <col className="w-fwin" />
          <col />
        </colgroup>
        <thead>
          <tr>
            <th scope="col">Opened</th>
            <th scope="col">Outcome</th>
            <th scope="col" className="r">
              Read
            </th>
            <th scope="col">Issue</th>
            <th scope="col">Window</th>
            <th scope="col">Deliveries</th>
          </tr>
        </thead>
        <tbody>
          {r.firings.map((f) => (
            <tr key={f.id}>
              <td className="mono">
                {stamp(f.opened_at)}
                {f.closed_at ? null : <div className="problem">open</div>}
              </td>
              <td className={f.outcome === "suppressed" ? "problem" : f.outcome === "draft" ? "dim" : undefined}>{outcome(f, r)}</td>
              <td className="r">{counted(r, f.value)}</td>
              <td>
                {f.issue ? (
                  <Link to="/issues/$id" params={{ id: String(f.issue.id) }} title={shown(f.issue.title)}>
                    {shown(f.issue.title)}
                  </Link>
                ) : (
                  <span className="dim">none</span>
                )}
                {f.link ? (
                  <>
                    {" "}
                    <Ticket url={f.link} />
                  </>
                ) : null}
              </td>
              <td>
                <Window rule={r} firing={f} />
              </td>
              <td>
                {f.deliveries.length === 0 ? (
                  <span className="dim">none</span>
                ) : (
                  f.deliveries.map((d) => (
                    <div key={d.channel} className="dlv">
                      <span>{told(d, named)}</span> <DeliveryMark delivery={d.state} />
                      {d.attempts > 1 ? <span className="dim"> {d.attempts} tries</span> : null}
                      {d.last_error ? <div className="problem">{shown(d.last_error)}</div> : null}
                    </div>
                  ))
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
