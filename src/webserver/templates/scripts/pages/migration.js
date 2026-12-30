// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// Migration Dashboard. A single fast view of the migration-only strategy:
//   * live feed of tokens at the bonding-curve threshold or freshly on PumpSwap
//   * the active filter set with pass/fail/pending counts
//   * global quick adjustments and per-token temporary overrides
//   * migration statistics, tracked post-migration performance and open positions
//   * quick actions: manual buy (through the canonical manual_trade flow), details
//
// All prices, percentages and limits rendered from API data are escaped before
// they enter the DOM. `mint` is the only identifier sent back to the server.

import { registerPage } from "../core/lifecycle.js";
import { Poller } from "../core/poller.js";
import { $ } from "../core/dom.js";
import { requestManager } from "../core/request_manager.js";
import * as Utils from "../core/utils.js";
import { manualTrade } from "../ui/manual_trade.js";

const API_BASE = "/api/migration";
const POLL_MS = 5000;

// The migration dashboard is German-only; these labels are intentionally not in
// the shared catalogs, so each user-facing label carries an explicit audit ignore.
const STATUS_META = Object.freeze({
  almost_graduating: { label: "Fast graduiert", className: "is-almost" }, // l10n-ignore: German-only migration dashboard
  migrating: { label: "Migrierend", className: "is-migrating" }, // l10n-ignore: German-only migration dashboard
  just_migrated: { label: "Gerade migriert", className: "is-just" }, // l10n-ignore: German-only migration dashboard
});

const STATUS_TABS = Object.freeze([
  // "all" now means every token that has actually passed all checks. Tokens
  // with only pending checks live in the separate "Prüfung ausstehend" tab.
  { key: "all", label: "Bestanden" }, // l10n-ignore: German-only migration dashboard
  { key: "almost_graduating", label: "Fast graduiert" }, // l10n-ignore: German-only migration dashboard
  { key: "migrating", label: "Migrierend" }, // l10n-ignore: German-only migration dashboard
  { key: "just_migrated", label: "Gerade migriert" }, // l10n-ignore: German-only migration dashboard
  { key: "awaiting", label: "Prüfung ausstehend" }, // l10n-ignore: German-only migration dashboard
]);

// Fields the backend accepts for a temporary per-token override. The effective
// thresholds are prefilled, so saving sends every visible value for this token.
const OVERRIDE_FIELDS = Object.freeze([
  { name: "curve_progress_min_pct", label: "Kurvenfortschritt min.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "dev_holding_max_pct", label: "Dev-Anteil max.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "top10_holders_max_pct", label: "Top-10-Halter max.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "top1_holder_max_pct", label: "Top-1-Halter max.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "bundled_insider_max_pct", label: "Bundled/Insider max.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "sniper_holding_max_pct", label: "Sniper-Bestand max.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "unique_holders_min", label: "Eindeutige Halter min.", unit: "", kind: "count" }, // l10n-ignore: German-only migration dashboard
  { name: "min_liquidity_sol", label: "Min. Liquidität", unit: "SOL", kind: "positive" }, // l10n-ignore: German-only migration dashboard
  { name: "token_age_max_hours", label: "Token-Alter max.", unit: "Std.", kind: "positive" }, // l10n-ignore: German-only migration dashboard
  { name: "lp_lock_min_pct", label: "LP gesperrt min.", unit: "%", kind: "pct" }, // l10n-ignore: German-only migration dashboard
  { name: "dev_sell_max_drop_pct", label: "Dev-Verkauf max. Rückgang", unit: "Pp.", kind: "non_negative" }, // l10n-ignore: German-only migration dashboard
]);

