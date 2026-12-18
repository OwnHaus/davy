/**
 * The series hues in the order projects take them, spread so neighbours
 * differ. The greens (3 and 6) come last: a green dot already means resolved,
 * so they are only used once the other six are taken.
 */
const ORDER = [1, 2, 7, 5, 4, 8, 3, 6];

/**
 * The hue of a project: its place in the sorted list of every project, so
 * each project of the first eight has a hue of its own and keeps it on every
 * page. A slug that is not in the list gets the gray of Other.
 */
export function projectHue(slugs: readonly string[], slug: string): string {
  const i = [...slugs].sort().indexOf(slug);
  return i < 0 ? "var(--s0)" : `var(--s${ORDER[i % ORDER.length]})`;
}
