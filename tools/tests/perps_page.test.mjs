// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//

/**
 * Guard: the Perps page speaks the API's language.
 *
 * The page lists the copy tasks, the open positions and the recent fills, and shows how
 * long a copy took. A task is created from the editor with the values entered, in the
 * units the API expects (a slippage typed as a percentage goes out as a fraction).
 *
 * Arming a task for live trading is the one action that can lose real money, so it
 * takes the confirmation phrase: without it the page sends nothing. The API wallet key
 * is sent once and never comes back into the page. Closing a position asks first.
 *
 * Run with `npm run test:js`.
 */

import test, { after } from "node:test";
import assert from "node:assert/strict";

import { readFileSync } from "node:fs";

import { chromium } from "playwright";

import { serveDashboard, PAGE_READY } from "../lib/dashboard_host.mjs";
import { createApiHandler, FIXTURES_ROOT, loadIndex } from "../lib/dashboard_fixtures.mjs";

const browser = await chromium.launch({ headless: true });
after(() => browser.close());

const fixture = (name) => JSON.parse(readFileSync(`${FIXTURES_ROOT}/perps/${name}`, "utf8"));
const strip = (text) => text.replace(/[⁨⁩]/g, "").trim();

/** A throwaway key; it only ever reaches the mocked API. */
const TEST_KEY = `0x${"ab".repeat(32)}`;

/** A dashboard on the Perps page whose API answers `answers` by path before the fixtures. */
async function openPerps(t, answers = {}) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const api = createApiHandler([await loadIndex("perps"), await loadIndex("shell")], "populated");
  const host = await serveDashboard(context, {
    locale: "en",
    onApi: (request) => {
      const answer = answers[request.url.pathname];
      if (typeof answer === "function") return answer(request);
      return answer ? { body: answer } : api.onApi(request);
    },
  });
  t.after(async () => {
    await context.close();
    await host.close();
  });
  const page = await context.newPage();
  const writes = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (request.method() !== "GET" && url.pathname.startsWith("/api/perps")) {
      const data = request.postData();
      writes.push({
        method: request.method(),
        path: url.pathname,
        body: data === null ? null : JSON.parse(data),
      });
    }
  });
  await page.goto(`${host.origin}/perps`);
  await page.waitForSelector(PAGE_READY);
  return { page, writes };
}

/** The text of a summary chip, which has to be there. */
const chip = async (page, id) => {
  const locator = page.locator(`#perps-summary [data-summary-id="${id}"]`);
  assert.equal(await locator.count(), 1, `the summary shows the chip ${id}`);
  return strip(await locator.innerText());
};

test("the page lists copy tasks, open positions, recent fills and the copy latency", async (t) => {
  const { page } = await openPerps(t);
  await page.waitForSelector("#perps-tasks tbody tr");
  assert.equal(await page.locator("#perps-tasks tbody tr").count(), 3);
  assert.equal(await page.locator("#perps-positions tbody tr").count(), 2);
  assert.equal(await page.locator("#perps-fills tbody tr").count(), 4);

  const task = strip(await page.locator("#perps-tasks tbody tr").first().innerText());
  assert.match(task, /Breakout desk/);
  assert.match(task, /0x1111…1111/);
  assert.match(task, /BTC, ETH, SOL/);

  const position = strip(await page.locator("#perps-positions tbody tr").first().innerText());
  assert.match(position, /BTC/);
  assert.match(position, /Long/);

  // The chip labels are set in capitals by the toolbar's stylesheet.
  assert.match(await chip(page, "tasks"), /tasks\s*3/i);
  assert.match(await chip(page, "positions"), /open positions\s*2/i);
  assert.match(await chip(page, "latency"), /latency p50\s*310\s*ms/i);
  assert.match(await chip(page, "latency-p95"), /latency p95\s*780\s*ms/i);
});

