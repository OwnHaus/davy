import { execFileSync } from "node:child_process";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

// The rules pages, on what e2e/run.sh seeded: the project shop with two
// webhook channels to a closed local port and a GitHub one, the draft
// "new errors" that fired on shop's two issues, the paused "checkout
// storm" and the draft log.count rule "timeouts in logs", and the empty
// project kiosk.
//
// Nothing here reaches GitHub: the browser's request to open a ticket is
// answered in the browser, and so is the ticket the issue page then shows.
//
// With DAVY_RULES=off the server runs without --unstable-rules, and the
// second test checks that the pages, the link and the API are absent.

const BIN = need("DAVY_BIN");
const URL = need("DAVY_URL");
const DATA = need("DAVY_DATA");
const OFF = process.env.DAVY_RULES === "off";
/** Where to keep screenshots of the pages, when set. */
const SHOTS = process.env.DAVY_SHOTS;
const EMAIL = "rules@example.com";
const PASSWORD = "correct horse battery staple";

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`e2e/rules.spec.ts needs ${name}; e2e/run.sh sets it`);
  return value;
}

const davy = (...args: string[]) => execFileSync(BIN, [...args, "--data", DATA], { encoding: "utf8" });

async function noAxeViolations(page: Page, view: string, shot?: string) {
  for (const colorScheme of ["light", "dark"] as const) {
    await page.emulateMedia({ colorScheme });
    await page.waitForFunction(() => document.getAnimations().length === 0);
    const { violations } = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"]).analyze();
    expect(
      violations.flatMap((v) => v.nodes.map((n) => `${v.id} at ${n.target.join(" ")}: ${n.failureSummary ?? ""}`)),
      `axe on ${view}, ${colorScheme}`,
    ).toEqual([]);
    if (SHOTS && shot) await page.screenshot({ path: `${SHOTS}/${shot}-${colorScheme}.png` });
  }
  await page.emulateMedia({ colorScheme: "light" });
}

type Row = { actor: string; action: string; target: string | null; issue: number | null; outcome: string };

async function ledger(page: Page): Promise<Row[]> {
  const answer = await page.request.get(`${URL}/ui/api/ledger`);
  expect(answer.status()).toBe(200);
  return ((await answer.json()) as { rows: Row[] }).rows;
}

