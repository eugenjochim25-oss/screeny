// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1
//
// Recorded API responses and view assertions for the perps dashboard page.
//
// The populated book holds three paper tasks (two copying, one paused), two open
// positions and four fills; the empty book holds none of each, so every table shows
// its own empty state.

export const endpoints = [
  {
    method: "GET",
    path: "/api/perps/status",
    fixture: "perps_status.json",
    empty: "perps_status.empty.json",
    rust: "src/webserver/routes/perps.rs::StatusResponse",
  },
  {
    method: "GET",
    path: "/api/perps/tasks",
    fixture: "perps_tasks.json",
    empty: "perps_tasks.empty.json",
    rust: "src/webserver/routes/perps.rs::TaskList",
  },
  {
    method: "GET",
    path: "/api/perps/positions",
    fixture: "perps_positions.json",
    empty: "perps_positions.empty.json",
    rust: "src/webserver/routes/perps.rs::PositionList",
  },
  {
    method: "GET",
    path: "/api/perps/fills",
    fixture: "perps_fills.json",
    empty: "perps_fills.empty.json",
    rust: "src/webserver/routes/perps.rs::FillList",
  },
  {
    method: "POST",
    path: "/api/perps/tasks",
    fixture: "perps_task_created.json",
    rust: "src/webserver/routes/perps.rs::TaskResponse",
    record: null,
  },
  {
    method: "PATCH",
    path: "/api/perps/tasks/{id}",
    fixture: "perps_task_updated.json",
    rust: "src/webserver/routes/perps.rs::TaskResponse",
    record: null,
  },
  {
    method: "DELETE",
    path: "/api/perps/tasks/{id}",
    fixture: "perps_task_deleted.json",
    rust: "src/webserver/routes/perps.rs::deleted",
    record: null,
  },
  {
    method: "POST",
    path: "/api/perps/tasks/{id}/mode",
    fixture: "perps_mode.json",
    rust: "src/webserver/routes/perps.rs::TaskResponse",
    record: null,
  },
  {
    method: "POST",
    path: "/api/perps/positions/{id}/close",
    fixture: "perps_close.json",
    rust: "src/webserver/routes/perps.rs::closed",
    record: null,
  },
  {
    method: "POST",
    path: "/api/perps/credentials",
    fixture: "perps_credentials_stored.json",
    rust: "src/webserver/routes/perps.rs::stored",
    record: null,
  },
  {
    method: "DELETE",
    path: "/api/perps/credentials",
    fixture: "perps_credentials_removed.json",
    rust: "src/webserver/routes/perps.rs::removed",
    record: null,
  },
];

export const views = [
  {
    name: "page",
    populated: [
      { selector: "#perps-tasks tbody tr", min: 3 },
      { selector: "#perps-positions tbody tr", min: 2 },
      { selector: "#perps-fills tbody tr", min: 4 },
    ],
    empty: [
      { selector: "#perps-tasks .state-view", text: "No copy tasks yet" },
      { selector: "#perps-positions .state-view", text: "No open positions" },
      { selector: "#perps-fills .state-view", text: "No fills yet" },
    ],
    dialogs: [
      { trigger: "#perps-add", dialog: "#perps-editor", close: "#perps-editor .modal-close" },
      { trigger: "#perps-wallet-open", dialog: "#perps-wallet", close: "#perps-wallet .modal-close" },
      {
        trigger: "#perps-tasks [data-task-action='mode']",
        dialog: "#perps-mode",
        close: "#perps-mode .modal-close",
      },
    ],
  },
];
