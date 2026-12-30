// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// What the perps page shows: the summary chips, the page notices and the three tables
// of copy tasks, open positions and recent fills. Every number and time goes through
// core/format.js, and every label comes from the catalog.

import {
  formatCurrencyUSD,
  formatFixed,
  formatLatencyMs,
  formatNumber,
  formatPercentValue,
  formatTimestamp,
  signedToneClass,
  withUsdSymbol,
} from "../../core/format.js";
import { escapeHtml as esc } from "../../core/utils.js";
import { renderNotice } from "../../ui/notice.js";
import { renderStateView } from "../../ui/state_view.js";
import { renderSummaryChip } from "../../ui/table_toolbar.js";
import { tradingModeMarker } from "../../ui/trading_mode.js";

const DASH = "—";

/** A USDC amount as a dollar figure, compact from a thousand. */
const money = (value) => formatCurrencyUSD(value, { fallback: DASH, trim: false });

/** A USDC amount in full: a compact figure would hide the digits a trader reads. */
function usd(value) {
  const text = formatNumber(value, 2, { fallback: "" });
  return text === "" ? DASH : withUsdSymbol(text);
}

/** A fee, whose cents matter. */
function fee(value) {
  const text = formatNumber(value, 4, { fallback: "" });
  return text === "" ? DASH : withUsdSymbol(text);
}

/** A position size in coins, without trailing zeros. */
export const formatSize = (value) => formatFixed(value, { decimals: 6, trim: true, fallback: DASH });
const leverage = (value) =>
  I18n.t("perps-leverage-value", { value: formatNumber(value, 0, { fallback: DASH }) });
const slippage = (fraction) =>
  formatPercentValue(Number(fraction) * 100, { decimals: 2, plus: "", fallback: DASH });
const time = (value) => formatTimestamp(value, { fallback: DASH });
const count = (value) => formatNumber(value, 0, { fallback: DASH });
/** The mode of the account, named by what backs its positions. */
function accountMode(spotCollateral) {
  if (spotCollateral) return I18n.t("perps-account-mode-unified");
  return I18n.t("perps-account-mode-standard");
}
const tone = (value) => signedToneClass(value, 2);

/** A wallet address as the task book shows it: the first six and the last four characters. */
export function shortAddress(address) {
  const text = String(address ?? "");
  return text.length > 14 ? `${text.slice(0, 6)}…${text.slice(-4)}` : text;
}

/** A column header with an already translated caption. */
function header(caption, className = "") {
  return `<th scope="col"${className ? ` class="${className}"` : ""}>${caption}</th>`;
}

/** A row action: a ghost button with its glyph and its label. */
function actionButton(kind, action, icon, label, extraClass = "") {
  const classes = ["btn", "btn-ghost", "btn-sm", extraClass].filter(Boolean).join(" ");
  return `<button type="button" class="${classes}" data-${kind}-action="${action}"><i class="${icon}" aria-hidden="true"></i><span>${esc(label)}</span></button>`;
}

/** The summary chips of the page toolbar. */
export function renderSummary(status) {
  if (!status) return "";
  const latency = status.latency;
  const account = status.account;
  const network =
    status.network === "testnet" ? I18n.t("perps-network-testnet") : I18n.t("perps-network-mainnet");
  return [
    renderSummaryChip({
      id: "network",
      label: I18n.t("perps-chip-network"),
      value: network,
      format: "text",
      variant: status.network === "testnet" ? "warning" : "success",
    }),
    renderSummaryChip({
      id: "engine",
      label: I18n.t("perps-chip-engine"),
      value: status.running ? I18n.t("perps-engine-running") : I18n.t("perps-engine-stopped"),
      format: "text",
      variant: status.running ? "success" : "secondary",
    }),
    renderSummaryChip({
      id: "balance",
      label: I18n.t("perps-chip-balance"),
      value: account ? usd(account.account_value) : "",
      hidden: !account,
    }),
    renderSummaryChip({
      id: "free-margin",
      label: I18n.t("perps-chip-free-margin"),
      value: account ? usd(account.withdrawable) : "",
      hidden: !account,
    }),
    renderSummaryChip({
      id: "account-mode",
      label: I18n.t("perps-chip-account-mode"),
      value: account ? accountMode(account.spot_collateral) : "",
      format: "text",
      hidden: !account,
    }),
    renderSummaryChip({ id: "tasks", label: I18n.t("perps-chip-tasks"), value: count(status.tasks) }),
    renderSummaryChip({
      id: "live",
      label: I18n.t("common-mode-live"),
      value: count(status.live_tasks),
      hidden: !status.live_tasks,
    }),
    renderSummaryChip({
      id: "positions",
      label: I18n.t("perps-chip-positions"),
      value: count(status.open_positions),
    }),
    renderSummaryChip({
      id: "latency",
      label: I18n.t("perps-chip-latency-p50"),
      value: latency ? formatLatencyMs(latency.p50_ms) : "",
      hidden: !latency,
    }),
    renderSummaryChip({
      id: "latency-p95",
      label: I18n.t("perps-chip-latency-p95"),
      value: latency ? formatLatencyMs(latency.p95_ms) : "",
      hidden: !latency,
    }),
  ].join("");
}

