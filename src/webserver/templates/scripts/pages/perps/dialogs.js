// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// The perps dialogs: the task editor, the trading mode gate and the API wallet. Each
// one says what stands against a change instead of sending a request the server would
// refuse, and the wallet key is read once and cleared whatever happens.

import { escapeHtml as esc } from "../../core/utils.js";
import { renderNotice } from "../../ui/notice.js";

/** The settings of a copy task, in the order the editor shows them. */
const EDITOR_FIELDS = [
  "name",
  "address",
  "coins",
  "margin_per_trade_usdc",
  "max_leverage",
  "min_source_notional_usdc",
  "slippage_pct",
  "close_slippage_pct",
];

/** A typed percentage as the fraction the API stores (0.4 → 0.004). */
const fraction = (percent) => Number((Number(percent) / 100).toFixed(8));

/** A stored fraction as the percentage the editor shows (0.004 → 0.4); blank when unknown. */
function percent(value) {
  if (value === null || value === undefined || value === "") return "";
  const number = Number(value);
  return Number.isFinite(number) ? String(Number((number * 100).toFixed(6))) : "";
}

/** What stands against arming or disarming a task, in the order the server checks it. */
function blockReasons(task, target, state) {
  const reasons = [];
  if (!task.enabled) reasons.push("paused");
  if (task.open_positions > 0) reasons.push("open_positions");
  if (target !== "live") return reasons;
  const status = state.status;
  if (!status) {
    reasons.push("status");
    return reasons;
  }
  if (!status.enabled) reasons.push("module_off");
  if (!status.account_configured) reasons.push("account");
  if (!status.api_wallet?.stored) reasons.push("wallet");
  return reasons;
}

/** The sentence for one reason; each id is spelled out so the catalog check sees it. */
function blockText(reason) {
  switch (reason) {
    case "paused":
      return I18n.t("perps-mode-block-paused");
    case "open_positions":
      return I18n.t("perps-mode-block-open-positions");
    case "module_off":
      return I18n.t("perps-mode-block-module-off");
    case "account":
      return I18n.t("perps-mode-block-account");
    case "wallet":
      return I18n.t("perps-mode-block-wallet");
    default:
      return I18n.t("perps-mode-block-status");
  }
}

/** The mode dialog body: what the change does, what stands against it, the phrase field. */
function modeBody(arming, reasons, phrase) {
  const lead = arming
    ? `<p class="copy-warning-text">${esc(I18n.t("perps-mode-arm-warning"))}</p>`
    : `<p class="copy-note">${esc(I18n.t("perps-mode-disarm-text"))}</p>`;
  const notices = reasons
    .map((reason) => renderNotice({ variant: "warning", message: blockText(reason) }))
    .join("");
  // The phrase field only exists when nothing stands against arming the task.
  const field =
    arming && reasons.length === 0
      ? `<label class="copy-field"><span>${esc(I18n.t("perps-mode-phrase-label", { phrase }))}</span><input id="perps-mode-phrase" type="text" autocomplete="off" spellcheck="false" /></label>`
      : "";
  return `${lead}${notices}${field}`;
}

/**
 * The dialogs of the perps page. `page` brings the page's own `$`, `state`, `api`,
 * `dialogs`, `on`, `notify`, `paint`, `paintText`, `setError`, `warningText`, `reload`
 * and `confirm`.
 */
