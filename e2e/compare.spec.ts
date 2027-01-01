import { execFileSync } from "node:child_process";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Locator, type Page } from "@playwright/test";

// The compare page, on what e2e/send-cohorts.mjs sent: shop@1.4.2 and
// shop@1.5.0 with events, sessions and entry spans of two services in two
// regions and two environments, the project billing, and kiosk's issue of a
// release and the empty release.
//
// The budgets of a real server are fixed, so a cut and a 429 are answers
// changed in the browser; every other answer is the server's own.

const BIN = need("DAVY_BIN");
const URL = need("DAVY_URL");
const DATA = need("DAVY_DATA");
/** Where to keep screenshots of the page, the navigation and the issue page's link, when set. */
const SHOTS = process.env.DAVY_SHOTS;
const EMAIL = "compare@example.com";
const PASSWORD = "correct horse battery staple";
const OLD = "shop@1.4.2";
const NEW = "shop@1.5.0";

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`e2e/compare.spec.ts needs ${name}; e2e/run.sh sets it`);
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

/** The number a card gives for `name`, with its change when there is one. */
const row = (card: Locator, name: string) => card.locator("dt", { hasText: new RegExp(`^${name}$`) }).locator("xpath=following-sibling::dd[1]");

/** Fills the values from the baseline on, adding fields as needed. */
async function values(page: Page, list: string[]) {
  for (const [i, v] of list.entries()) {
    const field = page.locator(`#cmp-v${i}`);
    if ((await field.count()) === 0) await page.getByRole("button", { name: "Add value" }).click();
    await field.fill(v);
  }
}

const cards = (page: Page) => page.locator("section.cmp-card");

/** Answers the comparison through `edit`, so the browser sees a state the real server reaches only under load. */
async function answerWith(page: Page, edit: (json: Record<string, any>) => void) {
  await page.route(/\/ui\/api\/compare\?/, async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    edit(json);
    await route.fulfill({ response, json });
  });
}

/**
 * Each card's rows sit on the lines of its neighbours': the top of every
 * row name in the first `n` cards, which share a grid row, is the same.
 */
async function rowsLineUp(page: Page, n: number) {
  const tops = await cards(page).evaluateAll(
    (all, n) => all.slice(0, n).map((card) => [...card.querySelectorAll("dt")].map((dt) => Math.round(dt.getBoundingClientRect().top))),
    n,
  );
  for (const top of tops.slice(1)) expect(top).toEqual(tops[0]);
  // Nothing in a card runs past its edge, and the table for screen readers, clipped to a pixel, widens none.
  // A chart takes its new width once its box reports the resize, so this waits for that.
  await expect.poll(() => cards(page).evaluateAll((all) => all.filter((card) => card.scrollWidth > card.clientWidth).length)).toBe(0);
  const over = await cards(page).evaluateAll((all) =>
    all.flatMap((card, i) => {
      const edge = card.getBoundingClientRect().right;
      return [...card.querySelectorAll("*")]
        .filter((el) => !el.closest(".sr-only") && el.getBoundingClientRect().right > edge + 0.5)
        .map((el) => `card ${i}: ${el.tagName.toLowerCase()}.${el.getAttribute("class") ?? ""} "${(el.textContent ?? "").slice(0, 40)}"`);
    }),
  );
  expect(over).toEqual([]);
}

async function compare(page: Page, names: string[]) {
  await page.getByRole("button", { name: "Compare", exact: true }).click();
  await expect(cards(page).getByRole("heading", { level: 2 })).toHaveText(names);
}

