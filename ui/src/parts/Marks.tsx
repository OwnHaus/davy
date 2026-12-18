import { useQuery } from "@tanstack/react-query";
import { get } from "../api/client";
import type { Delivery, Project, State, Status } from "../api/types";
import { projectHue } from "../lib/hues";
import { shown } from "../lib/text";
import { stamp } from "../lib/time";
import { Icon, type IconName } from "./Icon";

const LEVEL_ICON: Record<string, IconName> = { fatal: "fatal", error: "error", warning: "warning", warn: "warning" };

/** A level with its shape, so the level never rests on color alone. */
export function Level({ level }: { level: string }) {
  const icon = LEVEL_ICON[level] ?? "info";
  const tone = icon === "info" ? "info" : icon;
  return (
    <span className={`lv lv-${tone}`}>
      <Icon name={icon} />
      <span>{shown(level)}</span>
    </span>
  );
}

export function StatusMark({ status }: { status: Status }) {
  return (
    <span className={`stt st-${status}`}>
      <Icon name={status} />
      <span>{status}</span>
    </span>
  );
}

/** The status as a dot and a word, for lists that read like an inbox. */
export function StatusDot({ status }: { status: Status }) {
  return (
    <span className={`stt st-${status}`}>
      <i className={`sdot sd-${status}`} aria-hidden="true" />
      <span>{status}</span>
    </span>
  );
}

/** A project keeps one hue, chosen from its place among all projects, so it reads the same in every list. */
export function ProjectDot({ slug }: { slug: string }) {
  const projects = useQuery({ queryKey: ["projects"], queryFn: () => get<Project[]>("/projects"), staleTime: 60_000 });
  const color = projectHue(projects.data?.map((p) => p.slug) ?? [], slug);
  return <i className="pdot" style={{ background: color }} aria-hidden="true" />;
}

/** Plain words, not a badge: a discarded issue keeps its status and only stops storing events. */
export function Discarded({ at }: { at: string }) {
  return (
    <span className="dsc" title={`Discarded ${stamp(at)}: new events are counted, not stored`}>
      discarded
    </span>
  );
}

export function Regressed() {
  return (
    <span className="reg flush" title="Regressed: was resolved, seen again">
      <Icon name="regress" />
      regressed
    </span>
  );
}


const STATE_ICON: Record<State, IconName> = { up: "up", failing: "warning", down: "error", pending: "pending" };

/** A monitor's state with its shape, so down never rests on color alone. */
export function StateMark({ state }: { state: State }) {
  return (
    <span className={`stt ms-${state}`}>
      <Icon name={STATE_ICON[state]} />
      <span>{state}</span>
    </span>
  );
}

const DELIVERY_ICON: Record<Delivery, IconName> = { sent: "check", waiting: "pending", failed: "error" };

export function DeliveryMark({ delivery }: { delivery: Delivery }) {
  return (
    <span className={`stt dl-${delivery}`}>
      <Icon name={DELIVERY_ICON[delivery]} />
      <span>{delivery}</span>
    </span>
  );
}

/** Whether one check passed. */
export function CheckMark({ ok }: { ok: boolean }) {
  return (
    <span className={`stt ${ok ? "ck-ok" : "ck-failed"}`}>
      <Icon name={ok ? "check" : "error"} />
      <span>{ok ? "passed" : "failed"}</span>
    </span>
  );
}