/** The page notices: a failed load first, then what stands against copying. */
export function renderNotices(state) {
  const notices = [];
  if (state.loadError) {
    notices.push(
      renderNotice({
        variant: "error",
        title: I18n.t("perps-load-failed"),
        message: state.loadError,
        action: { id: "retry", label: I18n.t("common-action-retry") },
      })
    );
  }
  const status = state.status;
  if (!status) return notices.join("");
  if (!status.enabled) {
    notices.push(
      renderNotice({
        variant: "warning",
        title: I18n.t("perps-notice-disabled-title"),
        message: I18n.t("perps-notice-disabled-message"),
      })
    );
  } else if (!status.running) {
    notices.push(
      renderNotice({
        variant: "info",
        title: I18n.t("perps-notice-stopped-title"),
        message: I18n.t("perps-notice-stopped-message"),
      })
    );
  }
  const guards = status.guards;
  if (guards && (!guards.connected || guards.paused_until_ms > Date.now())) {
    notices.push(
      renderNotice({
        variant: "warning",
        title: I18n.t("perps-notice-guard-title"),
        message: I18n.t("perps-notice-guard-message"),
      })
    );
  }
  if (!status.account_configured) {
    notices.push(
      renderNotice({
        variant: "info",
        title: I18n.t("perps-notice-account-title"),
        message: I18n.t("perps-notice-account-message"),
      })
    );
  }
  return notices.join("");
}

function taskActions(task) {
  const live = task.mode === "live";
  return [
    actionButton("task", "edit", "icon-pencil", I18n.t("common-action-edit")),
    task.enabled
      ? actionButton("task", "toggle", "icon-pause", I18n.t("perps-action-pause"))
      : actionButton("task", "toggle", "icon-play", I18n.t("perps-action-resume")),
    live
      ? actionButton("task", "mode", "icon-lock", I18n.t("perps-action-disarm"))
      : actionButton("task", "mode", "icon-lock-open", I18n.t("perps-action-arm")),
    actionButton("task", "delete", "icon-trash-2", I18n.t("common-action-delete"), "copy-danger-action"),
  ].join("");
}

function taskRow(task) {
  const coins = Array.isArray(task.coins) ? task.coins : [];
  const status = task.enabled ? I18n.t("perps-status-copying") : I18n.t("perps-status-paused");
  return `<tr data-task-id="${esc(task.id)}">
    <td>${esc(task.name)}</td>
    <td class="num perps-address" title="${esc(task.address)}">${esc(shortAddress(task.address))}</td>
    <td>${esc(coins.join(", "))}</td>
    <td class="num">${esc(money(task.margin_per_trade_usdc))}</td>
    <td class="num">${esc(leverage(task.max_leverage))}</td>
    <td class="num">${esc(money(task.min_source_notional_usdc))}</td>
    <td class="num">${esc(slippage(task.slippage_pct))}</td>
    <td>${tradingModeMarker(task.mode, esc)}</td>
    <td>${esc(status)}</td>
    <td class="num">${esc(count(task.open_positions))}</td>
    <td class="copy-row-actions">${taskActions(task)}</td>
  </tr>`;
}

/** The copy task table, or its empty state. */
export function renderTasks(tasks) {
  if (!tasks.length) {
    return renderStateView({ message: I18n.t("perps-tasks-empty"), compact: true });
  }
  const head = [
    header(esc(I18n.t("perps-col-name"))),
    header(esc(I18n.t("perps-col-wallet"))),
    header(esc(I18n.t("perps-col-markets"))),
    header(esc(I18n.t("perps-col-margin")), "num"),
    header(esc(I18n.t("perps-col-leverage")), "num"),
    header(esc(I18n.t("perps-col-min-size")), "num"),
    header(esc(I18n.t("perps-col-slippage")), "num"),
    header(esc(I18n.t("perps-col-mode"))),
    header(esc(I18n.t("perps-col-status"))),
    header(esc(I18n.t("perps-col-open")), "num"),
    `<th scope="col"><span class="sr-only">${esc(I18n.t("perps-col-actions"))}</span></th>`,
  ].join("");
  return `<div class="copy-table-wrap"><table class="copy-table"><thead><tr>${head}</tr></thead><tbody>${tasks
    .map(taskRow)
    .join("")}</tbody></table></div>`;
}

