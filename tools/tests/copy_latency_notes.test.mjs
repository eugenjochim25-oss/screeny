// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// The Activity row of a copy the Helius fast path made names the stream that
// delivered the trade and the copy's distance in slots. A copy the wallet
// watcher delivered carries neither.

import { englishI18n } from "./fixtures/i18n_en.mjs";
import assert from "node:assert/strict";
import { test } from "node:test";

import { latencyNotes } from "../../src/webserver/templates/scripts/pages/copy/format.js";

// Rendered without the isolation marks Fluent wraps around interpolated values.
const plain = (value) => value.replace(/[⁨⁩]/g, "");

test("a copy the wallet watcher delivered carries no stream or slot distance", () => {
  assert.deepEqual(latencyNotes(undefined), []);
  assert.deepEqual(latencyNotes({ slot_delta: 2 }), []);
  assert.deepEqual(latencyNotes({ source: null, slot_delta: 2 }), []);
});

test("a copy names the stream it was copied from and how it was read and landed", () => {
  const notes = latencyNotes({
    source: "preconf_helius",
    slot_delta: 0,
    landed_slot_delta: 1,
  });
  assert.deepEqual(notes.map(plain), [
    "Preconfirmation · Helius",
    "Read in the trade's own slot",
    "Landed 1 slot after the trade's",
  ]);
});

test("a copy that has not landed yet names only its stream and where it was read", () => {
  const notes = latencyNotes({ source: "laserstream_ws", slot_delta: 3 });
  assert.deepEqual(notes.map(plain), [
    "LaserStream",
    "Read 3 slots behind the trade's",
  ]);
});

test("every stream the fast path copies from has a name of its own", () => {
  const names = ["preconf_helius", "preconf_bam", "preprocessed", "laserstream_ws", "rollback"];
  const labels = names.map((source) => plain(latencyNotes({ source })[0]));
  assert.equal(new Set(labels).size, names.length, "no two streams share a label");
  for (const [index, source] of names.entries()) {
    assert.notEqual(labels[index], source, `${source} is named, not shown as its id`);
  }
});

test("a stream this build has no name for is shown as it is recorded", () => {
  assert.deepEqual(latencyNotes({ source: "tomorrow_stream" }), ["tomorrow_stream"]);
});
