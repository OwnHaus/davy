import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";
import path from "node:path";

// The public status page and one incident's page, as e2e/status.mjs left
// them: a component in a major outage and a resolved incident.

const PAGE = need("DAVY_STATUS_URL");
const INCIDENT = need("DAVY_INCIDENT");
/** Where to keep a light and a dark screenshot of the page, when set. */
const SHOTS = process.env.DAVY_SHOTS;

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`e2e/status.spec.ts needs ${name}; e2e/status.mjs sets it`);
  return value;
}

async function noAxeViolations(page: Page, view: string) {
  for (const colorScheme of ["light", "dark"] as const) {
    await page.emulateMedia({ colorScheme });
    await page.waitForFunction(() => document.getAnimations().length === 0);
    const { violations, passes } = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"]).analyze();
    expect(
      violations.flatMap((v) => v.nodes.map((n) => `${v.id} at ${n.target.join(" ")}: ${n.failureSummary ?? ""}`)),
      `axe on ${view}, ${colorScheme}`,
    ).toEqual([]);
    console.log(`status page: axe on ${view}, ${colorScheme}: 0 violations, ${passes.length} rules passed`);
    if (SHOTS) await page.screenshot({ path: path.join(SHOTS, `${view}-${colorScheme}.png`), fullPage: true });
  }
  await page.emulateMedia({ colorScheme: "light" });
}

test("the status page and an incident's page pass axe in light and dark", async ({ page }) => {
  const problems: string[] = [];
  page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));
  page.on("console", (m) => {
    if (m.text().includes("Content Security Policy")) problems.push(`CSP: ${m.text()}`);
  });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(PAGE);
  await expect(page.getByText("Major outage").first()).toBeVisible();
  await expect(page.getByText("Checkout is down").first()).toBeVisible();
  await noAxeViolations(page, "status");
  await page.goto(`${PAGE}/incidents/${INCIDENT}`);
  await expect(page.getByText("Payments work again.")).toBeVisible();
  await noAxeViolations(page, "incident");
  expect(problems).toEqual([]);
});
