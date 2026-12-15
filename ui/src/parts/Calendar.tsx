// A calendar of UTC days: a column per week, a row per weekday from Monday,
// each day a square in one of the five brass steps. The usage page's
// Activity and the issue page's 14 weeks draw it; each says what a day
// counts and how to read it out.

import { useLayoutEffect, useRef, type KeyboardEvent, type SVGProps } from "react";
import { day } from "../lib/time";

const WEEKDAYS = ["Mon", "", "Wed", "", "Fri", "", ""];
const SIZE = 20;
const GAP = 5;
const LEFT = 34;
const TOP = 18;

/** The weekday of the UTC day `2026-12-14`, 0 for Monday. */
const weekday = (iso: string) => (new Date(`${iso}T00:00:00Z`).getUTCDay() + 6) % 7;
/** `Dec 14` of the UTC day `2026-12-14`. */
export const dayOf = (iso: string) => day(Date.parse(`${iso}T00:00:00Z`));

/** The square of a step, for a legend. */
export function Square({ step, x = 0, gone = false }: { step: number; x?: number; gone?: boolean }) {
  return <rect className={`sq a${step}${gone ? " gone" : ""}`} x={x} y={0} width={SIZE} height={SIZE} rx={4} />;
}

/** Five squares, from the least step to the most. */
export function Steps() {
  return (
    <svg width={5 * (SIZE + 4) - 4} height={SIZE} aria-hidden="true">
      {[1, 2, 3, 4, 5].map((k) => (
        <Square key={k} step={k} x={(k - 1) * (SIZE + 4)} />
      ))}
    </svg>
  );
}

type Props = {
  /** UTC days, `2026-12-14`, oldest first. */
  days: string[];
  /** The step of each day, 0 to 5. */
  steps: number[];
  label: string;
  /** The day picked, by the pointer or the keys. */
  at: number | null;
  /** A day picked, with its square, or none. */
  onPick: (at: number | null, square?: SVGRectElement) => void;
  /** More of a day's square: a class, data the readout reads. */
  more?: (i: number) => SVGProps<SVGRectElement>;
};

export function Calendar({ days, steps, label, at, onPick, more }: Props) {
  const wrap = useRef<HTMLDivElement>(null);
  const svg = useRef<SVGSVGElement>(null);
  // A screen narrower than the grid scrolls it, and opens on today.
  useLayoutEffect(() => {
    if (wrap.current) wrap.current.scrollLeft = wrap.current.scrollWidth;
  }, [days.length]);
  const first = days[0] ? weekday(days[0]) : 0;
  const col = (i: number) => Math.floor((i + first) / 7);
  const cols = col(days.length - 1) + 1;
  const x = (i: number) => LEFT + col(i) * (SIZE + GAP);
  const y = (i: number) => TOP + ((i + first) % 7) * (SIZE + GAP);
  const square = (i: number) => svg.current?.querySelectorAll<SVGRectElement>("rect.sq")[i];
  const onKey = (e: KeyboardEvent) => {
    const from = at ?? days.length - 1;
    const to = { ArrowLeft: from - 7, ArrowRight: from + 7, ArrowUp: from - 1, ArrowDown: from + 1, Home: 0, End: days.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    // A step past either end keeps the day, so a week step keeps its row.
    if (to < 0 || to >= days.length) return;
    const picked = square(to);
    picked?.scrollIntoView({ block: "nearest", inline: "nearest" });
    onPick(to, picked);
  };
  // A month is named above the first column it starts in. The first day's
  // month is named too, unless another starts in the same column.
  const starts = days.flatMap((d, i) => (i > 0 && d.slice(5, 7) !== days[i - 1]?.slice(5, 7) ? [i] : []));
  const shared = starts[0] !== undefined && col(starts[0]) === 0;
  const months = days.length === 0 || shared ? starts : [0, ...starts];
  return (
    <div className="act" ref={wrap}>
      <svg
        ref={svg}
        width={LEFT + cols * (SIZE + GAP) - GAP}
        height={TOP + 7 * (SIZE + GAP) - GAP}
        role="group"
        tabIndex={0}
        aria-label={label}
        onKeyDown={onKey}
        onFocus={(e) => {
          const i = at ?? days.length - 1;
          if (e.currentTarget.matches(":focus-visible")) onPick(i, square(i));
        }}
        onBlur={() => onPick(null)}
      >
        <g aria-hidden="true">
          {WEEKDAYS.map((w, r) =>
            w ? (
              <text key={w} x={0} y={TOP + r * (SIZE + GAP) + SIZE - 3}>
                {w}
              </text>
            ) : null,
          )}
          {months.map((i) => (
            <text key={i} x={x(i)} y={10}>
              {dayOf(days[i] ?? "").split(" ")[0]}
            </text>
          ))}
          {days.map((d, i) => {
            const own = more?.(i);
            return (
              <rect
                key={d}
                {...own}
                className={`sq a${steps[i] ?? 0}${own?.className ? ` ${own.className}` : ""}${at === i ? " on" : ""}`}
                x={x(i)}
                y={y(i)}
                width={SIZE}
                height={SIZE}
                rx={4}
                onPointerEnter={(e) => onPick(i, e.currentTarget)}
                onPointerLeave={() => onPick(null)}
              />
            );
          })}
        </g>
      </svg>
    </div>
  );
}
