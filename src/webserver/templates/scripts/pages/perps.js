// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// Perps copy trading page: the summary chips, the page notices and the three tables of
// copy tasks, open positions and recent fills, refreshed every few seconds, plus the
// task editor, the trading mode gate and the API wallet.
import { registerPage } from "../core/lifecycle.js";
import { Poller } from "../core/poller.js";
import { $, paintHtml, paintText } from "../core/dom.js";
import * as Utils from "../core/utils.js";
import { requestManager } from "../core/request_manager.js";
import { ConfirmationDialog } from "../ui/confirmation_dialog.js";
import { createPageDialogs } from "../ui/page_dialogs.js";
import { createApi } from "./perps/api.js";
import { createDialogs } from "./perps/dialogs.js";
import {
  formatSize,
  renderFills,
  renderNotices,
  renderPositions,
  renderSummary,
  renderTasks,
} from "./perps/tables.js";

const POLL_MS = 5000;

function initialState() {
  return { status: null, tasks: [], positions: [], fills: [], loadError: null, loaded: false };
}

function createLifecycle() {
  let page = null;
  let poller = null;
  let listeners = [];
  let loading = null;
  const state = initialState();

  function on(target, type, handler, options) {
    if (!target) return;
    target.addEventListener(type, handler, options);
    listeners.push(() => target.removeEventListener(type, handler, options));
  }

  function notify(type, title, message) {
    Utils.showToast({ type, title, ...(message ? { message } : {}) });
  }

  function setError(id, text) {
    paintText($(`#${id}`), text || "");
  }

  function warningText(response) {
    return response?.warning === "open_positions" ? I18n.t("perps-warning-open-positions") : "";
  }

  /**
   * One round of the four reads. They settle on their own: a failing read leaves what
   * the page already shows in place and says so in the notices.
   */
  function load() {
    if (loading) return loading;
    loading = (async () => {
      const results = await Promise.allSettled([
        page.api.status(),
        page.api.tasks(),
        page.api.positions(),
        page.api.fills(),
      ]);
      if (!page) return;
      const failed = results.find((result) => result.status === "rejected");
      state.loadError = failed ? failed.reason?.detail || I18n.t("perps-request-failed") : null;
      const value = (index) => (results[index].status === "fulfilled" ? results[index].value : null);
      state.status = value(0) ?? state.status;
      state.tasks = value(1)?.tasks ?? state.tasks;
      state.positions = value(2)?.positions ?? state.positions;
      state.fills = value(3)?.fills ?? state.fills;
      state.loaded = true;
      render();
    })().finally(() => {
      loading = null;
    });
    return loading;
  }

  /** A fresh read after a write: it waits for a running one, so it never shows the old state. */
  async function reload() {
    if (loading) await loading.catch(() => {});
    return load();
  }

  /** Where the keyboard focus sits in a table, as the selector that finds the place again. */
  function focusedAction() {
    const active = document.activeElement;
    const button = active?.closest?.("[data-task-action], [data-position-action]");
    const row = button?.closest("tr[data-task-id], tr[data-position-id]");
    const container = row?.closest("[id]");
    if (!button || !row || !container) return null;
    const kind = row.dataset.taskId === undefined ? "position" : "task";
    const rowId = kind === "task" ? row.dataset.taskId : row.dataset.positionId;
    const action = kind === "task" ? button.dataset.taskAction : button.dataset.positionAction;
    return `#${CSS.escape(container.id)} tr[data-${kind}-id="${CSS.escape(rowId)}"] [data-${kind}-action="${CSS.escape(action)}"]`;
  }

  /** A repaint replaces the row buttons, so the focus moves to the one in the same place. */
  function restoreFocus(selector) {
    if (!selector) return;
    const button = document.querySelector(selector);
    if (button && document.activeElement !== button) button.focus();
  }

  function render() {
    if (!state.loaded) return;
    const focused = focusedAction();
    paintHtml($("#perps-summary"), renderSummary(state.status));
    const notices = renderNotices(state);
    const box = $("#perps-notices");
    paintHtml(box, notices);
    if (box) box.hidden = notices === "";
    paintHtml($("#perps-tasks"), renderTasks(state.tasks));
    paintHtml($("#perps-positions"), renderPositions(state.positions));
    paintHtml($("#perps-fills"), renderFills(state.fills));
    restoreFocus(focused);
  }

  async function toggleTask(task) {
    if (task.enabled && task.open_positions > 0) {
      const result = await page.confirm({
        title: I18n.t("perps-pause-title"),
        message: I18n.t("perps-pause-message", { name: task.name }),
        confirmLabel: I18n.t("perps-action-pause"),
        cancelLabel: I18n.t("common-action-cancel"),
        variant: "warning",
      });
      if (!result.confirmed) return;
    }
    try {
      const response = await page.api.updateTask(task.id, { enabled: !task.enabled });
      notify(
        "success",
        task.enabled ? I18n.t("perps-toast-task-paused") : I18n.t("perps-toast-task-resumed"),
        warningText(response)
      );
    } catch (error) {
      notify("error", I18n.t("perps-toast-failed"), error.detail);
    }
    await reload();
  }

  async function deleteTask(task) {
    const result = await page.confirm({
      title: I18n.t("perps-delete-title"),
      message: I18n.t("perps-delete-message", { name: task.name }),
      confirmLabel: I18n.t("common-action-delete"),
      cancelLabel: I18n.t("common-action-cancel"),
      variant: "danger",
    });
    if (!result.confirmed) return;
    try {
      await page.api.deleteTask(task.id);
      notify("success", I18n.t("perps-toast-task-deleted"), task.name);
    } catch (error) {
      notify("error", I18n.t("perps-toast-failed"), error.detail);
    }
    await reload();
  }

  async function closePosition(position) {
    const side =
      position.side === "short" ? I18n.t("perps-side-short") : I18n.t("perps-side-long");
    const result = await page.confirm({
      title: I18n.t("perps-close-title"),
      message: I18n.t("perps-close-message", {
        side,
        coin: position.coin,
        size: formatSize(position.size),
      }),
      confirmLabel: I18n.t("perps-close-confirm"),
      cancelLabel: I18n.t("common-action-cancel"),
      variant: "warning",
    });
    if (!result.confirmed) return;
    try {
      const response = await page.api.closePosition(position.id);
      notify(
        "success",
        response?.closed
          ? I18n.t("perps-toast-position-closed")
          : I18n.t("perps-toast-position-close-pending"),
        position.coin
      );
    } catch (error) {
      notify("error", I18n.t("perps-toast-failed"), error.detail);
    }
    await reload();
  }

  function onTaskAction(event) {
    const button = event.target.closest?.("[data-task-action]");
    const row = button?.closest("tr[data-task-id]");
    const task = row ? state.tasks.find((item) => String(item.id) === row.dataset.taskId) : null;
    if (!task) return;
    switch (button.dataset.taskAction) {
      case "edit":
        page.panels.openEditor(task);
        break;
      case "toggle":
        void toggleTask(task);
        break;
      case "mode":
        page.panels.openMode(task);
        break;
      case "delete":
        void deleteTask(task);
        break;
      default:
        break;
    }
  }

  function onPositionAction(event) {
    const button = event.target.closest?.("[data-position-action]");
    if (!button || button.dataset.positionAction !== "close") return;
    const row = button.closest("tr[data-position-id]");
    const position = row
      ? state.positions.find((item) => String(item.id) === row.dataset.positionId)
      : null;
    if (position) void closePosition(position);
  }

  return {
    init() {
      page = {
        $,
        state,
        api: createApi(requestManager),
        on,
        notify,
        paint: paintHtml,
        paintText,
        setError,
        warningText,
        reload,
        confirm: (options) => ConfirmationDialog.show(options),
      };
      page.dialogs = createPageDialogs($, on);
      page.panels = createDialogs(page);
      page.dialogs.setup($("#perps-page"));
      page.panels.setup();
      on($("#perps-refresh"), "click", () => void reload());
      on($("#perps-add"), "click", () => page?.panels.openEditor());
      on($("#perps-wallet-open"), "click", () => page?.panels.openWallet());
      on($("#perps-notices"), "click", (event) => {
        if (event.target.closest?.('[data-action="retry"]')) void load();
      });
      on($("#perps-tasks"), "click", onTaskAction);
      on($("#perps-positions"), "click", onPositionAction);
      void load();
    },

    activate(ctx) {
      poller = ctx.managePoller(
        new Poller(() => load(), {
          label: "Perps", // l10n-ignore: poller log name
          intervalMs: POLL_MS,
        })
      );
      poller.start({ silent: true });
      void load();
    },

    deactivate() {
      page?.dialogs.closeAll();
    },

    dispose() {
      poller?.stop({ silent: true });
      poller = null;
      listeners.forEach((remove) => remove());
      listeners = [];
      page = null;
      Object.assign(state, initialState());
    },
  };
}

registerPage("perps", createLifecycle());
