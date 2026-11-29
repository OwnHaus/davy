import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const URL = need("DAVY_URL");
const EMAIL = need("DAVY_SSO_EMAIL");
const BUTTON = "Sign in with Example";

function need(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`e2e/sso.spec.ts needs ${name}; e2e/run.sh sets it`);
  return value;
}

/** Starts a sign-in in `page` and takes the provider's redirect to the
 * callback by hand, as Playwright routes no redirect, so the sign-in stays
 * pending: the callback URL, with the code and state the provider granted.
 * The browser keeps the cookie of the start, as on a real sign-in. */
async function heldCallback(page: Page): Promise<string> {
  const start = `${URL}/ui/api/oidc/start?next=%2Fui%2F`;
  let authorize = "";
  await page.route(start, async (route) => {
    const r = await route.fetch({ maxRedirects: 0 });
    authorize = r.headers()["location"] ?? "";
    await route.fulfill({ status: 200, body: "", headers: { "set-cookie": r.headers()["set-cookie"] ?? "" } });
  });
  await page.goto(start);
  await page.unroute(start);
  expect(authorize).not.toBe("");
  const granted = await page.request.get(authorize, { maxRedirects: 0 });
  expect(granted.status()).toBe(302);
  return granted.headers()["location"] ?? "";
}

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
}

test("a person signs in through the provider, gets what the setting allows, and logs out", async ({ page, browser }) => {
  const problems: string[] = [];
  page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));

  await test.step("the login page offers the provider and no password", async () => {
    await page.goto(`${URL}/ui/issues`);
    await expect(page).toHaveURL(/\/ui\/login\?next=/);
    await expect(page.getByRole("link", { name: BUTTON })).toBeVisible();
    await expect(page.locator("#password")).toHaveCount(0);
    await noAxeViolations(page, "login through a provider");
  });

  await test.step("the provider signs a new person in, back on the page they asked for", async () => {
    await page.getByRole("link", { name: BUTTON }).click();
    await expect(page).toHaveURL(`${URL}/ui/issues`);
  });

  await test.step("the account is the provider's e-mail, with no password to change", async () => {
    await page.goto(`${URL}/ui/account`);
    await expect(page.locator("dd").first()).toHaveText(EMAIL);
    await expect(page.getByRole("heading", { name: "Other sessions" })).toBeVisible();
    await expect(page.getByLabel("Current password")).toHaveCount(0);
  });

  await test.step("logging out ends the session", async () => {
    await page.getByRole("button", { name: "Log out", exact: true }).click();
    await expect(page).toHaveURL(/\/ui\/login/);
    await expect(page.getByRole("link", { name: BUTTON })).toBeVisible();
    expect((await page.request.get(`${URL}/ui/api/me`)).status()).toBe(401);
  });

  await test.step("a callback with a wrong state lands on the login page with a reason", async () => {
    const forged = new globalThis.URL(await heldCallback(page));
    forged.searchParams.set("state", "forged");
    await page.goto(forged.toString());
    await expect(page).toHaveURL(`${URL}/ui/login?failed=expired`);
    await expect(page.locator(".problem")).toHaveText("That sign-in expired or began in another tab. Try again.");
    expect((await page.request.get(`${URL}/ui/api/me`)).status()).toBe(401);
  });

  await test.step("the code and state of another browser sign nobody in here", async () => {
    const other = await browser.newContext();
    const theirs = await heldCallback(await other.newPage());
    await other.close();
    await heldCallback(page);
    await page.goto(theirs);
    await expect(page).toHaveURL(`${URL}/ui/login?failed=expired`);
    expect((await page.request.get(`${URL}/ui/api/me`)).status()).toBe(401);
  });

  expect(problems).toEqual([]);
});
