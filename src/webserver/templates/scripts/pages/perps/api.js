// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// Perps API client. Every failure carries the server's own explanation (`error.detail`)
// so the page can say why a request was refused instead of a generic "request failed".
import { errorMessageOf } from "../../core/request_manager.js";

const BASE = "/api/perps";

/** Attach the server's error detail to a request failure. */
export async function withDetail(error) {
  if (error?.detail) return error;
  // The localized operation message, followed by its technical cause when present.
  const detail = await errorMessageOf(error, null);
  const wrapped = error instanceof Error ? error : new Error(String(error));
  wrapped.detail = detail || wrapped.message || I18n.t("perps-request-failed");
  return wrapped;
}

/**
 * Request options shared by every perps write. A write is never replayed after a lost
 * connection: the server may have committed it before the response was lost, and a
 * replayed order or a replayed wallet key is never what the user asked for.
 */
const WRITE_OPTIONS = { priority: "high", skipDedup: true, retryOnConnectionError: false };

export function createApi(requestManager) {
  async function call(path, { method = "GET", body } = {}) {
    const write = method !== "GET";
    try {
      return await requestManager.fetch(`${BASE}${path}`, {
        method,
        ...(body !== undefined
          ? { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }
          : {}),
        ...(write ? WRITE_OPTIONS : { priority: "normal", skipDedup: false }),
      });
    } catch (error) {
      throw await withDetail(error);
    }
  }

  const id = (value) => encodeURIComponent(String(value));

  return {
    status: () => call("/status"),
    tasks: () => call("/tasks"),
    positions: () => call("/positions"),
    fills: () => call("/fills"),
    createTask: (task) => call("/tasks", { method: "POST", body: task }),
    updateTask: (taskId, patch) => call(`/tasks/${id(taskId)}`, { method: "PATCH", body: patch }),
    deleteTask: (taskId) => call(`/tasks/${id(taskId)}`, { method: "DELETE" }),
    // The confirmation phrase only goes out when the task is armed for live trading.
    setMode: (taskId, mode, confirmation) =>
      call(`/tasks/${id(taskId)}/mode`, {
        method: "POST",
        body: confirmation ? { mode, confirmation } : { mode },
      }),
    closePosition: (positionId) => call(`/positions/${id(positionId)}/close`, { method: "POST" }),
    storeWallet: (privateKey) =>
      call("/credentials", { method: "POST", body: { private_key: privateKey } }),
    removeWallet: () => call("/credentials", { method: "DELETE" }),
  };
}