test("the summary shows the balance, the free margin and the mode of the account", async (t) => {
  for (const [spotCollateral, mode] of [
    [false, "standard"],
    [true, "unified"],
  ]) {
    const status = fixture("perps_status.json");
    status.account.spot_collateral = spotCollateral;
    const { page } = await openPerps(t, { "/api/perps/status": JSON.stringify(status) });
    await page.waitForSelector("#perps-tasks tbody tr");

    // The chip labels are set in capitals by the toolbar's stylesheet.
    assert.match(await chip(page, "balance"), /balance\s*\$2,500\.50/i);
    assert.match(await chip(page, "free-margin"), /free margin\s*\$2,350\.25/i);
    assert.match(await chip(page, "account-mode"), new RegExp(`account mode\\s*${mode}`, "i"));
  }
});

test("without an account the summary shows no balance", async (t) => {
  const status = fixture("perps_status.json");
  status.account = null;
  const { page } = await openPerps(t, { "/api/perps/status": JSON.stringify(status) });
  await page.waitForSelector("#perps-tasks tbody tr");

  for (const id of ["balance", "free-margin", "account-mode"]) {
    const locator = page.locator(`#perps-summary [data-summary-id="${id}"]`);
    assert.equal(await locator.isVisible(), false, `the chip ${id} is not shown`);
  }
});

test("a repaint keeps the keyboard focus on the row action", async (t) => {
  const positions = fixture("perps_positions.json");
  let served = 0;
  const { page } = await openPerps(t, {
    "/api/perps/positions": () => {
      served += 1;
      // The second read moves the mark price, so the position table is painted again.
      if (served > 1) positions.positions[0].mark_px += 10;
      return { body: JSON.stringify(positions) };
    },
  });
  await page.waitForSelector("#perps-positions tbody tr");
  await page.locator("#perps-positions [data-position-action='close']").first().focus();
  // A programmatic click starts the read without moving the focus off the row action.
  await page.evaluate(() => document.querySelector("#perps-refresh").click());
  await page.waitForFunction(() =>
    document.querySelector("#perps-positions tbody tr")?.textContent.includes("91,510")
  );

  const focused = await page.evaluate(() => {
    const active = document.activeElement;
    return {
      action: active?.getAttribute("data-position-action") ?? null,
      position: active?.closest("tr")?.getAttribute("data-position-id") ?? null,
    };
  });
  assert.deepEqual(focused, { action: "close", position: "11" });
});

test("the editor creates a task with the values entered", async (t) => {
  const { page, writes } = await openPerps(t);
  await page.waitForSelector("#perps-tasks tbody tr");
  await page.click("#perps-add");
  await page.locator("#perps-editor").waitFor({ state: "visible" });

  await page.fill('#perps-editor [data-field="name"]', "Range trader");
  await page.fill(
    '#perps-editor [data-field="address"]',
    "0x4444444444444444444444444444444444444444"
  );
  await page.fill('#perps-editor [data-field="coins"]', "btc, sol");
  await page.fill('#perps-editor [data-field="margin_per_trade_usdc"]', "75");
  await page.fill('#perps-editor [data-field="max_leverage"]', "4");
  await page.fill('#perps-editor [data-field="min_source_notional_usdc"]', "200");
  await page.fill('#perps-editor [data-field="slippage_pct"]', "0.4");
  await page.fill('#perps-editor [data-field="close_slippage_pct"]', "1.2");
  await page.click("#perps-editor-save");

  await page.locator("#perps-editor").waitFor({ state: "hidden" });
  assert.deepEqual(writes, [
    {
      method: "POST",
      path: "/api/perps/tasks",
      body: {
        name: "Range trader",
        address: "0x4444444444444444444444444444444444444444",
        coins: ["BTC", "SOL"],
        margin_per_trade_usdc: 75,
        max_leverage: 4,
        min_source_notional_usdc: 200,
        slippage_pct: 0.004,
        close_slippage_pct: 0.012,
      },
    },
  ]);
});

