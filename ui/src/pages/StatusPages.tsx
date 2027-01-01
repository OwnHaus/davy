import { useMutation, useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { Refused, post, queries } from "../api/client";
import { reaches, useLevel } from "../api/me";
import { STATE_WORDS, stateClass, statusPagesQuery } from "../api/statusPages";
import type { StatusConflict, StatusDraft, StatusNewer, StatusPage, StatusPublished } from "../api/types";
import { announce, useNow } from "../lib/live";
import { shown, webUrl } from "../lib/text";
import { agoLong, stamp } from "../lib/time";
import { Shell, type KeyHint } from "./Shell";
import { Confirm, Stale } from "./Tokens";

const KEYS: KeyHint[] = [];

const NOTICE_WORDS: Record<string, string> = {
  investigating: "Investigating",
  identified: "Identified",
  monitoring: "Monitoring",
  resolved: "Resolved",
  scheduled: "Scheduled",
  in_progress: "In progress",
  completed: "Completed",
};

const IMPACT_WORDS: Record<string, string> = { none: "None", minor: "Minor", major: "Major", critical: "Critical" };

/** Who wrote a draft, in words. */
function author(d: StatusDraft): string {
  if (d.author_kind === "token") return `token ${d.author}`;
  if (d.author_kind === "cli") return "the davy CLI";
  if (d.author_kind === "admin") return "the admin token";
  return d.author;
}

/** The body of a refused publish, when it is the `409` that says what to read. */
function conflict(e: unknown): StatusConflict | null {
  if (!(e instanceof Refused) || e.status !== 409) return null;
  const said = e.said;
  return said && typeof said === "object" && "error" in said && "preview" in said ? (said as StatusConflict) : null;
}

const refresh = () => {
  void queries.invalidateQueries({ queryKey: statusPagesQuery.queryKey });
  void queries.invalidateQueries({ queryKey: ["ledger"] });
};

export function StatusPages() {
  const now = useNow();
  const pages = useQuery(statusPagesQuery);
  const all = pages.data?.pages ?? [];

  useEffect(() => {
    document.title = "Status pages - Davy";
  }, []);

  return (
    <Shell keys={KEYS} inspector={false}>
      <main className="page" aria-label="Status pages" aria-busy={pages.isFetching}>
        <div className="col wide">
          <h1 className="ph">Status pages</h1>
          <p className="lede">
            Each page shows its readers the state of its components and the notices a person published. Agents and the CLI write drafts, which readers never see. Read each draft here, then publish or discard it.{" "}
            <Link to="/ledger">The ledger</Link> shows who did.
          </p>
          {pages.error && pages.data ? <Stale error={pages.error} at={pages.dataUpdatedAt} now={now} busy={pages.isFetching} onRetry={() => void pages.refetch()} /> : null}
          {pages.isPending ? (
            <p className="none">Loading status pages</p>
          ) : !pages.data ? (
            <p className="none">{pages.error?.message}</p>
          ) : all.length === 0 ? (
            <NoPages />
          ) : (
            all.map((p) => <PageSection key={p.slug} page={p} now={now} />)
          )}
        </div>
      </main>
    </Shell>
  );
}

function NoPages() {
  return (
    <div className="none">
      <p>No status pages yet. Add one on the server, then the components it shows, one for each monitor.</p>
      <pre className="cmd">{`davy status page add acme --title "Acme" --data /var/lib/davy
davy status component add acme MONITOR_ID --name "API" --data /var/lib/davy`}</pre>
    </div>
  );
}

function PageSection({ page: p, now }: { page: StatusPage; now: number }) {
  const [done, setDone] = useState<StatusPublished | null>(null);
  const href = webUrl(p.url);
  const doneHref = done?.url ? webUrl(done.url) : null;
  return (
    <section className="sec spage" aria-labelledby={`sp-${p.slug}`}>
      <div className="sphead">
        <h2 id={`sp-${p.slug}`}>{shown(p.title)}</h2>
        {href ? (
          <a className="tlink mono" href={href} target="_blank" rel="noreferrer">
            {href}
          </a>
        ) : null}
      </div>
      {p.state && p.updated ? (
        <p className="spstate">
          <span className={stateClass(p.state)}>{p.words}</span>
          <span className="dim" title={stamp(p.updated)}>
            updated {agoLong(p.updated, now)}
          </span>
        </p>
      ) : null}
      {p.served ? null : <p className="problem">Readers cannot see this page now, as it is not built. Davy builds it within a second of a change, so if this stays, the server log says why.</p>}
      {p.host_taken ? (
        <p className="hint">
          The host {p.host_taken} is the web UI's own, so readers find this page at {p.url} instead.
        </p>
      ) : null}
      {done ? (
        <p className="spdone" role="status">
          Published.{" "}
          {doneHref ? (
            <>
              Readers see it at{" "}
              <a className="tlink" href={doneHref} target="_blank" rel="noreferrer">
                {doneHref}
              </a>
              .
            </>
          ) : (
            "Readers see it now."
          )}
        </p>
      ) : null}
      <h3>
        Drafts<span>{p.unread ? "not read" : p.drafts.length ? `${p.drafts.length} waiting` : "none waiting"}</span>
      </h3>
      {p.unread ? <p className="problem">The drafts of this page could not be read. The server log says why.</p> : null}
      {p.drafts.map((d) => (
        <DraftCard key={d.draft} draft={d} page={p} now={now} onPublished={setDone} />
      ))}
      <div className="spgrid">
        <div>
          <h3>
            Components<span>{p.components.length ? `${p.components.length}` : "none"}</span>
          </h3>
          <ul className="splist">
            {p.components.map((c) => (
              <li key={c.id}>
                <span className="spname">
                  {c.group ? <span className="dim">{shown(c.group)} / </span> : null}
                  {shown(c.name)}
                </span>
                <span className={stateClass(c.state)}>{STATE_WORDS[c.state] ?? c.state}</span>
                <span className="dim mono">{c.uptime_90d === null ? "" : `${c.uptime_90d.toFixed(2)}%`}</span>
              </li>
            ))}
          </ul>
        </div>
        <div>
          <h3>
            Notices<span>{p.notices.length ? "open, then closed in 14 days" : "none"}</span>
          </h3>
          <ul className="splist">
            {p.notices.map((n) => (
              <li key={n.id}>
                <span className="spname">
                  <a className="tlink" href={webUrl(n.url) ?? undefined} target="_blank" rel="noreferrer">
                    {shown(n.title)}
                  </a>
                </span>
                <span>{n.words}</span>
                <span className="dim">{n.kind}</span>
              </li>
            ))}
          </ul>
        </div>
      </div>
    </section>
  );
}

type CardProps = { draft: StatusDraft; page: StatusPage; now: number; onPublished: (done: StatusPublished) => void };

function DraftCard({ draft, page, now, onPublished }: CardProps) {
  // The preview a refused publish sent back, shown until the list has it.
  const [fresh, setFresh] = useState<StatusDraft | null>(null);
  const [newer, setNewer] = useState<StatusNewer | null>(null);
  const [asking, setAsking] = useState<"publish" | "discard" | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const d = fresh ?? draft;
  const [seen, setSeen] = useState(draft.digest);
  if (seen !== draft.digest) {
    // The draft changed under the person: what they confirm must be what they read.
    setSeen(draft.digest);
    setFresh(null);
    if (asking === "publish") {
      setAsking(null);
      setNote("The draft changed while you read it. Read it again.");
    }
  }
  const publish = useMutation({
    mutationFn: (digest: string) => post<StatusPublished>(`/status/drafts/${d.draft}/publish`, { digest }),
    onSuccess: (done) => {
      announce(`Published ${d.title}`);
      onPublished(done);
      refresh();
    },
    onError: (e) => {
      const c = conflict(e);
      setAsking(null);
      setNote(e.message);
      if (c?.preview) setFresh(c.preview);
      setNewer(c?.newer ?? null);
      refresh();
    },
  });
  const discard = useMutation({
    mutationFn: () => post<undefined>(`/status/drafts/${d.draft}/discard`, {}),
    onSuccess: () => {
      announce(`Discarded ${d.title}`);
      refresh();
    },
    onError: (e) => {
      setAsking(null);
      setNote(e.message);
      refresh();
    },
  });
  const busy = publish.isPending || discard.isPending;
  const level = useLevel();
  const update = page.updates.includes(d.notice);
  const host = webUrl(page.url) ? new URL(page.url).host : page.url;
  return (
    <article className="draft" aria-labelledby={`dr-${d.draft}`}>
      <p className="dkind">
        {update ? `Update to ${d.kind} ${d.notice}` : `New ${d.kind}`}
        <span className="dim">draft {d.draft}</span>
      </p>
      <h4 id={`dr-${d.draft}`}>{shown(d.title)}</h4>
      <dl className="kv dkv">
        <dt>State</dt>
        <dd>{NOTICE_WORDS[d.state] ?? d.state}</dd>
        {d.kind === "incident" ? (
          <>
            <dt>Impact</dt>
            <dd>{IMPACT_WORDS[d.impact] ?? d.impact}</dd>
          </>
        ) : null}
        <dt>Components</dt>
        <dd>{d.components.length ? d.components.map((c) => `${shown(c.name)}: ${(STATE_WORDS[c.effect] ?? c.effect).toLowerCase()}`).join(", ") : "none"}</dd>
        {d.starts && d.ends ? (
          <>
            <dt>Window</dt>
            <dd className="mono">
              {stamp(d.starts)} to {stamp(d.ends)}
            </dd>
          </>
        ) : null}
        {d.started ? (
          <>
            <dt>Started</dt>
            <dd className="mono">{stamp(d.started)}</dd>
          </>
        ) : null}
      </dl>
      <p className="dbody">{shown(d.body)}</p>
      <p className="hint" title={stamp(d.created)}>
        Drafted by {author(d)}, {agoLong(d.created, now)}
      </p>
      {d.newer ? <p className="problem">Update {d.newer} of this notice was published after this draft, so publishing it here is refused. Discard it, or have its author draft again.</p> : null}
      {newer ? <Newer newer={newer} now={now} /> : null}
      {note ? (
        <p className="problem" role="alert">
          {note}
        </p>
      ) : null}
      <div className="acts">
        {asking === "publish" ? (
          <Confirm says={`Publish to ${host}? Readers see it at once.`} yes="Publish" busy={busy} onYes={() => publish.mutate(d.digest)} onNo={() => setAsking(null)} />
        ) : asking === "discard" ? (
          <Confirm says="Discard this draft? Readers never saw it." yes="Discard" busy={busy} onYes={() => discard.mutate()} onNo={() => setAsking(null)} />
        ) : (
          <>
            <button
              type="button"
              className="btn primary"
              disabled={busy || d.newer !== undefined || !reaches(level, "full")}
              onClick={() => {
                setNote(null);
                setAsking("publish");
              }}
            >
              Publish
            </button>
            <button
              type="button"
              className="btn"
              disabled={busy || !reaches(level, "triage")}
              onClick={() => {
                setNote(null);
                setAsking("discard");
              }}
            >
              Discard
            </button>
          </>
        )}
      </div>
    </article>
  );
}

function Newer({ newer: n, now }: { newer: StatusNewer; now: number }) {
  return (
    <div className="dnewer">
      <p className="hint">
        Update {n.id}, {n.words.toLowerCase()}
        {n.published ? `, published ${agoLong(n.published, now)}` : ""}
      </p>
      <p className="dbody">{shown(n.body)}</p>
    </div>
  );
}
