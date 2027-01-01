import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { post, queries } from "../api/client";
import { reaches, useLevel } from "../api/me";
import type { IssueLink, IssueTracker, RuleChanged } from "../api/types";
import { announce } from "../lib/live";
import { shown } from "../lib/text";
import { stamp } from "../lib/time";
import { KINDS } from "../pages/Alerts";
import { Confirm } from "../pages/Tokens";

type Asking = { what: "open" | "forget"; channel: number } | null;

/** A ticket by its tracker and id, `GitHub #482`, a link only to an https page. */
function Named({ link }: { link: IssueLink }) {
  const words = `${KINDS[link.tracker]} ${link.id ? shown(link.id) : "ticket"}`;
  if (link.state === "opening") return <span>{KINDS[link.tracker]} ticket opening</span>;
  if (!link.url?.startsWith("https://")) return <span>{words}</span>;
  return (
    <a href={link.url} target="_blank" rel="noreferrer noopener">
      {words}
    </a>
  );
}

/**
 * The tickets of an issue in GitHub and Linear, a button per tracker channel of its project without
 * one, and Forget for a ticket someone deleted. A row of the issue's summary.
 */
export function Tickets({ issue, links, trackers }: { issue: string; links: IssueLink[]; trackers: IssueTracker[] }) {
  const [asking, setAsking] = useState<Asking>(null);
  const change = useMutation({
    mutationFn: ({ what, channel }: NonNullable<Asking>) => post<RuleChanged>(`/issues/${encodeURIComponent(issue)}/links${what === "forget" ? "/remove" : ""}`, { channel }),
    onSuccess: (done) => {
      setAsking(null);
      announce(done.summary);
      void queries.invalidateQueries({ queryKey: ["issue", issue] });
      void queries.invalidateQueries({ queryKey: ["ledger"] });
    },
  });
  const level = useLevel();
  const busy = change.isPending || !reaches(level, "full");
  const ask = (a: Asking) => {
    change.reset();
    setAsking(a);
  };
  return (
    <>
      <dt>Tickets</dt>
      <dd className="tickets">
        {links.length === 0 && trackers.length === 0 ? <span className="none">no GitHub or Linear channel for this project</span> : null}
        {links.map((l) => (
          <div key={l.channel} className="tk">
            {asking?.what === "forget" && asking.channel === l.channel ? (
              <Confirm
                says={`Forget this ${KINDS[l.tracker]} ticket? It stays open in ${KINDS[l.tracker]}, and the next firing opens a new one.`}
                yes="Forget"
                busy={busy}
                onYes={() => change.mutate(asking)}
                onNo={() => ask(null)}
              />
            ) : (
              <>
                <Named link={l} />
                <span className="dim" title={stamp(l.opened_at)}>
                  by {shown(l.by)}
                </span>
                {l.state === "opening" ? null : (
                  <button type="button" className="btn" disabled={busy} onClick={() => ask({ what: "forget", channel: l.channel })}>
                    Forget
                  </button>
                )}
              </>
            )}
          </div>
        ))}
        {trackers.map((t) => (
          <div key={t.channel} className="tk">
            {asking?.what === "open" && asking.channel === t.channel ? (
              <Confirm
                says={`Open a ticket in ${KINDS[t.kind]} ${shown(t.to)}? It holds the issue's title, culprit and a link back.`}
                yes="Open"
                busy={busy}
                onYes={() => change.mutate(asking)}
                onNo={() => ask(null)}
              />
            ) : (
              <>
                <button type="button" className="btn" disabled={busy} onClick={() => ask({ what: "open", channel: t.channel })}>
                  Open in {KINDS[t.kind]} <span className="dim">{shown(t.to)}</span>
                </button>
                {t.failed ? (
                  <span className="problem" title={t.failed_at ? stamp(t.failed_at) : undefined}>
                    the last ticket failed: {shown(t.failed)}
                  </span>
                ) : null}
              </>
            )}
          </div>
        ))}
        {change.error ? (
          <p className="problem" role="alert">
            {change.error.message}
          </p>
        ) : null}
      </dd>
    </>
  );
}
