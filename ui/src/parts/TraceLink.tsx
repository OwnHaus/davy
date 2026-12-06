// A trace id that opens its trace, when the server runs with traces. Without
// them it stays the text it was in 0.5.2.

import { Link } from "@tanstack/react-router";
import { useTraces } from "../api/me";
import { shown } from "../lib/text";

const TRACE = /^[0-9a-f]{32}$/;
const SPAN = /^[0-9a-f]{16}$/;

type Props = {
  trace: string;
  /** When the trace ran, so the read starts on its day. */
  at?: string | undefined;
  span?: string | null | undefined;
  /** What the link says, already passed through `shown`; the id when not given. */
  text?: string | undefined;
};

export function TraceLink({ trace, at, span, text }: Props) {
  const on = useTraces();
  const words = text ?? shown(trace);
  if (!on || !TRACE.test(trace) || /^0+$/.test(trace)) return <span className="mono">{words}</span>;
  const open = span !== null && span !== undefined && SPAN.test(span) ? span : undefined;
  return (
    <Link className="mono tlink" to="/traces/$id" params={{ id: trace }} search={{ at, span: open }}>
      {words}
    </Link>
  );
}