test("the compare page compares each dimension, a cohort that matched nothing, a refusal and a cut", async ({ page }) => {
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

  await test.step("the navigation leads to the page, with no comparison yet: the builder and one sentence", async () => {
    const views = page.getByRole("navigation", { name: "Views" });
    if (SHOTS) await views.screenshot({ path: `${SHOTS}/compare-nav.png` });
    await views.getByRole("link", { name: "Compare", exact: true }).click();
    await expect(page).toHaveURL(`${URL}/ui/compare`);
    await expect(views.getByRole("link", { name: "Compare", exact: true })).toHaveAttribute("aria-current", "page");
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("Compare");
    await expect(page).toHaveTitle("Compare - Davy");
    await expect(page.getByText("Pick a dimension and 2 to 6 values to compare them side by side.")).toBeVisible();
    await page.getByLabel("Project").selectOption("shop");
    await expect(page.getByLabel("Compare by")).toHaveValue("release");
    await expect(page.locator("datalist#cmp-known option")).toHaveCount(2);
    await noAxeViolations(page, "the empty compare page");
  });

  await test.step("a value given twice is marked before any request, and Compare says why it waits", async () => {
    await page.getByLabel("Compare by").selectOption("environment");
    const go = page.getByRole("button", { name: "Compare", exact: true });
    await expect(go).toBeDisabled();
    await expect(page.locator(".cmp-go .hint")).toHaveText("Pick at least 2 values");
    await values(page, ["production", "production"]);
    await expect(page.locator("#cmp-v1")).toHaveAttribute("aria-invalid", "true");
    await expect(page.locator("#cmp-v1")).toHaveAccessibleDescription("Given twice");
    await expect(page.locator(".cmp-go .hint")).toHaveText("A value is given twice");
    await expect(go).toBeDisabled();
    await page.getByRole("button", { name: "Remove value 2" }).click();
    await expect(page.locator("#cmp-v1")).toHaveCount(0);
    // Focus goes to the field left, not to the page.
    await expect(page.locator("#cmp-v0")).toBeFocused();
    await expect(go).toHaveAccessibleDescription("Pick at least 2 values");
    await expect(page.locator("#cmp-why")).toHaveAttribute("role", "status");
  });

  await test.step("release with no values compares the two newest releases", async () => {
    await page.getByLabel("Compare by").selectOption("release");
    await page.getByRole("button", { name: "Remove the baseline" }).click();
    await compare(page, [NEW, OLD]);
    await expect(page).toHaveURL(`${URL}/ui/compare?project=shop&dimension=release&since=7d`);
    await expect(page.locator(".cmp-answer .lede")).toContainText("the two newest releases of shop");
    await expect(page.locator("#cmp-v0")).toHaveValue(NEW);
    await expect(page.locator("#cmp-v1")).toHaveValue(OLD);
    // The gate and the cards call the same release the baseline: the older one, whichever card is first.
    await expect(page.locator(".gate")).toContainText(`against ${OLD}`);
    await expect(cards(page).nth(1).locator(".cmp-sub")).toContainText("Baseline.");
    await expect(cards(page).nth(0).locator(".cmp-sub")).not.toContainText("Baseline.");
    await expect(cards(page).nth(0).locator(".cmp-big")).toContainText(`vs ${OLD}`);
  });

  await test.step("two releases side by side: errors, sessions and latency against the baseline", async () => {
    await values(page, [OLD, NEW]);
    await compare(page, [OLD, NEW]);
    await expect(page).toHaveURL(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}&since=7d`);
    const [base, next] = [cards(page).nth(0), cards(page).nth(1)];
    await expect(base.getByRole("heading", { level: 2 })).toBeFocused();
    await expect(base.locator(".cmp-sub")).toContainText("Baseline.");
    await expect(row(base, "Events")).toHaveText("8");
    await expect(row(next, "Events")).toHaveText("9");
    await expect(row(next, "Issues")).toHaveText("2");
    await expect(next.locator(".cmp-issues li", { hasText: "RangeError" })).toContainText("only here");
    await expect(next.locator(".cmp-issues a").first()).toHaveAttribute("href", /\/ui\/issues\/\d+$/);
    await expect(row(base, "Started")).toHaveText("30");
    await expect(row(next, "Started")).toHaveText("20");
    await expect(base.locator(".cmp-big")).toHaveText("96.66%");
    await expect(next.locator(".cmp-big")).toHaveText(`85%−11.66 pt vs ${OLD}`);
    await expect(next.locator(".cmp-big .cmp-d")).toHaveClass(/worse/);
    await expect(base.locator(".cmp-block", { hasText: "Latency" }).locator("h3")).toHaveText("Latency 150 entry spans");
    await expect(next.locator(".cmp-block", { hasText: "Latency" }).locator("h3")).toHaveText("Latency 70 entry spans");
    await expect(row(base, "p99")).not.toContainText("fewer");
    await expect(row(next, "p99")).toHaveText("fewer than 100 spans");
    await expect(row(next, "p50")).toContainText(`vs ${OLD}`);
    await expect(row(base, "p50")).not.toContainText("vs");
    // Each card draws its spans on the shared edges, and a table says the same.
    for (const card of [base, next]) {
      await expect(card.getByRole("img")).toHaveAttribute("aria-label", /^Durations from \S+ \S+ to \S+ \S+, median \S+ \S+, p95 \S+ \S+$/);
      await expect(card.locator(".sr-only caption")).toHaveText(/^Spans of shop@1\.\d\.\d per duration$/);
    }
    await noAxeViolations(page, "two releases");
    if (SHOTS) {
      // The page scrolls inside the shell, so the window grows to hold it whole.
      await page.setViewportSize({ width: 1440, height: 1500 });
      for (const colorScheme of ["light", "dark"] as const) {
        await page.emulateMedia({ colorScheme });
        await page.waitForFunction(() => document.getAnimations().length === 0);
        await page.screenshot({ path: `${SHOTS}/compare-${colorScheme}.png` });
      }
      await page.emulateMedia({ colorScheme: "light" });
      await page.setViewportSize({ width: 1440, height: 1000 });
    }
  });

  await test.step("rows line up at 3 columns and at 720 px, a long name cut with an ellipsis", async () => {
    const long = `${NEW}+build.2026-12-16.a1b2c3d4e5f60718293a4b5c6d7e8f9012345678`;
    await answerWith(page, (json) => {
      // The third value matched nothing; it answers as the second, under a long name.
      json.cohorts[2] = { ...json.cohorts[1], value: long };
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}&value=x&since=7d`);
    await expect(cards(page)).toHaveCount(3);
    await expect(cards(page).nth(2).getByRole("heading", { level: 2 })).toHaveAttribute("title", long);
    await rowsLineUp(page, 3);
    await page.setViewportSize({ width: 720, height: 1500 });
    await rowsLineUp(page, 2);
    if (SHOTS) {
      await page.waitForFunction(() => document.getAnimations().length === 0);
      await page.screenshot({ path: `${SHOTS}/compare-720.png` });
    }
    await page.setViewportSize({ width: 1440, height: 1000 });
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("a linked until goes when another window is picked", async () => {
    const hour = (ms: number) => new Date(Math.floor(ms / 3_600_000) * 3_600_000).toISOString().replace(".000", "");
    const [since, until] = [hour(Date.now() - 3 * 86_400_000), hour(Date.now() + 3_600_000)];
    await page.goto(
      `${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}&since=${since}&until=${until}`,
    );
    await expect(cards(page)).toHaveCount(2);
    await expect(page.getByLabel("Window")).toHaveValue(since);
    await page.getByLabel("Window").selectOption("24h");
    await compare(page, [OLD, NEW]);
    await expect(page).toHaveURL(
      `${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}&since=24h`,
    );
  });

  await test.step("a project removed since the link was made shows in the builder as linked", async () => {
    await page.goto(`${URL}/ui/compare?project=gone&dimension=release&value=a&value=b`);
    await expect(page.getByRole("alert")).toBeVisible();
    await expect(page.getByLabel("Project")).toHaveValue("gone");
    await expect(page.getByLabel("Compare by")).toHaveValue("release");
    await page.getByLabel("Project").selectOption("shop");
  });

  await test.step("environments", async () => {
    await page.getByLabel("Compare by").selectOption("environment");
    await values(page, ["production", "staging"]);
    await compare(page, ["production", "staging"]);
    await expect(row(cards(page).nth(0), "Events")).toHaveText("15");
    await expect(row(cards(page).nth(1), "Events")).toHaveText("2");
    await expect(row(cards(page).nth(1), "Started")).toHaveText("6");
  });

  await test.step("projects, without the project field", async () => {
    await page.getByLabel("Compare by").selectOption("project");
    await expect(page.getByLabel("Project")).toHaveCount(0);
    await values(page, ["shop", "billing"]);
    await compare(page, ["shop", "billing"]);
    await expect(page).toHaveURL(/\/ui\/compare\?dimension=project&value=shop&value=billing&since=7d$/);
    await expect(row(cards(page).nth(1), "Events")).toHaveText("3");
    await expect(cards(page).nth(1).locator(".cmp-block", { hasText: "Latency" }).locator("h3")).toHaveText("Latency 25 entry spans");
  });

  await test.step("services, by their spans only", async () => {
    await page.getByLabel("Compare by").selectOption("service");
    await page.getByLabel("Project").selectOption("shop");
    await values(page, ["storefront", "orders-api"]);
    await compare(page, ["storefront", "orders-api"]);
    await expect(page.locator(".cmp-notes")).toContainText(
      "Services and span attributes are compared by their spans only. Errors and sessions are counted per release, environment and project.",
    );
    await expect(cards(page).locator(".cmp-block h3", { hasText: "Errors" })).toHaveCount(0);
    await expect(cards(page).nth(0).locator(".cmp-block h3")).toHaveText("Latency 160 entry spans");
    await expect(cards(page).nth(1).locator(".cmp-block h3")).toHaveText("Latency 60 entry spans");
  });

  await test.step("a span attribute, typed, and every span with All spans", async () => {
    await page.getByLabel("Compare by").selectOption("attributes");
    await page.getByLabel("Attribute").fill("resource.cloud.region");
    await values(page, ["eu-central-1", "us-east-1"]);
    await page.getByLabel("All spans").check();
    await compare(page, ["eu-central-1", "us-east-1"]);
    await expect(page).toHaveURL(/dimension=attributes\.resource\.cloud\.region&value=eu-central-1&value=us-east-1&since=7d&all=1$/);
    await expect(cards(page).nth(0).locator(".cmp-block h3")).toHaveText("Latency 160 spans");
    await expect(cards(page).nth(1).locator(".cmp-block h3")).toHaveText("Latency 60 spans");
    await noAxeViolations(page, "a span attribute");
  });

  await test.step("a cohort that matched nothing says so and links the values seen", async () => {
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=shop%401.9.9&since=7d`);
    await expect(cards(page).getByRole("heading", { level: 2 })).toHaveText([OLD, "shop@1.9.9"]);
    const empty = cards(page).nth(1);
    await expect(empty.locator(".cmp-empty")).toContainText("Nothing in this window.");
    await empty.getByRole("link", { name: "the values seen in this window" }).click();
    await expect(page.locator("#cmp-seen")).toBeFocused();
    await expect(page.locator(".cmp-seen li")).toHaveText([NEW, OLD]);
    await noAxeViolations(page, "a cohort that matched nothing");
  });

  await test.step("a refusal shows the tool's text under the builder", async () => {
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${"r".repeat(201)}&value=${encodeURIComponent(OLD)}`);
    await expect(page.getByRole("alert")).toHaveText(/at most 200 characters, and this one has 201/);
    await expect(cards(page)).toHaveCount(0);
  });

  await test.step("a cut: a note for each source cut and for the users left out, and blocks read in part", async () => {
    await answerWith(page, (json) => {
      json.unscanned_to = { errors: "2026-12-12T14:00:00Z", sessions: "2026-12-12T15:00:00Z", spans: "2026-12-12T14:00:00Z" };
      json.users_cut = true;
      for (const c of json.cohorts) delete c.users;
      // 16 events against 8 over the same hours, and 800 per 1,000 sessions against 266.67.
      json.cohorts[1].errors.events = 16;
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}`);
    const notes = page.locator(".cmp-notes");
    await expect(notes).toContainText("Errors that arrived before Dec 12 14:00 UTC were not all read: a shorter window reads them all.");
    await expect(notes).toContainText("Sessions that arrived before Dec 12 15:00 UTC were not all read: a shorter window reads them all.");
    await expect(notes).toContainText("Spans that end before Dec 12 14:00 UTC were not all read: a shorter window reads them all.");
    await expect(notes).toContainText("Users are left out");
    const [base, next] = [cards(page).nth(0), cards(page).nth(1)];
    await expect(base.locator(".cmp-block h3", { hasText: "Errors" })).toHaveText("Errors events of any level, part of the window");
    await expect(base.locator(".cmp-block h3", { hasText: "Sessions" })).toHaveText("Sessions crash-free, part of the window");
    await expect(base.locator(".cmp-block h3", { hasText: "Latency" })).toHaveText("Latency 150 entry spans, part of the window");
    await expect(row(base, "Users")).toHaveText("left out");
    // A whole-number change keeps its zeros.
    await expect(row(next, "Per hour").locator(".cmp-d")).toHaveText(`+100% vs ${OLD}`);
    await expect(row(next, "Per 1,000 sessions").locator(".cmp-d")).toHaveText(`+200% vs ${OLD}`);
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("users: errored and crashed users under the users of a cohort", async () => {
    await answerWith(page, (json) => {
      json.cohorts[0].users = { users: 1200, errored_users: 40, crashed_users: 3, crash_free_users: 99.75 };
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}`);
    const base = cards(page).nth(0);
    await expect(row(base, "Users")).toHaveText("1,200");
    await expect(row(base, "Errored users")).toHaveText("40");
    await expect(row(base, "Crashed users")).toHaveText("3");
    await expect(base.locator("dt")).toContainText(["Users", "Errored users", "Crashed users", "Crash-free users"]);
    await rowsLineUp(page, 2);
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("cold spans: a note of what was read, and of a stop said once", async () => {
    const cold = { cold_from: "2026-12-10T00:00:00Z", cold_to: "2026-12-11T00:00:00Z", scan_ms: 1234, rows_read: 56789 };
    await answerWith(page, (json) => {
      json.cold = cold;
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}`);
    const notes = page.locator(".cmp-notes");
    await expect(notes).toContainText("Cold spans from Dec 10 00:00 UTC to Dec 11 00:00 UTC were read: 56,789 rows in 1,234 ms.");
    await expect(notes).not.toContainText("may be missing");
    if (SHOTS) await page.locator(".cmp-answer").screenshot({ path: `${SHOTS}/compare-cold.png` });
    await page.unroute(/\/ui\/api\/compare\?/);
    await answerWith(page, (json) => {
      json.cold = { ...cold, unscanned_to: "2026-12-10T12:00:00Z", store_failed: true, corrupt_rows: 9, corrupt_blocks: 1 };
      json.unscanned_to = { spans: "2026-12-10T12:00:00Z" };
    });
    await page.reload();
    await expect(notes).toContainText(
      "The cold store did not answer, so spans up to Dec 10 12:00 UTC may be missing. davy doctor checks the store. 9 rows of 1 block were left out, as they failed a check. davy doctor names them.",
    );
    await expect(notes).not.toContainText("Spans that end before");
    await noAxeViolations(page, "cold spans");
    await page.unroute(/\/ui\/api\/compare\?/);
    await answerWith(page, (json) => {
      json.cold = { ...cold, corrupt_rows: 1, corrupt_blocks: 1 };
    });
    await page.reload();
    await expect(notes).toContainText("1 row of 1 block was left out, as it failed a check. davy doctor names them.");
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("a cut with a cohort that matched nothing does not blame the value alone", async () => {
    await answerWith(page, (json) => {
      json.unscanned_to = { errors: "2026-12-12T14:00:00Z" };
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=shop%401.9.9&since=7d`);
    const empty = cards(page).nth(1).locator(".cmp-empty");
    await expect(empty).toContainText("Nothing in what was read of this window.");
    await expect(empty).toContainText("a shorter window reads it all");
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("no source keeps the window: no value is blamed", async () => {
    await answerWith(page, (json) => {
      json.none_kept = true;
    });
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=shop%401.9.8&value=shop%401.9.9&since=7d`);
    await expect(page.locator(".cmp-notes")).toContainText("Davy keeps none of this window");
    for (const card of [cards(page).nth(0), cards(page).nth(1)]) {
      await expect(card.locator(".cmp-empty")).toContainText("Nothing kept of this window.");
      await expect(card.locator(".cmp-empty")).not.toContainText("spelling");
    }
    await expect(page.locator("#cmp-seen")).toHaveCount(0);
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("a 429 offers Try again", async () => {
    let busy = true;
    await page.route(/\/ui\/api\/compare\?/, (route) =>
      busy ? route.fulfill({ status: 429, headers: { "retry-after": "1" }, json: { error: "busy" } }) : route.continue(),
    );
    await page.goto(`${URL}/ui/compare?project=shop&dimension=environment&value=production&value=staging`);
    await expect(page.getByRole("alert")).toContainText("Too many comparisons at once.");
    busy = false;
    await page.getByRole("button", { name: "Try again" }).click();
    await expect(cards(page).getByRole("heading", { level: 2 })).toHaveText(["production", "staging"]);
    await page.unroute(/\/ui\/api\/compare\?/);
  });

  await test.step("an issue in both releases links them, the newer first, and one of a single release has no link", async () => {
    await page.goto(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(OLD)}&value=${encodeURIComponent(NEW)}&since=7d`);
    await cards(page).nth(0).locator(".cmp-issues a", { hasText: "cart is undefined" }).click();
    await expect(page).toHaveURL(/\/ui\/issues\/\d+$/);
    const link = page.getByRole("link", { name: "Compare these releases" });
    await expect(link).toBeVisible();
    if (SHOTS) await page.locator(".kv").first().screenshot({ path: `${SHOTS}/compare-issue-link.png` });
    await link.click();
    await expect(page).toHaveURL(`${URL}/ui/compare?project=shop&dimension=release&value=${encodeURIComponent(NEW)}&value=${encodeURIComponent(OLD)}&since=7d`);
    await expect(cards(page).getByRole("heading", { level: 2 })).toHaveText([NEW, OLD]);
    // An issue of one release has nothing to compare it with.
    await cards(page).nth(0).locator(".cmp-issues a", { hasText: "total out of range" }).click();
    await expect(page.getByRole("heading", { name: /RangeError/ })).toBeVisible();
    await expect(page.getByRole("link", { name: "Compare these releases" })).toHaveCount(0);
    // Nor has one of a release and the empty release, which counts with events of none.
    await page.goto(`${URL}/ui/compare?dimension=project&value=kiosk&value=shop&since=7d`);
    await cards(page).nth(0).locator(".cmp-issues a", { hasText: "screen went dark" }).click();
    await expect(row(page.locator(".kv").first(), "Releases").locator("div.mono")).toHaveText(["no release 1", "kiosk@1.0.0 2"]);
    if (SHOTS) await page.locator(".kv").first().screenshot({ path: `${SHOTS}/issue-no-release.png` });
    await expect(page.getByRole("link", { name: "Compare these releases" })).toHaveCount(0);
  });

  expect(problems).toEqual([]);
});
