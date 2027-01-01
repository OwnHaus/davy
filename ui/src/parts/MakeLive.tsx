import { useLayoutEffect, useRef, useState } from "react";
import type { Channel, RuleDetail } from "../api/types";
import { shown } from "../lib/text";
import { KINDS } from "../pages/Alerts";

/** The most channels a rule tells, as `rules::Targets` takes them. */
const MOST = 5;

/** The channels a tracker takes: it opens a ticket for an issue, which only the issue kinds name. */
const TRACKERS: ReadonlySet<Channel["kind"]> = new Set(["github", "linear"]);

type Props = {
  rule: RuleDetail;
  /** The channels, or why they are not here yet: `null` while they load. */
  channels: Channel[] | null;
  channelsError: string | null;
  busy: boolean;
  error: string | null;
  onLive: (targets: number[]) => void;
  onClose: () => void;
};

/**
 * The dialog that makes a draft live. It says the rule in words and its name and query in full, as an
 * agent may have written them, and offers the confirmed channels of the rule's project and of every
 * project that the rule's kind can tell: GitHub and Linear only for a rule on issues, as the server
 * refuses them elsewhere. Closing it hands focus back to the button that opened it.
 */
export function MakeLive({ rule, channels, channelsError, busy, error, onLive, onClose }: Props) {
  const box = useRef<HTMLDialogElement>(null);
  const [ticked, setTicked] = useState<number[]>([]);
  const issues = rule.kind.startsWith("issue.");
  const offered = (channels ?? []).filter(
    (c) => c.confirmed && (c.project === null || c.project === rule.project) && (issues || !TRACKERS.has(c.kind)),
  );
  // A channel removed or unconfirmed since it was ticked is no longer sent.
  const picked = ticked.filter((id) => offered.some((c) => c.id === id));

  // A layout effect closes the dialog before React takes it out of the page, so the browser still
  // has the button that opened it to give focus back to.
  useLayoutEffect(() => {
    const d = box.current;
    if (d && !d.open) d.showModal();
    return () => {
      if (d?.open) d.close();
    };
  }, []);

  const shut = () => {
    box.current?.close();
    onClose();
  };
  const flip = (id: number, on: boolean) => setTicked((p) => (on ? [...p.filter((x) => picked.includes(x)), id] : p.filter((x) => x !== id)));

  return (
    <dialog
      ref={box}
      className="dlg"
      aria-labelledby="live-title"
      onCancel={(e) => {
        e.preventDefault();
        if (!busy) shut();
      }}
    >
      <form
        method="dialog"
        onSubmit={(e) => {
          e.preventDefault();
          if (picked.length) onLive(picked);
        }}
      >
        <h2 id="live-title">Make this rule live</h2>
        <dl className="kv">
          <dt>Name</dt>
          <dd className="full">{shown(rule.name)}</dd>
          <dt>Rule</dt>
          <dd className="full">{shown(rule.in_words)}</dd>
          {rule.condition.query === undefined ? null : (
            <>
              <dt>Query</dt>
              <dd className="full mono">{shown(rule.condition.query)}</dd>
            </>
          )}
          <dt>Made by</dt>
          <dd>{shown(rule.by)}</dd>
        </dl>
        <fieldset>
          <legend>Channels it tells, {MOST} at most</legend>
          {channelsError ? (
            <p className="problem" role="alert">{`The channels could not be read: ${channelsError}`}</p>
          ) : channels === null ? (
            <p className="none">Loading channels</p>
          ) : offered.length === 0 ? (
            <p className="none">{`${shown(rule.project)} has no confirmed channel ${issues ? "yet" : "this rule can tell (not GitHub or Linear)"}. Add one on the server with davy channel add, then come back.`}</p>
          ) : (
            offered.map((c) => {
              const on = picked.includes(c.id);
              return (
                <label key={c.id} className="ck">
                  <input type="checkbox" checked={on} disabled={busy || (!on && picked.length >= MOST)} onChange={(e) => flip(c.id, e.target.checked)} />
                  <span>
                    {KINDS[c.kind]} {shown(c.to)}
                    <span className="dim">
                      {" "}
                      channel {c.id}, {c.project === null ? "every project" : shown(c.project)}
                    </span>
                  </span>
                </label>
              );
            })
          )}
        </fieldset>
        <p className="dim">From now on each firing sends to these channels, at most {rule.max_per_hour} an hour. Pause stops it.</p>
        {error ? (
          <p className="problem" role="alert">
            {error}
          </p>
        ) : null}
        <div className="row">
          <button type="submit" className="btn primary" disabled={busy || picked.length === 0}>
            {busy ? "Making it live" : "Make live"}
          </button>
          <button type="button" className="btn" disabled={busy} onClick={shut}>
            Cancel
          </button>
        </div>
      </form>
    </dialog>
  );
}
