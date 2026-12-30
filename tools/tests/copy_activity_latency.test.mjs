// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// The Activity tab shows what a live copy's telemetry recorded: the stream that
// delivered the trade to the fast path, how far behind the trade's own slot the
// copy was decided, and how many slots after the trade it landed. A copy the
// wallet watcher delivered names neither.
//
// Run with `npm run test:js`.

import test, { after } from "node:test";
import assert from "node:assert/strict";

import { chromium } from "playwright";

import { copyFixture as fixture, openCopyPage, plainText as plain } from "../lib/copy_page.mjs";

const browser = await chromium.launch({ headless: true });
after(() => browser.close());

const WALLET_TX = "TargetSig7x777777777777777777777777777777777777777777777777777777777777777777";
const OWN_TX = "CopySig7x7777777777777777777777777777777777777777777777777777777777777777777";

/** A live copy the ledger recorded, in the shape `/activity` serves it. */
function liveRow(id, kind, telemetry) {
  return {
    id,
    task_id: 1,
    kind,
    outcome: {
      outcome: kind,
      task_id: 1,
      target_address: "CopyTargetAAA1111111111111111111111111111111",
      target_signature: WALLET_TX,
      mint: "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R",
      target_size_sol: 1.5,
      target_token_amount: 36590,
      sized_sol: 0.05,
      transaction_signature: OWN_TX,
      error: null,
      telemetry: {
        target_block_time: null,
        detected_at: "2026-10-07T04:00:00.000Z",
        decoded_at: "2026-10-07T04:00:00.040Z",
        decided_at: "2026-10-07T04:00:00.060Z",
        submitted_at: "2026-10-07T04:00:00.062Z",
        confirmed_at: null,
        target_price_sol: null,
        fill_price_sol: null,
        backfill: false,
        ...telemetry,
      },
    },
    created_at: "2026-10-07T04:00:00.100Z",
    earlier_run: false,
  };
}

async function openActivity(t, rows) {
  const activity = fixture("copy_activity.json");
  activity.activity = [...rows, ...activity.activity];
  const page = await openCopyPage(browser, t, {
    routes: [
      ["**/api/copy-trading/tasks/*/activity**", (route) => route.fulfill({ json: activity })],
    ],
  });
  await page.locator("#copy-tab-activity").click();
  await page.waitForSelector("#copy-ws-panel .copy-event");
  return page.$$eval("#copy-ws-panel .copy-event:not(.copy-event-group)", (nodes) =>
    nodes.map((node) => ({
      title: node.querySelector(".copy-event-line strong")?.textContent ?? "",
      notes: [...node.querySelectorAll(".copy-event-meta > span")].map((span) =>
        span.textContent.replace(/[⁦-⁩]/g, "").replace(/\s+/g, " ").trim()
      ),
    }))
  );
}

test("a fast-path copy's row names its stream, where it was read and where it landed", async (t) => {
  const rows = await openActivity(t, [
    liveRow(402, "live_confirmed", {
      source: "preconf_helius",
      slot_delta: 3,
      landed_slot_delta: 1,
    }),
    liveRow(401, "live_submitted", { source: "laserstream_ws", slot_delta: 0 }),
  ]);

  const landed = rows.find((row) => plain(row.title) === "Live buy confirmed");
  assert.ok(landed, JSON.stringify(rows.map((row) => plain(row.title))));
  assert.deepEqual(landed.notes, [
    "Preconfirmation · Helius",
    "Read 3 slots behind the trade's",
    "Landed 1 slot after the trade's",
  ]);

  const sent = rows.find((row) => plain(row.title) === "Live buy submitted");
  assert.ok(sent, JSON.stringify(rows.map((row) => plain(row.title))));
  assert.deepEqual(
    sent.notes,
    ["LaserStream", "Read in the trade's own slot"],
    "a copy still waiting for the chain's answer has no landing note"
  );
});

test("a copy the wallet watcher delivered carries no stream or slot note", async (t) => {
  const rows = await openActivity(t, [liveRow(401, "live_confirmed", {})]);
  const copied = rows.find((row) => plain(row.title) === "Live buy confirmed");
  assert.ok(copied, JSON.stringify(rows.map((row) => plain(row.title))));
  assert.deepEqual(copied.notes, []);
  for (const row of rows) {
    for (const note of row.notes) {
      assert.doesNotMatch(note, /slot/i, JSON.stringify(note));
    }
  }
});
