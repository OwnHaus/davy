import { execFileSync } from "node:child_process";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

// The trace page, on the checkout trace
// e2e/send-trace.mjs sent: a storefront calling the orders API, whose insert
// deadlocks.

const BIN = need("DAVY_BIN");
const URL = need("DAVY_URL");
const DATA = need("DAVY_DATA");
const TRACE = need("DAVY_TRACE");
/** A trace of 505 spans, past the 500 the page shows. */
const WIDE = need("DAVY_WIDE");
/** Where to keep a light and a dark screenshot of the waterfall, when set. */
const SHOTS = process.env.DAVY_SHOTS;
const EMAIL = "traces@example.com";
const PASSWORD = "correct horse battery staple";
const INSERT = "a000000000000008";
/** The span id of a log line that no span of the trace has. */
const UNSENT = "a00000000000000b";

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
    await expect(logs).toHaveCount(4);
    await logs.filter({ hasText: "lock wait on orders" }).locator(".lhead").click();
    const trace = page.locator(".ldet a.tlink").first();
    await expect(trace).toHaveText(TRACE);
    // The search covers an hour either side of the trace, not the last hour.
    const search = page.getByRole("link", { name: "Search them in Logs" });
    await expect(search).toHaveAttribute("href", new RegExp(`q=trace_id%3A${TRACE}`));
    await expect(search).toHaveAttribute("href", /[?&]from=\d{19}(&|$)/);
    await expect(search).toHaveAttribute("href", /[?&]to=\d{19}(&|$)/);
    await page.locator(".rl.er").getByRole("link").click();
    await expect(page).toHaveURL(/\/ui\/issues\/\d+\?event=c0ffee00c0ffee00c0ffee00c0ffee00/);
    const back = page.locator("a.tlink", { hasText: TRACE });
    await expect(back).toHaveCount(1);
    await back.click();
    await expect(page).toHaveURL(new RegExp(`/ui/traces/${TRACE}\\?at=`));
    await expect(rows).toHaveCount(10);
  });

  await test.step("a log's span that was never sent is named, not dropped", async () => {
    await page.goto(`${URL}/ui/traces/${TRACE}`);
    const line = page.locator(".lrow").filter({ hasText: "order retry queued" });
    await line.locator(".lhead").click();
    await line.locator(".ldet a.tlink", { hasText: UNSENT }).click();
    await expect(page).toHaveURL(new RegExp(`[?&]span=${UNSENT}`));
    await expect(panel).toContainText(`Span ${UNSENT} is not among the spans of this trace.`);
  });

  await test.step("a trace past 500 spans says so and names a span past them", async () => {
    await page.goto(`${URL}/ui/traces/${WIDE}`);
    await expect(rows).toHaveCount(500);
    await expect(page.locator(".tnotes")).toContainText(
      "The trace has 505 spans. These are the 500 that started first; the slowest of the other 5 are listed below the waterfall.",
    );
    await expect(page.locator(".rl.sl")).toHaveCount(5);
    await page.goto(`${URL}/ui/traces/${WIDE}?span=b000000000000003`);
    await expect(panel).toContainText("Span b000000000000003 is past the first 500 spans");
  });

  await test.step("on a phone the picked span is a sheet in view", async () => {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto(`${URL}/ui/traces/${TRACE}`);
    await expect(panel).toBeHidden();
    await insert.click();
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("INSERT orders");
    await expect(panel).toBeInViewport();
    await page.keyboard.press("j");
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("ROLLBACK");
    await expect(page.locator(`button.wrow[data-span="a000000000000009"]`)).toBeInViewport();
    await noAxeViolations(page, "trace on a phone with a span open");
    await panel.getByRole("button", { name: "Close" }).click();
    await expect(panel).toBeHidden();
    await page.setViewportSize({ width: 1440, height: 900 });
  });

  await test.step("a trace found nowhere says why", async () => {
    await page.goto(`${URL}/ui/traces/${"7".repeat(32)}`);
    await expect(page.locator(".tnotes")).toContainText("No span of this trace was found.");
    await noAxeViolations(page, "empty trace");
  });

  await test.step("the Uptime page of a server with no window names the command that adds one", async () => {
    const list = page.waitForResponse((r) => r.url().endsWith("/ui/api/monitors") && r.ok());
    const windows = page.waitForResponse((r) => r.url().endsWith("/ui/api/maintenance") && r.ok());
    await page.goto(`${URL}/ui/monitors`);
    expect(await (await list).json()).not.toHaveProperty("uptime");
    expect(await (await windows).json()).toEqual({ windows: [] });
    const maintenance = page.getByRole("region", { name: "Maintenance" });
    await expect(maintenance).toContainText("No maintenance window.");
    await expect(maintenance).toContainText("davy maintenance add --project my-app --for 30m");
  });

  expect(problems).toEqual([]);
});