test("the rules pages list, explain and change rules, and the issue page opens a ticket by hand", async ({ page }) => {
  test.skip(OFF, "the server runs without --unstable-rules");
  test.setTimeout(120_000);
  const problems: string[] = [];
  page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));
  page.on("console", (m) => {
    if (m.text().includes("Content Security Policy")) problems.push(`CSP: ${m.text()}`);
  });
  await page.setViewportSize({ width: 1440, height: 1000 });

  const link = davy("user", "add", EMAIL, "--public-url", URL).match(/http\S*\/ui\/welcome#\S+/)?.[0];
  expect(link, "davy user add prints a welcome link").toBeTruthy();
  await page.goto(link!);
  await page.fill("#password", PASSWORD);
  await page.fill("#again", PASSWORD);
  await page.click("button[type=submit]");
  await expect(page).toHaveURL(`${URL}/ui/issues`);

  await test.step("the navigation leads to the list of every project's rules", async () => {
    const views = page.getByRole("navigation", { name: "Views" });
    await views.getByRole("link", { name: "Rules", exact: true }).click();
    await expect(page).toHaveURL(`${URL}/ui/rules`);
    await expect(views.getByRole("link", { name: "Rules", exact: true })).toHaveAttribute("aria-current", "page");
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("Rules");
    await expect(page).toHaveTitle("Rules - Davy");
    const rows = page.locator("table.rules tbody tr");
    await expect(rows).toHaveCount(3);
    await expect(rows.nth(0)).toContainText("new errors");
    await expect(rows.nth(0)).toContainText("a new issue opens with an event of level error or above");
    await expect(rows.nth(0)).toContainText("draft by cli");
    await expect(rows.nth(0)).toContainText("with each event");
    await expect(rows.nth(1)).toContainText("checkout storm");
    await expect(rows.nth(1)).toContainText("paused");
    await expect(rows.nth(2)).toContainText('at least 50 logs match "timeout" within 5 min');
    await noAxeViolations(page, "the list of rules", "rules");
  });

  await test.step("a project without a rule says how to add one", async () => {
    await page.getByRole("button", { name: "kiosk" }).click();
    await expect(page).toHaveURL(`${URL}/ui/rules?project=kiosk`);
    await expect(page.getByText("kiosk has no rule yet.")).toBeVisible();
    await expect(page.locator("pre.cmd")).toContainText("davy rule add --project kiosk");
    await noAxeViolations(page, "a project without rules", "rules-empty");
    await page.goto(`${URL}/ui/rules?project=nowhere`);
    await expect(page.getByText("There is no project nowhere.")).toBeVisible();
  });

  await test.step("a draft lists what it would have sent", async () => {
    await page.goto(`${URL}/ui/rules`);
    await page.getByRole("link", { name: "new errors" }).click();
    await expect(page).toHaveURL(/\/ui\/rules\/\d+$/);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("new errors");
    await expect(page).toHaveTitle("new errors - Davy");
    const firings = page.locator("table.firings tbody tr");
    await expect(firings).toHaveCount(2);
    await expect(firings.nth(0)).toContainText("would have sent");
    await expect(firings.nth(0)).toContainText("Timeout reading orders");
    await expect(firings.nth(1)).toContainText("TypeError: cart is undefined");
    await expect(page.getByRole("button", { name: "Make live" })).toBeVisible();
    await noAxeViolations(page, "a draft rule", "rule-draft");
  });

  await test.step("Make live shows the rule in full and asks which channels it tells", async () => {
    await page.getByRole("button", { name: "Make live" }).click();
    const dialog = page.getByRole("dialog", { name: "Make this rule live" });
    await expect(dialog).toBeVisible();
    await expect(dialog).toContainText("a new issue opens with an event of level error or above");
    await expect(dialog).toContainText("cli");
    const boxes = dialog.getByRole("checkbox");
    await expect(boxes).toHaveCount(3);
    const go = dialog.getByRole("button", { name: "Make live" });
    await expect(go).toBeDisabled();
    await noAxeViolations(page, "the Make live dialog", "rule-make-live");
    const opener = page.getByRole("button", { name: "Make live" });
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toBeHidden();
    await expect(opener, "Cancel gives focus back to the button that opened the dialog").toBeFocused();
    await opener.click();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(opener, "Escape gives focus back to the button that opened the dialog").toBeFocused();
    await opener.click();
    await boxes.first().check();
    await go.click();
    await expect(dialog).toBeHidden();
    const said = page.getByRole("status").filter({ hasText: "live" });
    await expect(said).toBeVisible();
    await expect(said, "focus waits on what the change said, as its button is gone").toBeFocused();
    await expect(page.getByRole("button", { name: "Pause" })).toBeVisible();
  });

  await test.step("a log count is offered no GitHub or Linear channel", async () => {
    await page.goto(`${URL}/ui/rules`);
    await page.getByRole("link", { name: "timeouts in logs" }).click();
    await page.getByRole("button", { name: "Make live" }).click();
    const dialog = page.getByRole("dialog", { name: "Make this rule live" });
    await expect(dialog.getByRole("checkbox")).toHaveCount(2);
    await expect(dialog).not.toContainText("GitHub");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toBeHidden();
  });

  await test.step("a draft whose removal stopped half way says so and offers no Resume", async () => {
    await page.route(/\/ui\/api\/rules\/3$/, async (route) => {
      const response = await route.fetch();
      const json = await response.json();
      json.state = "paused";
      json.expires_at = new Date(Date.now() + 3 * 86_400_000).toISOString();
      await route.fulfill({ response, json });
    });
    await page.reload();
    await expect(page.locator(".rkv")).toContainText("removal stopped half way, expires in 3 days");
    await expect(page.getByText("davy rule remove 3")).toBeVisible();
    await expect(page.getByRole("button", { name: "Resume" })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Make live" })).toHaveCount(0);
    await noAxeViolations(page, "a draft whose removal stopped half way", "rule-half-removed");
    await page.unrouteAll({ behavior: "wait" });
    await page.goto(`${URL}/ui/rules/1`);
  });

  await test.step("Pause and Resume change a live rule, each with a ledger row", async () => {
    await page.getByRole("button", { name: "Pause" }).click();
    await expect(page.getByRole("button", { name: "Resume" })).toBeVisible();
    await expect(page.locator(".racts [role=status]")).toHaveText(/^paused "new errors"/);
    await page.getByRole("button", { name: "Resume" }).click();
    await expect(page.getByRole("button", { name: "Pause" })).toBeVisible();
    await expect(page.locator(".racts [role=status]")).toHaveText(/^resumed "new errors"/);
    const rows = (await ledger(page)).filter((r) => r.actor === EMAIL && r.action.startsWith("rule_"));
    expect(rows.map((r) => [r.action, r.outcome])).toEqual([
      ["rule_resume", "done"],
      ["rule_pause", "done"],
      ["rule_live", "done"],
    ]);
  });

  await test.step("a rule that is not there says so", async () => {
    await page.goto(`${URL}/ui/rules/999`);
    await expect(page.getByRole("alert")).toHaveText("There is no rule 999.");
  });

  await test.step("the issue page opens a ticket by hand once asked, and forgets one", async () => {
    await page.goto(`${URL}/ui/issues/1`);
    const open = page.getByRole("button", { name: "Open in GitHub acme/shop" });
    await expect(open).toBeVisible();
    let asked: unknown = null;
    await page.route(/\/ui\/api\/issues\/1\/links$/, async (route) => {
      asked = route.request().postDataJSON();
      await route.fulfill({ json: { summary: "issue 1 gets a ticket in channel 3 (github)" } });
    });
    await open.click();
    const confirm = page.getByRole("group", { name: /^Open a ticket in GitHub acme\/shop\?/ });
    await expect(confirm).toBeVisible();
    await expect(confirm.getByRole("button", { name: "Cancel" })).toBeFocused();
    await noAxeViolations(page, "the question before a ticket opens", "issue-ticket-ask");
    await confirm.getByRole("button", { name: "Open" }).click();
    await expect(confirm).toBeHidden();
    expect(asked).toEqual({ channel: 3 });

    await page.route(/\/ui\/api\/issues\/1$/, async (route) => {
      const response = await route.fetch();
      const json = await response.json();
      json.links = [{ channel: 3, tracker: "github", state: "open", url: "https://github.com/acme/shop/issues/482", id: "#482", opened_at: new Date().toISOString(), by: EMAIL }];
      json.trackers = [];
      await route.fulfill({ response, json });
    });
    await page.reload();
    const ticket = page.getByRole("link", { name: "GitHub #482" });
    await expect(ticket).toHaveAttribute("href", "https://github.com/acme/shop/issues/482");
    await expect(ticket).toHaveAttribute("rel", "noreferrer noopener");
    if (SHOTS) await page.locator(".kv").first().screenshot({ path: `${SHOTS}/issue-tickets.png` });
    await page.getByRole("button", { name: "Forget" }).click();
    await expect(page.getByRole("group", { name: /^Forget this GitHub ticket\? It stays open in GitHub/ })).toBeVisible();
    await page.getByRole("button", { name: "Cancel" }).click();
    await page.unrouteAll({ behavior: "wait" });
  });

  await test.step("a ticket that failed for good leaves its reason by the tracker's button", async () => {
    await page.route(/\/ui\/api\/issues\/1$/, async (route) => {
      const response = await route.fetch();
      const json = await response.json();
      json.trackers = json.trackers.map((t: Record<string, unknown>) => ({ ...t, failed_at: new Date().toISOString(), failed: "GitHub answered 404: Not Found" }));
      await route.fulfill({ response, json });
    });
    await page.goto(`${URL}/ui/issues/1`);
    await expect(page.getByRole("button", { name: "Open in GitHub acme/shop" })).toBeVisible();
    await expect(page.locator(".tickets")).toContainText("the last ticket failed: GitHub answered 404: Not Found");
    await noAxeViolations(page, "a ticket that failed for good", "issue-ticket-failed");
    await page.unrouteAll({ behavior: "wait" });
  });

  await test.step("a ticket the server is asked to forget, which it does not have, is refused with the reason", async () => {
    await page.goto(`${URL}/ui/issues/1`);
    const answer = await page.request.post(`${URL}/ui/api/issues/1/links/remove`, { data: { channel: 3 }, headers: { origin: URL } });
    expect(answer.status()).toBe(409);
    const rows = (await ledger(page)).filter((r) => r.action === "tracker_unlink");
    expect(rows.map((r) => [r.actor, r.issue, r.target, r.outcome])).toEqual([[EMAIL, 1, "channel 3", "error"]]);
  });

  expect(problems).toEqual([]);
});