const ESCAPES = Object.freeze({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" });

// Fixed horizons of the post-migration performance statistic. The API stores
// the first observed price after each interval in `horizon_prices`; a missing
// price means that the horizon is not yet confirmed, never a 0 % return.
const HISTORY_HORIZONS = Object.freeze([
  { key: "price_1h_usd", label: "1 Stunde" }, // l10n-ignore: German-only migration dashboard
  { key: "price_6h_usd", label: "6 Stunden" }, // l10n-ignore: German-only migration dashboard
  { key: "price_24h_usd", label: "24 Stunden" }, // l10n-ignore: German-only migration dashboard
]);

function esc(value) {
  return String(value ?? "").replace(/[&<>"']/g, (character) => ESCAPES[character]);
}

function isNumber(value) {
  return typeof value === "number" && Number.isFinite(value);
}

/** Only allow explicit http(s) URLs from API content. */
function safeUrl(value) {
  if (typeof value !== "string" || !value.trim()) return null;
  try {
    const url = new URL(value, window.location.origin);
    return url.protocol === "http:" || url.protocol === "https:" ? url.href : null;
  } catch {
    return null;
  }
}

function formatNumber(value, digits = 1) {
  if (!isNumber(value)) return "—";
  return value.toLocaleString("de-DE", { maximumFractionDigits: digits }); // l10n-format-ok: German-only migration dashboard number format
}

function formatCount(value) {
  if (!isNumber(value)) return "—";
  return Math.round(value).toLocaleString("de-DE"); // l10n-format-ok: German-only migration dashboard number format
}

function formatPct(value, digits = 2) {
  if (!isNumber(value)) return "—";
  return `${formatNumber(value, digits)} %`;
}

function formatSol(value, digits = 1) {
  if (!isNumber(value)) return "—";
  return `${formatNumber(value, digits)} SOL`;
}

function formatUsd(value, compact = false) {
  if (!isNumber(value)) return "—";
  if (compact) {
    return new Intl.NumberFormat("de-DE", { // l10n-format-ok: German-only migration dashboard number format
      style: "currency",
      currency: "USD",
      notation: "compact",
      maximumFractionDigits: 2,
    }).format(value);
  }
  if (value !== 0 && Math.abs(value) < 1) {
    const digits = Math.min(10, Math.max(2, 2 - Math.floor(Math.log10(Math.abs(value)))));
    const text = value.toFixed(digits).replace(/0+$/, "").replace(/\.$/, "");
    return `${text.replace(".", ",")} $`;
  }
  return new Intl.NumberFormat("de-DE", { // l10n-format-ok: German-only migration dashboard number format
    style: "currency",
    currency: "USD",
    maximumFractionDigits: 2,
  }).format(value);
}

function formatSignedPercent(value) {
  if (!isNumber(value)) return "—";
  const rounded = Math.abs(value) < 0.005 ? 0 : value;
  return `${rounded > 0 ? "+" : ""}${formatNumber(rounded, 2)} %`;
}

function toneForPercent(value) {
  if (!isNumber(value) || value === 0) return "is-flat";
  return value > 0 ? "is-positive" : "is-negative";
}

function currentTimestamp() {
  const generated = state.dashboard?.generated_at;
  return isNumber(generated) ? generated : Math.floor(Date.now() / 1000);
}

function formatAge(createdAt) {
  if (!isNumber(createdAt)) return "—";
  const seconds = Math.max(0, currentTimestamp() - createdAt);
  if (seconds < 60) return `${Math.floor(seconds)} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} Min.`;
  const hours = Math.floor(minutes / 60);
  const remainderMinutes = minutes % 60;
  if (hours < 24) return remainderMinutes ? `${hours} Std. ${remainderMinutes} Min.` : `${hours} Std.`;
  const days = Math.floor(hours / 24);
  return `${days} T. ${hours % 24} Std.`;
}

function formatTime(timestamp) {
  if (!isNumber(timestamp)) return "—";
  return new Date(timestamp * 1000).toLocaleTimeString("de-DE", { // l10n-format-ok: German-only migration dashboard date format
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function formatDateTime(timestamp) {
  if (!isNumber(timestamp)) return "—";
  return new Date(timestamp * 1000).toLocaleString("de-DE", { // l10n-format-ok: German-only migration dashboard date format
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function formatAgo(timestamp) {
  if (!isNumber(timestamp)) return "—";
  const seconds = Math.max(0, currentTimestamp() - timestamp);
  if (seconds < 10) return "gerade eben";
  if (seconds < 60) return `vor ${Math.floor(seconds)} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `vor ${minutes} Min.`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `vor ${hours} Std.`;
  return `vor ${Math.floor(hours / 24)} T.`;
}

function shortAddress(address) {
  if (typeof address !== "string" || address.length <= 14) return address || "—";
  return `${address.slice(0, 5)}…${address.slice(-5)}`;
}

function statusMeta(status) {
  return STATUS_META[status] || { label: String(status || "Unbekannt"), className: "" };
}

function socialLabel(kind) {
  const normalized = String(kind || "").toLowerCase();
  if (normalized === "x" || normalized.includes("twitter")) return "X";
  if (normalized.includes("telegram")) return "Telegram";
  if (normalized.includes("web") || normalized.includes("site")) return "Web";
  return kind || "Link";
}

function sourceName(value) {
  const raw = String(value ?? "").trim();
  if (!raw) return "—";
  const known = {
    pump_portal: "PumpPortal",
    dexploit: "Dexploit",
    dexscreener: "DexScreener",
    rugcheck: "Rugcheck",
    onchain: "On-Chain",
    onchain_rpc: "Solana-RPC",
    pumpswap_rpc: "PumpSwap-RPC",
    pump_creator_rpc: "Pump.fun-Creator-RPC",
    local_heuristic: "Lokale Heuristik",
    unknown: "unbekannt",
  };
  return known[raw] || raw.replace(/_/g, " ");
}

// Position provenance labels used by the migration-only position table. Only a
// position whose mint is still tracked or appears in the migration history is
// returned by the API, so the origin is supplementary context rather than a
// filter on the client.
function originLabel(value) {
  const labels = {
    auto: "Auto-Strategie", // l10n-ignore: German-only migration dashboard
    manual: "Manuell", // l10n-ignore: German-only migration dashboard
    copy: "Copy-Trading", // l10n-ignore: German-only migration dashboard
    external: "Extern", // l10n-ignore: German-only migration dashboard
  };
  return labels[String(value || "").toLowerCase()] || "Unbekannt"; // l10n-ignore: German-only migration dashboard
}

function managementLabel(value) {
  const labels = {
    auto_trader: "Auto-Trader", // l10n-ignore: German-only migration dashboard
    user_only: "Manuelle Verwaltung", // l10n-ignore: German-only migration dashboard
    copy_task: "Copy-Task", // l10n-ignore: German-only migration dashboard
    hybrid: "Hybrid", // l10n-ignore: German-only migration dashboard
  };
  return labels[String(value || "").toLowerCase()] || "Unbekannt"; // l10n-ignore: German-only migration dashboard
}

function checkClass(status) {
  return ["pass", "fail", "pending"].includes(status) ? status : "pending";
}

function checkLabel(status) {
  return { pass: "Bestanden", fail: "Fehlgeschlagen", pending: "Ausstehend" }[checkClass(status)];
}

function checkIcon(status) {
  return { pass: "✓", fail: "✕", pending: "…" }[checkClass(status)];
}

function isHeuristic(metrics) {
  return [metrics?.bundled_insider_source, metrics?.sniper_source].some((source) =>
    typeof source === "string" && (source.toLowerCase().includes("heuristic") || source.toLowerCase().includes("heuristik"))
  );
}

function errorText(error) {
  const apiError = error?.error;
  if (apiError?.message) return String(apiError.message);
  if (error?.detail) return String(error.detail);
  if (error?.message) return String(error.message);
  return "Die Anfrage ist fehlgeschlagen.";
}

function notify(type, title, message) {
  try {
    Utils.showToast({ type, title, ...(message ? { message } : {}) });
  } catch {
    // Toasts are best-effort; a missing toast must never break the dashboard.
  }
}

let state = {
  dashboard: null,
  statusFilter: "all",
  quickDirty: false,
  quickInitialized: false,
  modalMint: null,
  modalDetail: null,
  modalTrigger: null,
};

let elements = null;
let poller = null;
let loading = null;
let listeners = [];

async function apiRequest(path, { method = "GET", body } = {}) {
  const write = method !== "GET";
  const options = {
    method,
    priority: write ? "high" : "normal",
    skipDedup: write,
    retryOnConnectionError: !write,
  };
  if (body !== undefined) {
    options.headers = { "Content-Type": "application/json" };
    options.body = JSON.stringify(body);
  }
  try {
    return await requestManager.fetch(`${API_BASE}${path}`, options);
  } catch (error) {
    throw new Error(errorText(error));
  }
}

function on(target, type, handler, options) {
  if (!target) return;
  target.addEventListener(type, handler, options);
  listeners.push(() => target.removeEventListener(type, handler, options));
}

function findToken(mint) {
  if (state.modalDetail?.token?.mint === mint) return state.modalDetail.token;
  // Tokens with pending checks are not in `feed` (which is passed-only) but
  // still need buy/detail/adjust actions from the dashboard.
  return state.dashboard?.feed?.find((record) => record.mint === mint)
    || state.dashboard?.awaiting_feed?.find((record) => record.mint === mint)
    || null;
}

function emptyState(icon, title, text) {
  return `<div class="mg-empty"><div class="mg-empty-icon" aria-hidden="true">${esc(icon)}</div><div class="mg-empty-title">${esc(title)}</div><div class="mg-empty-text">${esc(text)}</div></div>`;
}

function avatarHtml(imageUrl, label) {
  const safe = safeUrl(imageUrl);
  if (safe) {
    return `<div class="mg-token-avatar" aria-hidden="true"><img src="${esc(safe)}" alt="" loading="lazy" referrerpolicy="no-referrer"></div>`;
  }
  const initial = String(label || "?").trim().slice(0, 1).toUpperCase() || "?";
  return `<div class="mg-token-avatar" aria-hidden="true">${esc(initial)}</div>`;
}

function statusBadge(status) {
  const meta = statusMeta(status);
  return `<span class="mg-status ${meta.className}">${esc(meta.label)}</span>`;
}

function metricCard(label, value, tone = "") {
  return `<div class="mg-metric"><span class="mg-metric-label">${esc(label)}</span><span class="mg-metric-value ${tone}">${esc(value)}</span></div>`;
}

function detailMetric(label, value, tone = "") {
  return `<div class="mg-detail-card"><span class="mg-metric-label">${esc(label)}</span><span class="mg-metric-value ${tone}">${esc(value)}</span></div>`;
}

function socialsHtml(socials) {
  const links = (Array.isArray(socials) ? socials : [])
    .map((social) => ({ url: safeUrl(social?.url), label: socialLabel(social?.kind) }))
    .filter((social) => social.url);
  if (!links.length) return "";
  return `<div class="mg-socials">${links
    .map(
      (social) =>
        `<a class="mg-social" href="${esc(social.url)}" target="_blank" rel="noopener noreferrer" title="${esc(social.label)} öffnen" translate="no">${esc(social.label)}</a>`
    )
    .join("")}</div>`;
}

function authorityText(value) {
  if (value === true) return "Widerrufen";
  if (value === false) return "Aktiv";
  return "—";
}

function progressText(record) {
  const metrics = record.metrics || {};
  if (record.status === "just_migrated") return "Migriert";
  // A full curve can still be waiting for its PumpSwap pool confirmation.
  if (metrics.curve_complete === true) return "Abgeschlossen";
  if (isNumber(metrics.curve_progress_pct)) return formatPct(metrics.curve_progress_pct, 1);
  return "—";
}

function progressWidth(record) {
  const metrics = record.metrics || {};
  if (record.status === "just_migrated" || metrics.curve_complete === true) return 100;
  if (isNumber(metrics.curve_progress_pct)) return Math.max(0, Math.min(100, metrics.curve_progress_pct));
  return 0;
}

function renderUpdated(dashboard) {
  if (!elements.updated) return;
  if (!isNumber(dashboard.generated_at)) {
    elements.updated.textContent = "Verbunden"; // l10n-ignore: German-only migration dashboard
    return;
  }
  elements.updated.textContent = `Aktualisiert ${formatTime(dashboard.generated_at)} · alle ${Math.round(POLL_MS / 1000)} s`; // l10n-ignore: German-only migration dashboard
}

function renderCoverage(dashboard) {
  if (!elements.coverage) return;
  const notes = Array.isArray(dashboard.coverage) ? dashboard.coverage.filter(Boolean) : [];
  if (!notes.length) {
    elements.coverage.hidden = true;
    elements.coverage.innerHTML = "";
    return;
  }
  elements.coverage.hidden = false;
  elements.coverage.innerHTML = `
    <div aria-hidden="true">!</div>
    <div translate="no"><strong>Abdeckungshinweise</strong><ul>${notes.map((note) => `<li>${esc(note)}</li>`).join("")}</ul></div>`;
}

function renderKpis(dashboard) {
  if (!elements.kpis) return;
  const counts = dashboard.counts || {};
  const cards = [
    { label: "Jetzt bestanden", value: counts.passed, sub: `von ${formatCount(counts.tracked || 0)} verfolgt`, tone: "is-passed" }, // l10n-ignore: German-only migration dashboard
    { label: "Prüfung ausstehend", value: counts.awaiting, sub: "offene Checks, noch kein Fehlschlag", tone: "is-awaiting" }, // l10n-ignore: German-only migration dashboard
    { label: "Fast graduiert", value: counts.almost_graduating, sub: "auf der Kurve an/über der Schwelle", tone: "is-almost" }, // l10n-ignore: German-only migration dashboard
    { label: "Migrierend", value: counts.migrating, sub: "Migrationssignal läuft", tone: "is-migrating" }, // l10n-ignore: German-only migration dashboard
    { label: "Gerade migriert", value: counts.just_migrated, sub: "innerhalb des Beobachtungsfensters", tone: "is-just" }, // l10n-ignore: German-only migration dashboard
    { label: "Abgelehnt", value: counts.rejected, sub: "mindestens ein Filter nicht bestanden", tone: "is-rejected" }, // l10n-ignore: German-only migration dashboard
  ];
  elements.kpis.innerHTML = cards
    .map(
      (card) => `
      <div class="mg-kpi ${card.tone}">
        <div class="mg-kpi-label">${esc(card.label)}</div>
        <div class="mg-kpi-value">${esc(formatCount(isNumber(card.value) ? card.value : 0))}</div>
        <div class="mg-kpi-sub">${esc(card.sub)}</div>
      </div>`
    )
    .join("");
}

function renderTabs(dashboard) {
  if (!elements.tabs) return;
  const feed = Array.isArray(dashboard.feed) ? dashboard.feed : [];
  const awaitingFeed = Array.isArray(dashboard.awaiting_feed) ? dashboard.awaiting_feed : [];
  // "all" counts only fully passed tokens; pending-only tokens have their own
  // tab and must not inflate the passed count.
  const counts = { all: feed.length, awaiting: awaitingFeed.length, almost_graduating: 0, migrating: 0, just_migrated: 0 };
  for (const record of feed) {
    if (record.status in counts) counts[record.status] += 1;
  }
  elements.tabs.innerHTML = STATUS_TABS.map((tab) => {
    const active = state.statusFilter === tab.key;
    return `<button class="mg-tab${active ? " is-active" : ""}" type="button" role="tab" aria-selected="${active}" data-mg-status="${esc(tab.key)}">
      ${esc(tab.label)}<span class="mg-tab-count">${esc(formatCount(counts[tab.key] || 0))}</span>
    </button>`;
  }).join("");
}

function renderFeedToken(record) {
  const metrics = record.metrics || {};
  const meta = statusMeta(record.status);
  const mint = String(record.mint || "");
  const symbol = metrics.symbol || `${mint.slice(0, 6)}…`;
  const name = metrics.name || "Unbekannter Token";
  const discovered = Array.isArray(record.discovery_sources) && record.discovery_sources.length
    ? `über ${record.discovery_sources.map(sourceName).join(", ")}`
    : "";
  const heuristicChip = isHeuristic(metrics) ? `<span class="mg-chip is-heuristic" title="Bundler-/Sniper-Werte stammen aus der lokalen Top-Halter-Heuristik" translate="no">Heuristik</span>` : "";
  const socials = socialsHtml(metrics.socials);
  const socialCount = isNumber(metrics.social_count) ? metrics.social_count : null;
  // Open checks no longer count as "Bestanden". A token with pending checks and
  // no failed check is shown as "Prüfung ausstehend"; missing measurements stay
  // visible as a count so the status can never be mistaken for complete evidence.
  const awaiting = record.evaluation?.awaiting === true;
  const pendingChecks = (Array.isArray(record.evaluation?.checks) ? record.evaluation.checks : []).filter(
    (check) => check.status === "pending",
  ).length;
  const pendingChip = pendingChecks
    ? `<span class="mg-chip" title="Fehlende Messwerte werden nicht als Fehler gewertet">${esc(formatCount(pendingChecks))} offen</span>` // l10n-ignore: German-only migration dashboard
    : "";
  const overrideChip = record.override_active
    ? `<span class="mg-chip">Temporäre Filteranpassung</span>` // l10n-ignore: German-only migration dashboard
    : "";
  const resultChip = awaiting
    ? `<span class="mg-chip is-warn">Prüfung ausstehend</span>` // l10n-ignore: German-only migration dashboard
    : `<span class="mg-chip">Alle Filter bestanden</span>`; // l10n-ignore: German-only migration dashboard
  const priceLine = isNumber(metrics.price_usd)
    ? `<span class="mg-price-line" translate="no">Preis <strong>${esc(formatUsd(metrics.price_usd))}</strong>${
        isNumber(metrics.market_cap_usd) ? `<span translate="no"> · Marktkap. <strong>${esc(formatUsd(metrics.market_cap_usd, true))}</strong></span>` : ""
      }</span>`
    : "";
  const age = isNumber(metrics.created_at) ? `<span class="mg-token-age" translate="no">Alter ${esc(formatAge(metrics.created_at))}</span>` : "";

  const metricItems = [
    ["Dev-Anteil", formatPct(metrics.dev_holding_pct), ""],
    ["Top-10-Halter", formatPct(metrics.top10_holders_pct), ""],
    ["Top-1-Halter", formatPct(metrics.top1_holder_pct), ""],
    ["Bundled/Insider", formatPct(metrics.bundled_insider_pct), ""],
    ["Sniper", formatPct(metrics.sniper_holding_pct), ""],
    ["Eindeutige Halter", formatCount(metrics.unique_holders), ""],
    ["Liquidität", formatSol(metrics.liquidity_sol), ""],
    ["LP gesperrt", formatPct(metrics.lp_locked_pct, 0), ""],
    ["X-Links", socialCount === null ? "—" : formatCount(socialCount), ""],
  ];

  return `
    <article class="mg-token" data-mint="${esc(mint)}" translate="no">
      <div class="mg-token-top">
        <div class="mg-token-id">
          ${avatarHtml(metrics.image_url, symbol)}
          <div class="mg-token-title">
            <div class="mg-token-symbol-row">
              <span class="mg-token-symbol" title="${esc(symbol)}">${esc(symbol)}</span>
              ${statusBadge(record.status)}
              ${heuristicChip}
            </div>
            <div class="mg-token-name" title="${esc(name)}">${esc(name)}</div>
            <div class="mg-token-meta">
              <code title="${esc(mint)}">${esc(shortAddress(mint))}</code>
              ${age}
              ${discovered ? `<span>${esc(discovered)}</span>` : ""}
            </div>
          </div>
        </div>
        <div class="mg-token-right">
          ${overrideChip}
          ${resultChip}
          ${pendingChip}
        </div>
      </div>

      <div class="mg-token-curve">
        <div class="mg-curve-head"><span>${esc(meta.label)} · Fortschritt der Bonding Curve</span><strong>${esc(progressText(record))}</strong></div>
        <div class="mg-progress" role="progressbar" aria-label="Fortschritt der Bonding Curve" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${Math.round(progressWidth(record))}">
          <div class="mg-progress-fill" style="width: ${progressWidth(record)}%"></div>
        </div>
      </div>

      <div class="mg-token-metrics">${metricItems.map(([label, value, tone]) => metricCard(label, value, tone)).join("")}</div>

      <div class="mg-token-footer">
        <div class="mg-token-footer-side">${socials}${priceLine}</div>
        <div class="mg-token-actions">
          <button class="mg-btn mg-btn-buy mg-btn-sm" type="button" data-mg-action="buy" data-mint="${esc(mint)}">Kaufen</button>
          <button class="mg-btn mg-btn-sm" type="button" data-mg-action="details" data-mint="${esc(mint)}">Details</button>
          <button class="mg-btn mg-btn-sm" type="button" data-mg-action="adjust" data-mint="${esc(mint)}">Filter anpassen</button>
        </div>
      </div>
    </article>`;
}

function renderFeed(dashboard) {
  if (!elements.feed) return;
  const feed = Array.isArray(dashboard.feed) ? dashboard.feed : [];
  const awaitingFeed = Array.isArray(dashboard.awaiting_feed) ? dashboard.awaiting_feed : [];
  const showAwaiting = state.statusFilter === "awaiting";
  const source = showAwaiting ? awaitingFeed : feed;
  const visible = (showAwaiting || state.statusFilter === "all") ? source : source.filter((record) => record.status === state.statusFilter);
  if (!visible.length) {
    let title = "Keine qualifizierten Token in dieser Phase";
    let text = "In diesem Statusfilter besteht derzeit kein Token alle Prüfungen.";
    if (showAwaiting) {
      title = "Keine Token mit offenen Prüfungen";
      text = "Alle verfolgten Kandidaten sind vollständig geprüft oder haben mindestens eine Prüfung nicht bestanden.";
    } else if (state.statusFilter === "all" && !feed.length && awaitingFeed.length) {
      // No token fully passes yet, but pending candidates must stay reachable.
      title = "Noch kein Token vollständig bestanden";
      text = `${formatCount(awaitingFeed.length)} Token warten auf offene Prüfungen – siehe Tab „Prüfung ausstehend“.`;
    } else if (state.statusFilter === "all" && !feed.length) {
      title = dashboard.counts?.tracked ? "Kein Token besteht alle Filter" : "Warte auf die erste Migration";
      text = dashboard.counts?.tracked
        ? "Kandidaten werden verfolgt, aber noch besteht keiner alle aktiven Prüfungen. Die Filterübersicht zeigt, woran die Token derzeit scheitern."
        : "Gerade migrierte Token treffen über PumpPortal ein, sobald eine Migration erfolgt. Kandidaten kurz vor der Graduation erfordern einen Dexploit-API-Schlüssel; siehe Erkennungsquellen unten.";
    }
    elements.feed.innerHTML = emptyState("◎", title, text);
    return;
  }
  elements.feed.innerHTML = visible.map(renderFeedToken).join("");
}

function renderFilters(dashboard) {
  if (!elements.filterList) return;
  const active = Array.isArray(dashboard.active_filters) ? dashboard.active_filters : [];
  const statById = new Map((Array.isArray(dashboard.filter_stats) ? dashboard.filter_stats : []).map((stat) => [stat.id, stat]));
  if (elements.passCount) elements.passCount.textContent = formatCount(dashboard.counts?.passed || 0);
  if (elements.awaitingCount) elements.awaitingCount.textContent = formatCount(dashboard.counts?.awaiting || 0);

  if (!active.length) {
    elements.filterList.innerHTML = emptyState("⚙", "Keine aktiven Filter", "Die Filter-Engine wurde noch nicht initialisiert.");
    return;
  }

  const groups = [
    { key: "mandatory", title: "Pflichtfilter" }, // l10n-ignore: German-only migration dashboard
    { key: "quality", title: "Qualitätsfilter" }, // l10n-ignore: German-only migration dashboard
  ];
  const overridesChip = dashboard.active_overrides
    ? `<div class="mg-filter-group" translate="no"><span class="mg-chip">Temporäre Token-Anpassungen aktiv: ${esc(formatCount(dashboard.active_overrides))}</span></div>`
    : "";
  elements.filterList.innerHTML =
    overridesChip +
    groups
      .map((group) => {
        const filters = active.filter((filter) => filter.group === group.key);
        if (!filters.length) return "";
        return `<div class="mg-filter-group" translate="no">
          <div class="mg-filter-group-title">${esc(group.title)}</div>
          ${filters
            .map((filter) => {
              const stat = statById.get(filter.id) || { pass: 0, fail: 0, pending: 0 };
              return `<div class="mg-filter-row" title="${esc(filter.description || "")}" translate="no">
                <div class="mg-filter-main">
                  <div class="mg-filter-label">${esc(filter.label)}</div>
                  <div class="mg-filter-limit">${esc(filter.limit_text || "")}</div>
                </div>
                <div class="mg-filter-counts" aria-label="bestanden, fehlgeschlagen, ausstehend">
                  <span class="mg-count-chip pass" title="Bestanden">${esc(formatCount(stat.pass))}</span>
                  <span class="mg-count-chip fail" title="Fehlgeschlagen">${esc(formatCount(stat.fail))}</span>
                  <span class="mg-count-chip pending" title="Ausstehend">${esc(formatCount(stat.pending))}</span>
                </div>
              </div>`;
            })
            .join("")}
        </div>`;
      })
      .join("");
}

function syncQuickForm(dashboard) {
  if (!elements.quickDev || !elements.quickTop10 || !elements.quickLiquidity) return;
  if (state.quickDirty) return;
  const thresholds = dashboard.thresholds || {};
  if (!state.quickInitialized || !state.quickDirty) {
    elements.quickDev.value = isNumber(thresholds.dev_holding_max_pct) ? String(thresholds.dev_holding_max_pct) : "";
    elements.quickTop10.value = isNumber(thresholds.top10_holders_max_pct) ? String(thresholds.top10_holders_max_pct) : "";
    elements.quickLiquidity.value = isNumber(thresholds.min_liquidity_sol) ? String(thresholds.min_liquidity_sol) : "";
    state.quickInitialized = true;
  }
}

function renderStats(dashboard) {
  if (!elements.stats) return;
  const stats = dashboard.stats || {};
  const windows = [
    { label: "Letzte Stunde", passed: stats.migrations_1h, observed: stats.observed_1h }, // l10n-ignore: German-only migration dashboard
    { label: "Letzte 6 Stunden", passed: stats.migrations_6h, observed: stats.observed_6h }, // l10n-ignore: German-only migration dashboard
    { label: "Letzte 24 Stunden", passed: stats.migrations_24h, observed: stats.observed_24h }, // l10n-ignore: German-only migration dashboard
  ];
  // The performance numbers are now passed-only medians at the fixed 1h/6h/24h
  // horizons. Each card also exposes the sample count so users can judge how
  // meaningful the median is. A missing horizon is shown as "—", never as 0 %.
  const horizons = [
    { key: "performance_1h", label: "1 Stunde" }, // l10n-ignore: German-only migration dashboard
    { key: "performance_6h", label: "6 Stunden" }, // l10n-ignore: German-only migration dashboard
    { key: "performance_24h", label: "24 Stunden" }, // l10n-ignore: German-only migration dashboard
  ];
  const performanceCards = horizons
    .map((horizon) => {
      const performance = stats[horizon.key] || {};
      const median = performance.median_pct;
      const samples = isNumber(performance.samples) ? performance.samples : 0;
      const sampleText =
        samples > 0
          ? `${formatCount(samples)} bestandene Migration${samples === 1 ? "" : "en"} mit bestätigtem Preis`
          : "Noch keine bestätigten Preise für diesen Horizont";
      return `<div class="mg-perf-card" translate="no">
        <div class="mg-perf-label">Median nach ${esc(horizon.label)}</div>
        <div class="mg-perf-value ${toneForPercent(median)}">${esc(formatSignedPercent(median))}</div>
        <div class="mg-perf-meta">${esc(sampleText)}</div>
      </div>`;
    })
    .join("");
  // l10n-ignore: German-only migration dashboard labels
  elements.stats.innerHTML = `
    <div class="mg-window-grid">
      ${windows
        .map(
          (window) => `
          <div class="mg-window" translate="no">
            <div class="mg-window-title">${esc(window.label)}</div>
            <div class="mg-window-passed">${esc(formatCount(isNumber(window.passed) ? window.passed : 0))}</div>
            <div class="mg-window-observed"><strong>${esc(formatCount(isNumber(window.observed) ? window.observed : 0))}</strong> beobachtete Migrationen · bestandene Migrationen grün markiert</div>
          </div>`
        )
        .join("")}
    </div>
    <div class="mg-perf-grid" role="group" aria-label="Median-Entwicklung bestandener Migrationen nach festen Horizonten">
      ${performanceCards}
    </div>
    <div class="mg-perf-note" translate="no">Nur bestandene Migrationen mit bestätigtem Einstiegspreis und bestätigtem Preis am jeweiligen Horizont werden berücksichtigt.</div>`;
}

function renderPositions(dashboard) {
  if (!elements.positions) return;
  const positions = Array.isArray(dashboard.open_positions) ? dashboard.open_positions : [];
  if (!positions.length) {
    elements.positions.innerHTML = emptyState("◇", "Keine migrationsbezogenen offenen Positionen", "Offene Positionen zu beobachteten Migrationen erscheinen hier nach der Ausführung.");
    return;
  }
  const rows = positions
    .slice(0, 30)
    .map((position) => {
      const symbol = position.symbol || position.name || `${String(position.mint || "").slice(0, 6)}…`;
      const pnl = position.unrealized_pnl_percent;
      return `<tr>
        <td><div class="mg-symbol"><strong>${esc(symbol)}</strong><span>${esc(shortAddress(position.mint))}</span></div></td>
        <td>${esc(originLabel(position.origin))}</td>
        <td>${esc(managementLabel(position.management))}</td>
        <td class="mg-number">${esc(formatUsd(position.entry_price))}</td>
        <td class="mg-number">${esc(formatUsd(position.current_price))}</td>
        <td class="mg-number">${esc(formatSol(position.entry_size_native, 2))}</td>
        <td class="is-right mg-number ${toneForPercent(pnl)}">${esc(formatSignedPercent(pnl))}</td>
      </tr>`;
    })
    .join("");
  // l10n-ignore: German-only migration dashboard table
  elements.positions.innerHTML = `<div class="mg-table-wrap"><table class="mg-table">
    <thead><tr><th>Token</th><th>Herkunft</th><th>Verwaltung</th><th>Einstieg</th><th>Aktuell</th><th>Größe</th><th class="is-right">Unrealisiert</th></tr></thead>
    <tbody>${rows}</tbody>
  </table></div>${positions.length > 30 ? `<div class="mg-panel-head" translate="no"><p>Es werden die ersten 30 von ${esc(formatCount(positions.length))} migrationsbezogenen Positionen angezeigt.</p></div>` : ""}`;
}

function renderSources(dashboard) {
  if (!elements.sources) return;
  const sources = Array.isArray(dashboard.sources) ? dashboard.sources : [];
  if (!sources.length) {
    elements.sources.innerHTML = emptyState("⇄", "Noch kein Quellenstatus", "Der Migrations-Service meldet hier jede Erkennungs- und Anreicherungsquelle.");
    return;
  }
  elements.sources.innerHTML = sources
    .map((source) => {
      const on = Boolean(source.enabled && source.connected);
      const waiting = Boolean(source.enabled && !source.connected);
      const dot = on ? "is-on" : waiting ? "is-warn" : "";
      const stateClass = on ? "is-on" : waiting ? "is-warn" : "";
      const stateText = on ? "Verbunden" : waiting ? "Wartet / getrennt" : "Deaktiviert";
      return `<div class="mg-source">
        <span class="mg-dot ${dot}" aria-hidden="true"></span>
        <div class="mg-source-copy">
          <div class="mg-source-title"><span>${esc(source.label || source.id || "Quelle")}</span><span class="mg-source-state ${stateClass}">${esc(stateText)}</span></div>
          <div class="mg-source-detail">${esc(source.detail || "Keine Details gemeldet.")}</div>
          ${isNumber(source.last_event_at) ? `<div class="mg-source-last" translate="no">Letztes Ereignis ${esc(formatAgo(source.last_event_at))}</div>` : ""}
        </div>
      </div>`;
    })
    .join("");
}

/**
 * Return the return in percent at one of the fixed post-migration horizons.
 * Only a confirmed horizon price is used; missing values stay `null` so the
 * table renders an em dash instead of implying a zero return.
 */
function historyHorizonReturn(entry, priceKey) {
  const entryPrice = entry?.entry_price_usd;
  const horizonPrice = entry?.horizon_prices?.[priceKey];
  if (!isNumber(entryPrice) || entryPrice <= 0 || !isNumber(horizonPrice)) return null;
  return ((horizonPrice / entryPrice) - 1) * 100;
}

function renderHorizonRows(entry) {
  const rows = HISTORY_HORIZONS.map((horizon) => {
    const performance = historyHorizonReturn(entry, horizon.key);
    const price = entry?.horizon_prices?.[horizon.key];
    return `<div class="mg-address-row">
      <span>${esc(horizon.label)}</span>
      <code>${esc(formatUsd(price))} · <span class="${toneForPercent(performance)}">${esc(formatSignedPercent(performance))}</span></code>
    </div>`;
  }).join("");
  return rows;
}

function historyResult(entry) {
  const passed = entry?.passed_filters === true;
  const awaiting = entry?.awaiting_filters === true;
  // Awaiting history rows existed before the new field was added
  // (`awaiting_filters` defaults to false in serde), so older rows still
  // read as passed/rejected rather than disappearing.
  if (awaiting) return { label: "Prüfung ausstehend", pillClass: "is-warn" }; // l10n-ignore: German-only migration dashboard
  if (passed) return { label: "Bestanden", pillClass: "is-pass" }; // l10n-ignore: German-only migration dashboard
  return { label: "Abgelehnt", pillClass: "is-fail" }; // l10n-ignore: German-only migration dashboard
}

function renderHistory(dashboard) {
  if (!elements.history) return;
  const history = Array.isArray(dashboard.history) ? dashboard.history : [];
  if (!history.length) {
    elements.history.innerHTML = emptyState("↗", "Noch keine bestätigten Migrationen", "Bestätigte PumpSwap-Migrationen werden hier mit ihrem Filterergebnis und ihrer verfolgten Entwicklung erfasst.");
    return;
  }
  const rows = history
    .slice(0, 20)
    .map((entry) => {
      // The table shows the fixed 1h horizon, matching the new performance
      // metric. The full 1h/6h/24h view lives behind the "Prüfungen" action.
      const performance = historyHorizonReturn(entry, "price_1h_usd");
      const symbol = entry.symbol || `${String(entry.mint || "").slice(0, 6)}…`;
      const result = historyResult(entry);
      const checkCount = Array.isArray(entry.checks) ? entry.checks.length : 0;
      const checksButtonLabel = "Gespeicherte Prüfungen anzeigen"; // l10n-ignore: German-only migration dashboard
      return `<tr>
        <td class="mg-number">${esc(formatDateTime(entry.migrated_at))}</td>
        <td><div class="mg-symbol"><strong>${esc(symbol)}</strong><span>${esc(shortAddress(entry.mint))}</span></div></td>
        <td><span class="mg-pill ${result.pillClass}">${esc(result.label)}</span></td>
        <td>${esc(sourceName(entry.origin || "—"))}</td>
        <td class="mg-number">${esc(formatUsd(entry.entry_price_usd))}</td>
        <td class="mg-number">${esc(formatUsd(entry.last_price_usd))}</td>
        <td class="is-right mg-number ${toneForPercent(performance)}">${esc(formatSignedPercent(performance))}</td>
        <td class="is-right"><button class="mg-btn mg-btn-ghost mg-btn-sm" type="button" data-mg-action="history" data-mint="${esc(entry.mint || "")}" data-migrated="${esc(entry.migrated_at ?? "")}" aria-label="${esc(checksButtonLabel)}">${checkCount ? `Prüfungen (${esc(formatCount(checkCount))})` : "Details"}</button></td>
      </tr>`;
    })
    .join("");
  // l10n-ignore: German-only migration dashboard table
  elements.history.innerHTML = `<div class="mg-table-wrap"><table class="mg-table">
    <thead><tr><th>Migriert</th><th>Token</th><th>Filter</th><th>Quelle</th><th>Einstieg</th><th>Zuletzt</th><th class="is-right">1h</th><th class="is-right">Prüfungen</th></tr></thead>
    <tbody>${rows}</tbody>
  </table></div>${history.length > 20 ? `<div class="mg-panel-head" translate="no"><p>Es werden die letzten 20 von ${esc(formatCount(history.length))} erfassten Migrationen angezeigt.</p></div>` : ""}`;
}

function render() {
  const dashboard = state.dashboard;
  if (!dashboard || !elements) return;
  renderUpdated(dashboard);
  renderCoverage(dashboard);
  renderKpis(dashboard);
  renderTabs(dashboard);
  renderFeed(dashboard);
  renderFilters(dashboard);
  syncQuickForm(dashboard);
  renderStats(dashboard);
  renderPositions(dashboard);
  renderSources(dashboard);
  renderHistory(dashboard);
}

function setError(message) {
  if (!elements?.error) return;
  const text = message || "";
  elements.error.hidden = !text;
  elements.error.textContent = text;
}

function load() {
  if (loading) return loading;
  loading = (async () => {
    try {
      const dashboard = await apiRequest("/dashboard");
      if (!elements) return;
      state.dashboard = dashboard;
      setError("");
      render();
    } catch (error) {
      if (!elements) return;
      setError(errorText(error));
      if (!state.dashboard) {
        if (elements.updated) elements.updated.textContent = "Verbindungsfehler"; // l10n-ignore: German-only migration dashboard
        if (elements.feed) {
          elements.feed.innerHTML = emptyState("!", "Migrations-Dashboard konnte nicht geladen werden", errorText(error));
        }
      }
    } finally {
      loading = null;
    }
  })();
  return loading;
}

function setButtonBusy(button, busy, busyLabel) {
  if (!button) return;
  if (busy) {
    if (button.dataset.idleLabel === undefined) button.dataset.idleLabel = button.textContent;
    button.disabled = true;
    button.textContent = busyLabel;
  } else {
    button.disabled = false;
    if (button.dataset.idleLabel !== undefined) {
      button.textContent = button.dataset.idleLabel;
      delete button.dataset.idleLabel;
    }
  }
}

function readQuickNumber(input, label, { min, max, integer }) {
  const raw = input?.value?.trim() ?? "";
  let value = Number(raw);
  if (!raw || !Number.isFinite(value)) throw new Error(`${label} muss eine Zahl sein.`);
  if (value < min || (isNumber(max) && value > max)) {
    throw new Error(`${label} muss zwischen ${min} und ${max} liegen.`);
  }
  if (integer) value = Math.round(value);
  return value;
}

async function onQuickSubmit(event) {
  event.preventDefault();
  if (!elements || !state.dashboard) return;
  let patch;
  try {
    patch = {
      dev_holding_max_pct: readQuickNumber(elements.quickDev, "Dev-Anteil max.", { min: 0, max: 100 }),
      top10_holders_max_pct: readQuickNumber(elements.quickTop10, "Top-10-Halter max.", { min: 0, max: 100 }),
      min_liquidity_sol: readQuickNumber(elements.quickLiquidity, "Min. Liquidität", { min: 0 }),
    };
  } catch (error) {
    notify("error", "Filterwerte prüfen", error.message);
    return;
  }
  const button = elements.quickApply;
  setButtonBusy(button, true, "Speichere…");
  try {
    await apiRequest("/filters", { method: "POST", body: patch });
    state.quickDirty = false;
    await load();
    notify("success", "Filter aktualisiert", "Die neuen Schwellenwerte gelten für alle verfolgten Token.");
  } catch (error) {
    notify("error", "Filter konnten nicht aktualisiert werden", errorText(error));
  } finally {
    setButtonBusy(button, false);
  }
}

// ---------------------------------------------------------------------------
// Buy / detail actions
// ---------------------------------------------------------------------------

async function handleBuy(mint, button) {
  const record = findToken(mint);
  if (!record) {
    notify("error", "Token nicht verfügbar", "Der Token wird nicht mehr verfolgt. Aktualisiere das Dashboard und versuche es erneut.");
    return;
  }
  const metrics = record.metrics || {};
  if (state.modalMint) closeModal();
  try {
    await manualTrade({
      action: "buy",
      mint,
      symbol: metrics.symbol || mint.slice(0, 6),
      name: metrics.name || "Migrationskandidat",
      logo: metrics.image_url || "",
      context: { source: "migration_dashboard" },
      btn: button || null,
    });
  } catch (error) {
    notify("error", "Kauf fehlgeschlagen", errorText(error));
  }
}

function detailMetricList(token) {
  const metrics = token.metrics || {};
  const checks = new Map((token.evaluation?.checks || []).map((check) => [check.id, check]));
  const tone = (id) => {
    const status = checks.get(id)?.status;
    if (status === "fail") return "is-bad";
    if (status === "pending") return "is-warn";
    return "";
  };
  return [
    { label: "Kurvenfortschritt", value: progressText(token), tone: tone("curve_progress") }, // l10n-ignore: German-only migration dashboard
    { label: "Dev-Anteil", value: formatPct(metrics.dev_holding_pct), tone: tone("dev_holding") }, // l10n-ignore: German-only migration dashboard
    { label: "Top-10-Halter", value: formatPct(metrics.top10_holders_pct), tone: tone("top10_holders") }, // l10n-ignore: German-only migration dashboard
    { label: "Top-1-Halter", value: formatPct(metrics.top1_holder_pct), tone: tone("top1_holder") }, // l10n-ignore: German-only migration dashboard
    { label: "Bundled/Insider", value: formatPct(metrics.bundled_insider_pct), tone: tone("bundled_insider") }, // l10n-ignore: German-only migration dashboard
    { label: "Sniper-Bestand", value: formatPct(metrics.sniper_holding_pct), tone: tone("sniper_holding") }, // l10n-ignore: German-only migration dashboard
    { label: "Eindeutige Halter", value: formatCount(metrics.unique_holders), tone: tone("unique_holders") }, // l10n-ignore: German-only migration dashboard
    { label: "Liquidität", value: formatSol(metrics.liquidity_sol), tone: tone("liquidity_after_migration") }, // l10n-ignore: German-only migration dashboard
    { label: "LP gesperrt", value: formatPct(metrics.lp_locked_pct, 1), tone: tone("lp_status") }, // l10n-ignore: German-only migration dashboard
    { label: "Mint-Authority", value: authorityText(metrics.mint_authority_revoked), tone: tone("mint_authority") }, // l10n-ignore: German-only migration dashboard
    { label: "Freeze-Authority", value: authorityText(metrics.freeze_authority_revoked), tone: tone("freeze_authority") }, // l10n-ignore: German-only migration dashboard
    { label: "Token-Alter", value: isNumber(metrics.created_at) ? formatAge(metrics.created_at) : "—", tone: tone("token_age") }, // l10n-ignore: German-only migration dashboard
    { label: "X-Links (Twitter)", value: isNumber(metrics.social_count) ? formatCount(metrics.social_count) : "—", tone: tone("socials") }, // l10n-ignore: German-only migration dashboard
    { label: "Preis", value: formatUsd(metrics.price_usd), tone: "" }, // l10n-ignore: German-only migration dashboard
    { label: "Marktkapitalisierung", value: formatUsd(metrics.market_cap_usd, true), tone: "" }, // l10n-ignore: German-only migration dashboard
    { label: "Dev-Verlaufsproben", value: Array.isArray(token.dev_history) ? formatCount(token.dev_history.length) : "0", tone: "" }, // l10n-ignore: German-only migration dashboard
  ];
}

function renderCheckRows(checks, group) {
  const groupChecks = checks.filter((check) => check.group === group);
  if (!groupChecks.length) return "";
  return `<div class="mg-check-group">
    <div class="mg-check-group-title">${group === "quality" ? "Qualitätsfilter" : "Pflichtfilter"}</div>
    ${groupChecks
      .map((check) => {
        const status = checkClass(check.status);
        const detail = check.detail ? `<div class="mg-check-detail">${esc(check.detail)}</div>` : "";
        return `<div class="mg-check is-${status}">
          <span class="mg-check-icon" aria-hidden="true">${checkIcon(status)}</span>
          <div class="mg-check-copy">
            <div class="mg-check-label">
              <span>${esc(check.label || check.id)}</span>
              <span class="mg-check-values"><strong>${esc(check.value_text || "—")}</strong><span>${esc(check.limit_text || "")}</span></span>
            </div>
            ${detail}
          </div>
          <span class="mg-check-status">${esc(checkLabel(status))}</span>
        </div>`;
      })
      .join("")}
  </div>`;
}

function overrideFormHtml(detail) {
  const thresholds = detail.effective_thresholds || {};
  const token = detail.token || {};
  const ttl = state.dashboard?.runtime?.override_ttl_minutes;
  const fields = OVERRIDE_FIELDS.map((field) => {
    const value = thresholds[field.name];
    const max = field.kind === "pct" ? 100 : undefined;
    const min = field.kind === "positive" ? 0.01 : field.kind === "count" ? 1 : 0;
    const step = field.kind === "count" ? 1 : field.kind === "pct" ? 0.1 : 1;
    return `<label class="mg-field">
      <span>${esc(field.label)}${field.unit ? ` (${esc(field.unit)})` : ""}</span>
      <input type="number" name="${esc(field.name)}" value="${isNumber(value) ? esc(String(value)) : ""}" min="${min}"${isNumber(max) ? ` max="${max}"` : ""} step="${step}" data-integer="${field.kind === "count" ? "1" : "0"}" aria-label="${esc(field.label)}">
    </label>`;
  }).join("");
  return `<section class="mg-section" translate="no">
    <div class="mg-section-title">Temporäre Filteranpassung <span>${token.override_active ? "für diesen Token aktiv" : "gilt nur für diesen Token"}</span></div>
    <form id="mg-override-form" class="mg-form mg-override-form" data-mint="${esc(token.mint || "")}">
      ${fields}
      <div class="mg-override-actions">
        <button class="mg-btn mg-btn-primary mg-btn-sm" type="submit">Anpassung speichern</button>
        ${token.override_active ? `<button class="mg-btn mg-btn-danger mg-btn-sm" type="button" data-mg-action="clear-override" data-mint="${esc(token.mint || "")}" translate="no">Anpassung zurücksetzen</button>` : ""}
        <span class="mg-chip">${isNumber(ttl) ? `läuft nach ${esc(formatCount(ttl))} Min. ab` : "temporär"}</span>
      </div>
    </form>
  </section>`;
}

function renderModal(detail) {
  if (!elements?.modalBody) return;
  const token = detail.token || {};
  const metrics = token.metrics || {};
  const checks = Array.isArray(token.evaluation?.checks) ? token.evaluation.checks : [];
  const symbol = metrics.symbol || `${String(token.mint || "").slice(0, 6)}…`;
  const name = metrics.name || "Unbekannter Token";
  const history = detail.history || null;
  const historyChecks = Array.isArray(history?.checks) ? history.checks : [];
  const historyHorizonRows = history ? renderHorizonRows(history) : "";
  const passed = token.evaluation?.passed === true;
  const awaiting = token.evaluation?.awaiting === true;
  // The overall evaluation state is shown next to the lifecycle badge: a token
  // with pending checks must not be displayed as "Bestanden" in the detail view.
  const resultLabel = awaiting ? "Prüfung ausstehend" : passed ? "Bestanden" : "Abgelehnt"; // l10n-ignore: German-only migration dashboard
  const resultClass = awaiting ? "is-warn" : passed ? "is-pass" : "is-fail";
  const pendingChecks = checks.filter((check) => check.status === "pending").length;
  const historyResult = history?.awaiting_filters === true
    ? "Prüfung ausstehend" // l10n-ignore: German-only migration dashboard
    : history?.passed_filters === true
      ? "bestanden" // l10n-ignore: German-only migration dashboard
      : "abgelehnt"; // l10n-ignore: German-only migration dashboard
  const historyPerformance = history && isNumber(history.entry_price_usd) && isNumber(history.last_price_usd) && history.entry_price_usd > 0
    ? ((history.last_price_usd / history.entry_price_usd) - 1) * 100
    : null;
  const socials = socialsHtml(metrics.socials);
  const coverageNotes = Array.isArray(metrics.coverage_notes) ? metrics.coverage_notes.filter(Boolean) : [];
  const devSamples = [...(Array.isArray(token.dev_history) ? token.dev_history : [])]
    .sort((a, b) => b.ts - a.ts)
    .slice(0, 10);
  const provenance = [
    ["Halter", metrics.holders_source],
    ["Dev-Anteil", metrics.dev_source],
    ["Bundled/Insider", metrics.bundled_insider_source],
    ["Sniper", metrics.sniper_source],
    ["Kurve", metrics.curve_source],
    ["Liquidität", metrics.liquidity_source],
  ].filter(([, value]) => value);
  const addresses = [
    ["Ersteller", metrics.creator],
    ["Kurve", metrics.curve_address],
    ["Pool", metrics.pool_address],
  ].filter(([, value]) => value);

  const detailCards = detailMetricList(token)
    .map((item) => detailMetric(item.label, item.value, item.tone))
    .join("");

  // l10n-ignore: German-only migration dashboard detail view
  elements.modalBody.innerHTML = `
    <div class="mg-detail-head">
      ${avatarHtml(metrics.image_url, symbol)}
      <div class="mg-detail-head-copy">
        <div class="mg-detail-title-row">
          ${statusBadge(token.status)}
          <span class="mg-pill ${resultClass}" translate="no">${esc(resultLabel)}</span>
          ${token.override_active ? `<span class="mg-chip" translate="no">Temporäre Anpassung aktiv</span>` : ""}
          ${isHeuristic(metrics) ? `<span class="mg-chip is-heuristic" translate="no">Lokale Heuristik-Metriken</span>` : ""}
        </div>
        <h2 class="mg-detail-title" id="mg-modal-title">${esc(symbol)}</h2>
        <p class="mg-detail-name">${esc(name)}</p>
        <div class="mg-detail-mint">${esc(token.mint || "")}</div>
        <div class="mg-token-meta">
          ${isNumber(metrics.created_at) ? `<span translate="no">Alter ${esc(formatAge(metrics.created_at))}</span>` : ""}
          ${isNumber(token.migrated_at) ? `<span translate="no">Migriert ${esc(formatAgo(token.migrated_at))}</span>` : ""}
          ${history ? `<span translate="no">Einstieg ${esc(formatUsd(history.entry_price_usd))}</span>` : ""}
          ${socials}
        </div>
      </div>
    </div>

    <div class="mg-detail-actions">
      <button class="mg-btn mg-btn-buy mg-btn-sm" type="button" data-mg-action="buy" data-mint="${esc(token.mint || "")}">Kaufen / Aufstocken</button>
      <a class="mg-btn mg-btn-ghost mg-btn-sm" href="https://dexscreener.com/solana/${encodeURIComponent(token.mint || "")}" target="_blank" rel="noopener noreferrer">Auf DexScreener öffnen ↗</a>
      ${token.override_active ? `<button class="mg-btn mg-btn-danger mg-btn-sm" type="button" data-mg-action="clear-override" data-mint="${esc(token.mint || "")}" translate="no">Temporäre Anpassung zurücksetzen</button>` : ""}
    </div>

    <div class="mg-detail-grid">${detailCards}</div>

    <section class="mg-section">
      <div class="mg-section-title">Filterprüfungen <span>${checks.length ? `${esc(formatCount(checks.filter((check) => check.status === "pass").length))} bestanden${pendingChecks ? ` · ${esc(formatCount(pendingChecks))} offen` : ""}` : ""}</span></div>
      ${renderCheckRows(checks, "mandatory")}
      ${renderCheckRows(checks, "quality")}
      ${!checks.length ? emptyState("⚙", "Keine Prüfungen erfasst", "Der Token wurde noch nicht bewertet.") : ""}
    </section>

    ${overrideFormHtml(detail)}

    ${
      history
        ? `<section class="mg-section" translate="no">
            <div class="mg-section-title">Migrationsdatensatz</div>
            <div class="mg-addresses">
              <div class="mg-address-row"><span>Migriert</span><code>${esc(formatDateTime(history.migrated_at))}</code></div>
              <div class="mg-address-row"><span>Filterergebnis</span><code>${esc(historyResult)}</code></div>
              <div class="mg-address-row"><span>Einstiegs-/letzter Preis</span><code>${esc(formatUsd(history.entry_price_usd))} → ${esc(formatUsd(history.last_price_usd))}</code></div>
              <div class="mg-address-row"><span>Entwicklung seit Einstieg</span><code class="${toneForPercent(historyPerformance)}">${esc(formatSignedPercent(historyPerformance))}</code></div>
              ${historyHorizonRows}
            </div>
          </section>`
        : ""
    }

    ${
      historyChecks.length
        ? `<section class="mg-section" translate="no">
            <div class="mg-section-title">Gespeicherte Filterprüfungen <span>Zuletzt gespeicherter Bewertungsstand</span></div>
            ${renderCheckRows(historyChecks, "mandatory")}
            ${renderCheckRows(historyChecks, "quality")}
          </section>`
        : ""
    }

    ${
      devSamples.length
        ? `<section class="mg-section" translate="no">
            <div class="mg-section-title">Dev-Bestandshistorie <span>letzte Beobachtungen für die Dev-Verkaufsprüfung</span></div>
            <div class="mg-dev-history">${devSamples
              .map((sample) => `<span class="mg-dev-sample"><strong>${esc(formatPct(sample.pct))}</strong> ${esc(formatTime(sample.ts))}</span>`)
              .join("")}</div>
          </section>`
        : ""
    }

    ${
      coverageNotes.length
        ? `<section class="mg-section" translate="no">
            <div class="mg-section-title">Abdeckungshinweise</div>
            <ul class="mg-note-list">${coverageNotes.map((note) => `<li>${esc(note)}</li>`).join("")}</ul>
          </section>`
        : ""
    }

    ${
      provenance.length || addresses.length
        ? `<section class="mg-section" translate="no">
            <div class="mg-section-title">Datenherkunft <span>Metrikquelle / On-Chain-Adressen</span></div>
            <div class="mg-addresses">
              ${provenance.map(([label, value]) => `<div class="mg-address-row"><span>${esc(label)}</span><code>${esc(sourceName(value))}</code></div>`).join("")}
              ${addresses.map(([label, value]) => `<div class="mg-address-row"><span>${esc(label)}</span><code title="${esc(value)}">${esc(shortAddress(value))}</code></div>`).join("")}
            </div>
          </section>`
        : ""
    }`;
}

/**
 * History detail dialog. Unlike the token dialog, this is backed exclusively
 * by the persisted snapshot in `dashboard.history`; it also works after the
 * live token record has been pruned. That is why the stored per-check result
 * is essential when reviewing why a migration was rejected later.
 */
function openHistoryDetails(entry) {
  if (!entry || !elements?.modalBody) return;
  state.modalTrigger = document.activeElement;
  state.modalMint = null;
  state.modalDetail = null;
  openModal();
  const result = historyResult(entry);
  const checks = Array.isArray(entry.checks) ? entry.checks : [];
  const passedChecks = checks.filter((check) => check.status === "pass").length;
  const pendingChecks = checks.filter((check) => check.status === "pending").length;
  const symbol = entry.symbol || `${String(entry.mint || "").slice(0, 6)}…`;
  const name = entry.name || "";
  const migrationPerformance =
    isNumber(entry.entry_price_usd) && isNumber(entry.last_price_usd) && entry.entry_price_usd > 0
      ? ((entry.last_price_usd / entry.entry_price_usd) - 1) * 100
      : null;
  const checkMarkup = checks.length
    ? `${renderCheckRows(checks, "mandatory")}${renderCheckRows(checks, "quality")}`
    : emptyState("⚙", "Keine Prüfungen gespeichert", "Für diesen Eintrag wurden keine Filterprüfungen gespeichert.");

  // l10n-ignore: German-only migration dashboard history detail
  elements.modalBody.innerHTML = `
    <div class="mg-detail-head">
      <div class="mg-detail-head-copy">
        <div class="mg-detail-title-row">
          <span class="mg-pill ${result.pillClass}">${esc(result.label)}</span>
          <span class="mg-chip">${esc(formatDateTime(entry.migrated_at))}</span>
        </div>
        <h2 class="mg-detail-title" id="mg-modal-title">${esc(symbol)}</h2>
        ${name ? `<p class="mg-detail-name">${esc(name)}</p>` : ""}
        <div class="mg-detail-mint">${esc(entry.mint || "")}</div>
      </div>
    </div>
    <div class="mg-detail-actions">
      <a class="mg-btn mg-btn-ghost mg-btn-sm" href="https://dexscreener.com/solana/${encodeURIComponent(entry.mint || "")}" target="_blank" rel="noopener noreferrer">Auf DexScreener öffnen ↗</a>
    </div>
    <section class="mg-section">
      <div class="mg-section-title">Migrationspreise <span>Einstieg und feste Horizonte</span></div>
      <div class="mg-addresses">
        <div class="mg-address-row"><span>Einstiegspreis</span><code>${esc(formatUsd(entry.entry_price_usd))}</code></div>
        <div class="mg-address-row"><span>Letzter Preis</span><code>${esc(formatUsd(entry.last_price_usd))}</code></div>
        <div class="mg-address-row"><span>Entwicklung seit Einstieg</span><code class="${toneForPercent(migrationPerformance)}">${esc(formatSignedPercent(migrationPerformance))}</code></div>
        ${renderHorizonRows(entry)}
      </div>
    </section>
    <section class="mg-section">
      <div class="mg-section-title">Gespeicherte Filterprüfungen <span>${
        checks.length
          ? `${esc(formatCount(checks.length))} gespeichert · ${esc(formatCount(passedChecks))} bestanden${pendingChecks ? ` · ${esc(formatCount(pendingChecks))} offen` : ""}`
          : ""
      }</span></div>
      ${checkMarkup}
    </section>`;
  const closeButton = elements.modal?.querySelector(".mg-close");
  if (closeButton) closeButton.focus();
}

function handleHistoryAction(button) {
  const mint = button?.dataset?.mint || "";
  const migratedAt = Number(button?.dataset?.migrated);
  const entry = (state.dashboard?.history || []).find(
    (item) => item.mint === mint && Number(item.migrated_at) === migratedAt
  );
  if (!entry) {
    notify("error", "Migration nicht gefunden", "Der Historieneintrag ist nicht mehr verfügbar.");
    return;
  }
  openHistoryDetails(entry);
}

function openModal() {
  if (!elements?.modal) return;
  elements.modal.hidden = false;
  document.body.classList.add("mg-modal-open");
}

function closeModal() {
  if (!elements?.modal) return;
  elements.modal.hidden = true;
  document.body.classList.remove("mg-modal-open");
  state.modalMint = null;
  state.modalDetail = null;
  if (elements.modalBody) elements.modalBody.innerHTML = "";
  const trigger = state.modalTrigger;
  state.modalTrigger = null;
  if (trigger && document.contains(trigger) && typeof trigger.focus === "function") {
    trigger.focus();
  }
}

async function openDetails(mint, focusAdjust = false) {
  if (!mint || !elements) return;
  state.modalTrigger = document.activeElement;
  state.modalMint = mint;
  state.modalDetail = null;
  openModal();
  if (elements.modalBody) {
    elements.modalBody.innerHTML = `<div class="mg-modal-loading" translate="no">Token-Details werden geladen…</div>`;
  }
  const closeButton = elements.modal?.querySelector(".mg-close");
  if (closeButton) closeButton.focus();
  try {
    const detail = await apiRequest(`/token/${encodeURIComponent(mint)}`);
    if (state.modalMint !== mint) return;
    state.modalDetail = detail;
    renderModal(detail);
    if (focusAdjust) {
      elements.modalBody?.querySelector('#mg-override-form input[name="dev_holding_max_pct"]')?.focus();
    }
  } catch (error) {
    if (state.modalMint !== mint) return;
    if (elements.modalBody) {
      elements.modalBody.innerHTML = `<div class="mg-modal-error" translate="no">${esc(errorText(error))}<br><br><button class="mg-btn mg-btn-sm" type="button" data-mg-close="1">Schließen</button></div>`;
    }
    notify("error", "Token konnte nicht geladen werden", errorText(error));
  }
}

function readOverridePatch(form) {
  const patch = {};
  for (const field of OVERRIDE_FIELDS) {
    const input = form.querySelector(`[name="${field.name}"]`);
    if (!input) continue;
    const raw = input.value.trim();
    if (!raw) continue; // an empty field leaves that threshold unchanged
    let value = Number(raw);
    if (!Number.isFinite(value) || value < 0) {
      input.focus();
      throw new Error(`${field.label} muss eine nichtnegative Zahl sein.`);
    }
    if (field.kind === "pct" && value > 100) {
      input.focus();
      throw new Error(`${field.label} darf höchstens 100 sein.`);
    }
    if (field.kind === "positive" && value <= 0) {
      input.focus();
      throw new Error(`${field.label} muss größer als 0 sein.`);
    }
    if (field.kind === "count") {
      value = Math.round(value);
      if (value < 1) {
        input.focus();
        throw new Error(`${field.label} muss mindestens 1 sein.`);
      }
    }
    patch[field.name] = value;
  }
  if (!Object.keys(patch).length) throw new Error("Mindestens einen Schwellenwert eingeben.");
  return patch;
}

async function onOverrideSubmit(form) {
  const mint = form.dataset.mint;
  if (!mint) return;
  let patch;
  try {
    patch = readOverridePatch(form);
  } catch (error) {
    notify("error", "Anpassungswerte prüfen", error.message);
    return;
  }
  const button = form.querySelector('button[type="submit"]');
  setButtonBusy(button, true, "Speichere…");
  try {
    const detail = await apiRequest(`/token/${encodeURIComponent(mint)}/override`, { method: "POST", body: patch });
    if (state.modalMint === mint) {
      state.modalDetail = detail;
      renderModal(detail);
    }
    await load();
    notify("success", "Temporäre Anpassung gespeichert", "Sie gilt nur für diesen Token und läuft automatisch ab.");
  } catch (error) {
    notify("error", "Anpassung konnte nicht gespeichert werden", errorText(error));
  } finally {
    setButtonBusy(button, false);
  }
}

async function onClearOverride(mint, button) {
  if (!mint) return;
  setButtonBusy(button, true, "Setze zurück…");
  try {
    const detail = await apiRequest(`/token/${encodeURIComponent(mint)}/override`, { method: "DELETE" });
    if (state.modalMint === mint) {
      state.modalDetail = detail;
      renderModal(detail);
    }
    await load();
    notify("success", "Anpassung zurückgesetzt", "Der Token wird wieder anhand der globalen Schwellenwerte bewertet.");
  } catch (error) {
    notify("error", "Anpassung konnte nicht zurückgesetzt werden", errorText(error));
  } finally {
    setButtonBusy(button, false);
  }
}

function handleAction(action, mint, button) {
  if (action === "buy") {
    void handleBuy(mint, state.modalMint ? null : button);
  } else if (action === "details") {
    void openDetails(mint, false);
  } else if (action === "adjust") {
    void openDetails(mint, true);
  } else if (action === "clear-override") {
    void onClearOverride(mint, button);
  } else if (action === "history") {
    handleHistoryAction(button);
  }
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

function bindPage() {
  if (!elements?.page) return;
  on(elements.refresh, "click", () => void load());
  on(elements.tabs, "click", (event) => {
    const tab = event.target.closest?.("[data-mg-status]");
    if (!tab) return;
    state.statusFilter = tab.dataset.mgStatus || "all";
    if (state.dashboard) {
      renderTabs(state.dashboard);
      renderFeed(state.dashboard);
    }
  });
  on(elements.feed, "click", (event) => {
    const button = event.target.closest?.("[data-mg-action]");
    if (button) handleAction(button.dataset.mgAction, button.dataset.mint, button);
  });
  on(elements.history, "click", (event) => {
    const button = event.target.closest?.("[data-mg-action]");
    if (button) handleAction(button.dataset.mgAction, button.dataset.mint, button);
  });
  on(elements.quickForm, "submit", onQuickSubmit);
  on(elements.quickDev, "input", () => { state.quickDirty = true; });
  on(elements.quickTop10, "input", () => { state.quickDirty = true; });
  on(elements.quickLiquidity, "input", () => { state.quickDirty = true; });
  on(elements.modal, "click", (event) => {
    if (event.target === elements.modal || event.target.closest?.("[data-mg-close]")) {
      closeModal();
      return;
    }
    const button = event.target.closest?.("[data-mg-action]");
    if (button) handleAction(button.dataset.mgAction, button.dataset.mint, button);
  });
  on(elements.modal, "submit", (event) => {
    if (event.target?.id !== "mg-override-form") return;
    event.preventDefault();
    void onOverrideSubmit(event.target);
  });
  on(document, "keydown", (event) => {
    if (event.key === "Escape" && elements?.modal && !elements.modal.hidden) closeModal();
  });
}

function createLifecycle() {
  return {
    init() {
      elements = {
        page: $("#migration-page"),
        updated: $("#migration-updated"),
        refresh: $("#migration-refresh"),
        error: $("#migration-error"),
        coverage: $("#migration-coverage"),
        kpis: $("#migration-kpis"),
        tabs: $("#migration-feed-tabs"),
        feed: $("#migration-feed"),
        passCount: $("#migration-pass-count"),
        awaitingCount: $("#migration-awaiting-count"),
        filterList: $("#migration-filter-list"),
        quickForm: $("#migration-quick-form"),
        quickDev: $("#mg-qa-dev"),
        quickTop10: $("#mg-qa-top10"),
        quickLiquidity: $("#mg-qa-liquidity"),
        quickApply: $("#mg-quick-apply"),
        stats: $("#migration-stats"),
        positions: $("#migration-positions"),
        sources: $("#migration-sources"),
        history: $("#migration-history"),
        modal: $("#migration-modal"),
        modalBody: $("#migration-modal-body"),
      };
      if (!elements.page) return;
      bindPage();
      void load();
    },

    activate(ctx) {
      poller = ctx.managePoller(
        new Poller(() => load(), {
          label: "Migration", // l10n-ignore: poller log name
          intervalMs: POLL_MS,
        })
      );
      poller.start({ silent: true });
      void load();
    },

    deactivate() {
      if (elements?.modal && !elements.modal.hidden) closeModal();
    },

    dispose() {
      poller?.stop({ silent: true });
      poller = null;
      if (elements?.modal && !elements.modal.hidden) closeModal();
      listeners.forEach((remove) => remove());
      listeners = [];
      elements = null;
      loading = null;
      document.body.classList.remove("mg-modal-open");
      state = {
        dashboard: null,
        statusFilter: "all",
        quickDirty: false,
        quickInitialized: false,
        modalMint: null,
        modalDetail: null,
        modalTrigger: null,
      };
    },
  };
}

registerPage("migration", createLifecycle());