test("arming a task for live trading takes the confirmation phrase", async (t) => {
  const { page, writes } = await openPerps(t);
  await page.waitForSelector("#perps-tasks tbody tr");
  // The third task copies and holds nothing open, so it is the one that can be armed.
  await page.click("#perps-tasks tbody tr:nth-child(3) [data-task-action='mode']");
  await page.locator("#perps-mode").waitFor({ state: "visible" });

  const save = page.locator("#perps-mode-save");
  assert.equal(await save.isDisabled(), true, "nothing is armed before the phrase is typed");
  await page.fill("#perps-mode-phrase", "arm live perps copy");
  assert.equal(await save.isDisabled(), true, "the phrase is case-sensitive");
  await page.fill("#perps-mode-phrase", "ARM LIVE PERPS COPY");
  assert.equal(await save.isDisabled(), false);

  await save.click();
  await page.locator("#perps-mode").waitFor({ state: "hidden" });
  assert.deepEqual(writes, [
    {
      method: "POST",
      path: "/api/perps/tasks/3/mode",
      body: { mode: "live", confirmation: "ARM LIVE PERPS COPY" },
    },
  ]);
});

test("a task that cannot be armed says why and sends nothing", async (t) => {
  const { page, writes } = await openPerps(t);
  await page.waitForSelector("#perps-tasks tbody tr");
  // The first task still holds two open positions.
  await page.click("#perps-tasks tbody tr:nth-child(1) [data-task-action='mode']");
  await page.locator("#perps-mode").waitFor({ state: "visible" });

  assert.equal(await page.locator("#perps-mode-phrase").count(), 0, "no phrase field is shown");
  assert.equal(await page.locator("#perps-mode-save").isDisabled(), true);
  assert.match(strip(await page.locator("#perps-mode").innerText()), /open positions/i);
  assert.deepEqual(writes, []);
});

test("the API wallet key is sent once and never comes back into the page", async (t) => {
  const { page, writes } = await openPerps(t);
  await page.waitForSelector("#perps-tasks tbody tr");
  await page.click("#perps-wallet-open");
  await page.locator("#perps-wallet").waitFor({ state: "visible" });

  const key = page.locator("#perps-wallet-key");
  assert.equal(await key.getAttribute("type"), "password");
  await key.fill(TEST_KEY);
  await page.click("#perps-wallet-save");
  await page.locator("#perps-wallet").waitFor({ state: "hidden" });

  assert.deepEqual(writes, [
    { method: "POST", path: "/api/perps/credentials", body: { private_key: TEST_KEY } },
  ]);
  assert.equal(await key.inputValue(), "", "the field is cleared");
  assert.equal((await page.content()).includes(TEST_KEY), false, "the key is nowhere in the page");
});

test("closing a position asks first", async (t) => {
  const { page, writes } = await openPerps(t);
  await page.waitForSelector("#perps-positions tbody tr");
  const close = page.locator("#perps-positions [data-position-action='close']").first();
  const dialog = page.locator(".confirmation-dialog");

  await close.click();
  await dialog.waitFor({ state: "visible" });
  await dialog.locator("[data-action='cancel']").click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(writes, [], "cancelling sends nothing");

  await close.click();
  await dialog.waitFor({ state: "visible" });
  const sent = page.waitForRequest((request) =>
    request.url().endsWith("/api/perps/positions/11/close")
  );
  await dialog.locator("[data-action='confirm']").click();
  await sent;
  assert.deepEqual(writes, [{ method: "POST", path: "/api/perps/positions/11/close", body: null }]);
});

test("a switched-off module shows a notice and still lists what is stored", async (t) => {
  const status = fixture("perps_status.json");
  status.enabled = false;
  status.running = false;
  const { page } = await openPerps(t, { "/api/perps/status": JSON.stringify(status) });
  await page.waitForSelector("#perps-tasks tbody tr");

  const notice = strip(await page.locator("#perps-notices .notice").first().innerText());
  assert.match(notice, /switched off/i);
  assert.equal(await page.locator("#perps-tasks tbody tr").count(), 3);
});