test("without --unstable-rules there is no rules page, link or API", async ({ page }) => {
  test.skip(!OFF, "the server runs with --unstable-rules");
  await page.goto(`${URL}/ui/login`);
  await page.fill("#email", EMAIL);
  await page.fill("#password", PASSWORD);
  await page.click("button[type=submit]");
  await expect(page).toHaveURL(`${URL}/ui/issues`);
  await expect(page.getByRole("navigation", { name: "Views" }).getByRole("link", { name: "Alerts", exact: true })).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Views" }).getByRole("link", { name: "Rules", exact: true })).toHaveCount(0);
  for (const path of ["/ui/api/rules", "/ui/api/rules/1"]) expect((await page.request.get(`${URL}${path}`)).status(), path).toBe(404);
  const post = await page.request.post(`${URL}/ui/api/rules/1/state`, { data: { state: "paused" }, headers: { origin: URL } });
  expect(post.status()).toBe(404);
  const view = (await (await page.request.get(`${URL}/ui/api/issues/1`)).json()) as Record<string, unknown>;
  expect(view.links).toBeUndefined();
  expect(view.trackers).toBeUndefined();
  await page.goto(`${URL}/ui/rules`);
  await expect(page.getByRole("heading", { level: 1 })).not.toHaveText("Rules");
  await page.goto(`${URL}/ui/issues/1`);
  await expect(page.getByText("Tickets", { exact: true })).toHaveCount(0);
});
