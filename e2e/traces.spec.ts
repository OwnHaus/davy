import { execFileSync } from "node:child_process";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

// The trace page on a server with --unstable-traces, on the checkout trace
// e2e/send-trace.mjs sent: a storefront calling the orders API, whose insert
// deadlocks.

const BIN = need("DAVY_BIN");
const URL = need("DAVY_URL");
const DATA = need("DAVY_DATA");
const TRACE = need("DAVY_TRACE");
/** Where to keep a light and a dark screenshot of the waterfall, when set. */
const SHOTS = process.env.DAVY_SHOTS;
const EMAIL = "traces@example.com";
const PASSWORD = "correct horse battery staple";
const INSERT = "a000000000000008";

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`e2e/traces.spec.ts needs ${name}; e2e/run.sh sets it`);
  return value;
}

const davy = (...args: string[]) => execFileSync(BIN, [...args, "--data", DATA], { encoding: "utf8" });

async function noAxeViolations(page: Page, view: string) {
  for (const colorScheme of ["light", "dark"] as const) {
    await page.emulateMedia({ colorScheme });
    await page.waitForFunction(() => document.getAnimations().length === 0);
    const { violations } = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"]).analyze();
    expect(
      violations.flatMap((v) => v.nodes.map((n) => `${v.id} at ${n.target.join(" ")}: ${n.failureSummary ?? ""}`)),
      `axe on ${view}, ${colorScheme}`,
    ).toEqual([]);
  }
  await page.emulateMedia({ colorScheme: "light" });
}

test("the waterfall shows the trace, opens a span, and links its error and logs", async ({ page }) => {
  test.setTimeout(90_000);
  const problems: string[] = [];
  page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));
  page.on("console", (m) => {
    if (m.text().includes("Content Security Policy")) problems.push(`CSP: ${m.text()}`);
  });
  await page.setViewportSize({ width: 1440, height: 900 });

  const link = davy("user", "add", EMAIL, "--public-url", URL).match(/http\S*\/ui\/welcome#\S+/)?.[0];
  expect(link, "davy user add prints a welcome link").toBeTruthy();
  await page.goto(link!);
  await page.fill("#password", PASSWORD);
  await page.fill("#again", PASSWORD);
  await page.click("button[type=submit]");
  await expect(page).toHaveURL(`${URL}/ui/issues`);

  const rows = page.locator("button.wrow");
  const insert = page.locator(`button.wrow[data-span="${INSERT}"]`);
  const panel = page.locator("aside.spanp");

  await test.step("the spans of both projects stand on one axis, indented by depth", async () => {
    await page.goto(`${URL}/ui/traces/${TRACE}`);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("POST /cart/checkout");
    await expect(page.locator(".ihead .tags")).toContainText("10 spans, 2 failed");
    await expect(page.locator(".ihead .sub")).toContainText("web, api");
    await expect(rows).toHaveCount(10);
    await expect(rows.first()).toHaveAccessibleName(/^POST \/cart\/checkout ?, storefront ?, error ?, level 1, starts at \+0 ms, lasts ?1\.84 s$/);
    // The insert is three calls deep, failed, and says so in words.
    await expect(insert.locator(".wn")).toHaveCSS("padding-left", "42px");
    await expect(insert.locator(".lv")).toHaveText("error");
    await expect(insert.locator(".wbar.err")).toHaveCount(1);
    await expect(page.locator(".wbar.err")).toHaveCount(2);
    await expect(page.locator(".tnotes")).toHaveCount(0);
  });

  await test.step("a click opens the span with every attribute and its error", async () => {
    await insert.click();
    await expect(page).toHaveURL(new RegExp(`[?&]span=${INSERT}`));
    await expect(insert).toHaveAttribute("aria-pressed", "true");
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("INSERT orders");
    await expect(panel.locator(".kv.tonal")).toContainText("INSERT INTO orders (cart_id, total) VALUES ($1, $2)");
    await expect(panel.getByRole("link", { name: /deadlock detected while inserting order/ })).toHaveCount(1);
    await noAxeViolations(page, "trace with a span open");
    if (SHOTS) {
      for (const colorScheme of ["light", "dark"] as const) {
        await page.emulateMedia({ colorScheme });
        await page.waitForFunction(() => document.getAnimations().length === 0);
        await page.screenshot({ path: `${SHOTS}/trace-${colorScheme}.png`, fullPage: true });
      }
      await page.emulateMedia({ colorScheme: "light" });
    }
  });

  await test.step("j and k walk the spans, Esc closes the panel", async () => {
    await page.keyboard.press("j");
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("ROLLBACK");
    await expect(page.locator(`button.wrow[data-span="a000000000000009"]`)).toBeFocused();
    await page.keyboard.press("k");
    await page.keyboard.press("k");
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("BEGIN");
    await page.keyboard.press("Escape");
    await expect(page).not.toHaveURL(/span=/);
    await expect(panel).toContainText("Pick a span");
  });

  await test.step("the trace's logs and error link back to the trace", async () => {
    const logs = page.locator(".lrow");
    await expect(logs).toHaveCount(3);
    await logs.filter({ hasText: "lock wait on orders" }).locator(".lhead").click();
    const trace = page.locator(".ldet a.tlink").first();
    await expect(trace).toHaveText(TRACE);
    await expect(page.getByRole("link", { name: "Search them in Logs" })).toHaveAttribute("href", new RegExp(`q=trace_id%3A${TRACE}`));
    await page.locator(".rl.er").getByRole("link").click();
    await expect(page).toHaveURL(/\/ui\/issues\/\d+\?event=c0ffee00c0ffee00c0ffee00c0ffee00/);
    const back = page.locator("a.tlink", { hasText: TRACE });
    await expect(back).toHaveCount(1);
    await back.click();
    await expect(page).toHaveURL(new RegExp(`/ui/traces/${TRACE}\\?at=`));
    await expect(rows).toHaveCount(10);
  });

  await test.step("a trace found nowhere says why", async () => {
    await page.goto(`${URL}/ui/traces/${"7".repeat(32)}`);
    await expect(page.locator(".tnotes")).toContainText("No span of this trace was found.");
    await noAxeViolations(page, "empty trace");
  });

  expect(problems).toEqual([]);
});