export function createDialogs(page) {
  const {
    $,
    state,
    api,
    dialogs,
    on,
    notify,
    paint,
    paintText,
    setError,
    warningText,
    reload,
    confirm,
  } = page;

  let editing = null;
  let modeTask = null;
  let modeTarget = "paper";
  let modePhrase = "";
  let modeBlocked = true;

  function field(name) {
    return $("#perps-editor")?.querySelector(`[data-field="${name}"]`) ?? null;
  }

  function text(name) {
    return field(name)?.value.trim() ?? "";
  }

  function number(name) {
    const raw = text(name);
    return raw === "" ? Number.NaN : Number(raw);
  }

  /** The editor's values in the shape the API takes, or null while a field is unusable. */
  function readEditor() {
    const coins = text("coins")
      .split(",")
      .map((coin) => coin.trim().toUpperCase())
      .filter(Boolean);
    const input = {
      name: text("name"),
      address: text("address"),
      coins,
      margin_per_trade_usdc: number("margin_per_trade_usdc"),
      max_leverage: number("max_leverage"),
      min_source_notional_usdc: number("min_source_notional_usdc"),
      slippage_pct: fraction(number("slippage_pct")),
      close_slippage_pct: fraction(number("close_slippage_pct")),
    };
    const numbers = [
      input.margin_per_trade_usdc,
      input.max_leverage,
      input.min_source_notional_usdc,
      input.slippage_pct,
      input.close_slippage_pct,
    ];
    const complete =
      input.name !== "" &&
      input.address !== "" &&
      coins.length > 0 &&
      numbers.every((value) => Number.isFinite(value));
    return complete && Number.isInteger(input.max_leverage) ? input : null;
  }

  /** The fields whose value differs from the stored task; the rest is left untouched. */
  function changedFields(original, input) {
    const patch = {};
    EDITOR_FIELDS.forEach((name) => {
      const before = name === "coins" ? (original.coins ?? []).join(",") : original[name];
      const after = name === "coins" ? input.coins.join(",") : input[name];
      if (before !== after) patch[name] = input[name];
    });
    return patch;
  }

  function fillEditor(task) {
    const values = task ?? state.status?.defaults ?? {};
    const set = (name, value) => {
      const node = field(name);
      if (node) node.value = value;
    };
    set("name", task?.name ?? "");
    set("address", task?.address ?? "");
    set("coins", (values.coins ?? []).join(", "));
    set("margin_per_trade_usdc", String(values.margin_per_trade_usdc ?? ""));
    set("max_leverage", String(values.max_leverage ?? ""));
    set("min_source_notional_usdc", String(values.min_source_notional_usdc ?? ""));
    set("slippage_pct", percent(values.slippage_pct));
    set("close_slippage_pct", percent(values.close_slippage_pct));
  }

  /** The editor for a new task (no argument) or for an existing one. */
  function openEditor(task = null) {
    editing = task;
    paintText(
      $("#perps-editor-title"),
      task ? I18n.t("perps-editor-title-edit") : I18n.t("perps-editor-title-add")
    );
    fillEditor(task);
    setError("perps-editor-error", "");
    dialogs.show("perps-editor");
    field("name")?.focus();
  }

  async function saveEditor() {
    const button = $("#perps-editor-save");
    if (!button || button.disabled) return;
    const input = readEditor();
    if (!input) {
      setError("perps-editor-error", I18n.t("perps-editor-error-invalid"));
      return;
    }
    const task = editing;
    button.disabled = true;
    try {
      let response;
      if (task) {
        const patch = changedFields(task, input);
        if (Object.keys(patch).length === 0) {
          dialogs.hide("perps-editor");
          return;
        }
        response = await api.updateTask(task.id, patch);
      } else {
        response = await api.createTask(input);
      }
      dialogs.hide("perps-editor");
      notify(
        "success",
        task ? I18n.t("perps-toast-task-updated") : I18n.t("perps-toast-task-created"),
        warningText(response)
      );
      await reload();
    } catch (error) {
      setError("perps-editor-error", error.detail || I18n.t("perps-request-failed"));
    } finally {
      button.disabled = false;
    }
  }

  /** The mode dialog for `task`: arming a paper task, or returning a live one to paper. */
  function openMode(task) {
    modeTask = task;
    modeTarget = task.mode === "live" ? "paper" : "live";
    const arming = modeTarget === "live";
    const reasons = blockReasons(task, modeTarget, state);
    modeBlocked = reasons.length > 0;
    modePhrase = arming ? String(state.status?.defaults?.live_confirmation ?? "") : "";
    paintText($("#perps-mode-sub"), task.name);
    paint($("#perps-mode-body"), modeBody(arming, reasons, modePhrase));
    setError("perps-mode-error", "");
    const save = $("#perps-mode-save");
    paintText(save, arming ? I18n.t("perps-mode-arm") : I18n.t("perps-mode-disarm"));
    save.classList.toggle("btn-danger", arming);
    save.classList.toggle("btn-primary", !arming);
    syncMode();
    dialogs.show("perps-mode");
    $("#perps-mode-phrase")?.focus();
  }

  /** The save button only answers once the change is allowed and the phrase is typed. */
  function syncMode() {
    const save = $("#perps-mode-save");
    if (!save || !modeTask) return;
    const typed = $("#perps-mode-phrase")?.value.trim() ?? "";
    const needsPhrase = modeTarget === "live";
    save.disabled = modeBlocked || (needsPhrase && (modePhrase === "" || typed !== modePhrase));
  }

  async function saveMode() {
    const save = $("#perps-mode-save");
    if (!modeTask || !save || save.disabled) return;
    const arming = modeTarget === "live";
    const confirmation = arming ? $("#perps-mode-phrase")?.value.trim() : undefined;
    save.disabled = true;
    try {
      await api.setMode(modeTask.id, modeTarget, confirmation);
      dialogs.hide("perps-mode");
      notify(
        "success",
        arming ? I18n.t("perps-toast-mode-live") : I18n.t("perps-toast-mode-paper"),
        modeTask.name
      );
      await reload();
    } catch (error) {
      setError("perps-mode-error", error.detail || I18n.t("perps-request-failed"));
      syncMode();
    }
  }

  /** A live task copies with the stored wallet, so the wallet cannot change under it. */
  function walletLocked() {
    return state.tasks.some((task) => task.mode === "live" && task.enabled);
  }

  function openWallet() {
    const wallet = state.status?.api_wallet;
    const stored = wallet?.stored === true;
    const locked = walletLocked();
    paintText(
      $("#perps-wallet-state"),
      stored
        ? I18n.t("perps-wallet-stored", { address: wallet.address_masked ?? "" })
        : I18n.t("perps-wallet-missing")
    );
    const note = $("#perps-wallet-locked");
    if (note) note.hidden = !locked;
    const key = $("#perps-wallet-key");
    key.value = "";
    key.disabled = locked;
    $("#perps-wallet-save").disabled = locked;
    const remove = $("#perps-wallet-remove");
    remove.hidden = !stored;
    remove.disabled = locked;
    setError("perps-wallet-error", "");
    dialogs.show("perps-wallet");
    if (!locked) key.focus();
  }

  async function saveWallet() {
    const key = $("#perps-wallet-key");
    const button = $("#perps-wallet-save");
    if (!key || !button || button.disabled) return;
    const privateKey = key.value.trim();
    if (!privateKey) {
      setError("perps-wallet-error", I18n.t("perps-wallet-key-missing"));
      return;
    }
    button.disabled = true;
    try {
      await api.storeWallet(privateKey);
      dialogs.hide("perps-wallet");
      notify("success", I18n.t("perps-toast-wallet-stored"));
      await reload();
    } catch (error) {
      setError("perps-wallet-error", error.detail || I18n.t("perps-request-failed"));
    } finally {
      // Whatever happened, the key does not stay in the field.
      key.value = "";
      button.disabled = false;
    }
  }

  async function removeWallet() {
    const result = await confirm({
      title: I18n.t("perps-wallet-remove-title"),
      message: I18n.t("perps-wallet-remove-message"),
      confirmLabel: I18n.t("perps-wallet-remove"),
      cancelLabel: I18n.t("common-action-cancel"),
      variant: "danger",
    });
    if (!result.confirmed) return;
    try {
      await api.removeWallet();
      dialogs.hide("perps-wallet");
      notify("success", I18n.t("perps-toast-wallet-removed"));
      await reload();
    } catch (error) {
      setError("perps-wallet-error", error.detail || I18n.t("perps-request-failed"));
    }
  }

  function setup() {
    on($("#perps-editor-save"), "click", () => void saveEditor());
    on($("#perps-mode-save"), "click", () => void saveMode());
    on($("#perps-mode-body"), "input", syncMode);
    on($("#perps-wallet-save"), "click", () => void saveWallet());
    on($("#perps-wallet-remove"), "click", () => void removeWallet());
  }

  return { setup, openEditor, openMode, openWallet };
}