/** A position's side with the glyph that goes with it. */
function sideMarker(side) {
  const short = side === "short";
  const icon = short ? "icon-trending-down" : "icon-trending-up";
  const label = short ? I18n.t("perps-side-short") : I18n.t("perps-side-long");
  return `<span class="perps-side" data-side="${short ? "short" : "long"}"><i class="${icon}" aria-hidden="true"></i>${esc(label)}</span>`;
}

function positionRow(position) {
  return `<tr data-position-id="${esc(position.id)}">
    <td>${esc(position.coin)}</td>
    <td>${sideMarker(position.side)}</td>
    <td class="num">${esc(formatSize(position.size))}</td>
    <td class="num">${esc(usd(position.entry_px))}</td>
    <td class="num">${esc(usd(position.mark_px))}</td>
    <td class="num">${esc(leverage(position.leverage))}</td>
    <td class="num">${esc(money(position.margin_usdc))}</td>
    <td class="num">${esc(money(position.notional_usdc))}</td>
    <td class="num ${tone(position.unrealized_pnl_usdc)}">${esc(money(position.unrealized_pnl_usdc))}</td>
    <td>${tradingModeMarker(position.mode, esc)}</td>
    <td class="num">${esc(time(position.opened_at_ms))}</td>
    <td class="copy-row-actions">${actionButton("position", "close", "icon-x", I18n.t("perps-action-close"))}</td>
  </tr>`;
}

/** The open position table, or its empty state. */
export function renderPositions(positions) {
  if (!positions.length) {
    return renderStateView({ message: I18n.t("perps-positions-empty"), compact: true });
  }
  const head = [
    header(esc(I18n.t("perps-col-market"))),
    header(esc(I18n.t("perps-col-side"))),
    header(esc(I18n.t("perps-col-size")), "num"),
    header(esc(I18n.t("perps-col-entry")), "num"),
    header(esc(I18n.t("perps-col-mark")), "num"),
    header(esc(I18n.t("perps-col-leverage")), "num"),
    header(esc(I18n.t("perps-col-margin")), "num"),
    header(esc(I18n.t("perps-col-notional")), "num"),
    header(esc(I18n.t("perps-col-pnl")), "num"),
    header(esc(I18n.t("perps-col-mode"))),
    header(esc(I18n.t("perps-col-opened")), "num"),
    `<th scope="col"><span class="sr-only">${esc(I18n.t("perps-col-actions"))}</span></th>`,
  ].join("");
  return `<div class="copy-table-wrap"><table class="copy-table"><thead><tr>${head}</tr></thead><tbody>${positions
    .map(positionRow)
    .join("")}</tbody></table></div>`;
}

function fillRow(fill) {
  const sell = fill.side === "sell";
  return `<tr>
    <td class="num">${esc(time(fill.at_ms))}</td>
    <td>${esc(fill.coin)}</td>
    <td>${esc(sell ? I18n.t("perps-side-sell") : I18n.t("perps-side-buy"))}</td>
    <td class="num">${esc(formatSize(fill.size))}</td>
    <td class="num">${esc(usd(fill.price))}</td>
    <td class="num">${esc(fee(fill.fee_usdc))}</td>
    <td class="num ${tone(fill.realized_pnl_usdc)}">${esc(money(fill.realized_pnl_usdc))}</td>
    <td>${tradingModeMarker(fill.mode, esc)}</td>
  </tr>`;
}

/** The recent fill table, or its empty state. */
export function renderFills(fills) {
  if (!fills.length) {
    return renderStateView({ message: I18n.t("perps-fills-empty"), compact: true });
  }
  const head = [
    header(esc(I18n.t("perps-col-time")), "num"),
    header(esc(I18n.t("perps-col-market"))),
    header(esc(I18n.t("perps-col-side"))),
    header(esc(I18n.t("perps-col-size")), "num"),
    header(esc(I18n.t("perps-col-price")), "num"),
    header(esc(I18n.t("perps-col-fee")), "num"),
    header(esc(I18n.t("perps-col-realized")), "num"),
    header(esc(I18n.t("perps-col-mode"))),
  ].join("");
  return `<div class="copy-table-wrap"><table class="copy-table"><thead><tr>${head}</tr></thead><tbody>${fills
    .map(fillRow)
    .join("")}</tbody></table></div>`;
}
