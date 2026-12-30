# Migration Screener (Pump.fun → PumpSwap)

This checkout is a **migration-only build** of ScreenerBot. The bot now watches the end of the
Pump.fun bonding curve and the PumpSwap migration, instead of hunting new pairs or sniping early
launches.

- The legacy discovery/filter pipeline is **disabled**. `FilteringService` keeps its service name and
  dependencies so manual trading still initialises, but it no longer evaluates tokens.
- Automatic legacy entry strategies are **disabled**. Trader initialisation, manual trading and the
  position **exit monitor** remain available.
- The old **Filtering** page is still reachable and shows a banner pointing to the new dashboard.
- Copy trading and perps remain part of the application, but they are separate features and are not
  used by the migration strategy.
- The new page is **Migration Dashboard** at `/migration`.

The build reuses the existing Axum server, service manager, manual-trade dialog, token/position
infrastructure and dashboard shell. Migration code lives in its own module so the strategy, data
sources and UI stay separated.

## Quick start

1. Build and start ScreenerBot as usual (see the main README, for example
   `cargo build --release` and `target/release/screenerbot`). The migration service runs when the
   application is in **Explore** or **Full** mode, like the other scanner services.
2. Open the dashboard (headless default: `http://127.0.0.1:8080`) and select **Migration** in the
   navigation. You can also open `/migration` directly.
3. On first start the backend creates `<data-dir>/migration.toml` with the default thresholds. Use
   the quick-adjust fields on the dashboard or edit that file while the bot is stopped. A restart
   reloads the file.
4. For **Almost graduating** coverage, configure a Dexploit API key (see
   [Discovery coverage](#discovery-coverage)). Without it, the keyless PumpPortal stream still
   reports **Just migrated** tokens, but no near-graduation candidates are discovered.

Data files live in the platform data directory, for example `data/migration.toml` and
`data/migration_history.json`. `SCREENERBOT_DATA_DIR` can point the process at a different data
directory for testing or a second instance.

## Discovery coverage

| Source | Purpose | Key required |
| --- | --- | --- |
| PumpPortal WebSocket | Keyless `subscribeMigration` stream (events put a token into **Migrating** until confirmation) and `subscribeNewToken` stream (lightweight early creator/dev tracking before the curve reaches 85 %) | No |
| Dexploit | `graduating`/`graduated` rooms for **Almost graduating** and confirmed migrations; per-token intel for actor metrics | Yes |
| DexScreener | Pair creation times (token launch and PumpSwap migration), socials, price, USD liquidity, market cap | No |
| Rugcheck | Supply, authorities, holder concentration, insider networks and creator balance | No |
| PumpSwap pool (RPC) | Direct on-chain quote reserves and LP burn of the verified PumpSwap pool; the only source for the post-migration liquidity and LP checks | Own RPC access (default) |
| On-chain RPC | `real_sol_reserves` of the Pump.fun bonding curve (curve progress / completion), creator balances for early dev history, token-account history for the local sniper/bundle heuristic | Own RPC access (default) |

### Dexploit API key

Dexploit supplies the **Almost graduating** discovery stream. Add the key to `migration.toml` and
restart the bot:

```toml
[discovery]
dexploit_api_key = "your-dexploit-api-key"
```

The key is only read from the local file and is not exposed by the dashboard API. Dexploit is also
used for graduated/curated token rows and exact actor aggregates (dev %, holder count, top-10 share,
bundled/insider and sniper holdings). Without a key the service marks Dexploit as disabled in the
**Discovery sources** panel and shows a coverage warning: near-graduation coverage is then
incomplete by design. PumpPortal is unaffected.

The local sniper/bundle heuristic is enabled by default (`enable_local_heuristics`). It examines the
oldest acquisition signature of top RPC-visible holder token accounts and labels its output as a
heuristic. It is an approximation and can differ from Dexploit's actor tags; the dashboard reports
the metric source per token.

### Early dev tracking (before 85 % curve progress)

The PumpPortal `subscribeNewToken` stream starts a lightweight in-memory watch for every new launch,
with the creator as reported by `traderPublicKey`. The regular tick samples the creator's token
balance (creator ATA / mint supply) via RPC about once per minute (up to 16 due watches per tick,
concurrency 8, hard cap of 500 watches). Samples are retained for
`dev_history_retention_minutes` (default 60 minutes). When the token first becomes a real candidate
through Dexploit or PumpPortal, the retained early samples are moved into its `dev_history`; if no
provider supplied a dev holding yet, the latest early sample fills `dev_holding_pct` (source
`pump_creator_rpc`). Watches are dropped after 24 hours or when the token is tracked.

This is what lets the 15-minute pre-graduation dev-sell check see real observations instead of
starting only at the 85 % discovery threshold. It is **not** a historical backfill: if the bot was
not running at launch, no samples exist for that time and the check remains `pending` until enough
observations have accumulated.

### Direct PumpSwap pool measurement

After migration, `liquidity_sol` and `lp_locked_pct` are read directly from the PumpSwap pool and are
never taken from Rugcheck. The source verifies the pool account owner, the base mint and a WSOL quote
mint before accepting a reading:

- effective SOL liquidity = quote-vault SPL balance + `virtual_quote_reserves / 1e9`;
- LP burn share = `(pool.lp_supply - current LP mint supply) / pool.lp_supply * 100`;
- a missing/invalid pool, wrong owner/mint/quote, RPC error or non-positive liquidity leaves the
  corresponding metric empty, so the filters stay **pending**. An older confirmed value is cleared
  instead of being kept alive.

The numbers are exposed with the source labels `pumpswap_rpc` and `pump_creator_rpc`.

### Curve progress

Curve progress is **not** taken from the Pump.fun API's virtual reserves (which are inflated for
mayhem tokens). The bot reads the on-chain bonding-curve account with `getMultipleAccounts` and
calculates `real_sol_reserves / pumpfun_graduation_sol * 100`. The default graduation threshold is
85 SOL. A completed curve is reported as 100%, even though its reserve fields are zeroed after
migration.

## Filter system

All checks are implemented in the pure engine in `src/migration/filters.rs` and are driven by the
thresholds in `migration.toml`. A check can be `pass`, `fail` or `pending`. A token is **passed**
only when every check is `pass`; if no check fails but at least one is `pending`, it is **awaiting**
(`Prüfung ausstehend`) and is not counted as passed. Any `fail` rejects the token, even if other
checks are still pending. **Missing measurements are treated as `pending`, never as failures.** A
pending check can therefore mean "not applicable yet" (LP/liquidity before migration) or "data gap"
(a metric could not be read yet). The dashboard's dedicated "Prüfung ausstehend" tab shows how many
checks are open, and the token detail lists each one with its reason.

### Mandatory checks

| Check | Default | Behaviour |
| --- | --- | --- |
| Curve progress | 85%–100% | Status must be **Almost graduating**, **Migrating** or **Just migrated**; for a live curve the measured progress must be at/above the threshold |
| Dev holding | ≤ 3% | Creator holding as % of supply (Dexploit `creator_held_pct` or Rugcheck `creatorBalance / supply`) |
| Top 10 holders | ≤ 28% | Curve and pool vaults excluded; Dexploit top-10 share where its status is `ready`, otherwise computed from Rugcheck holders |
| Top 1 holder (excl. curve/pool) | ≤ 10% | Computed from Rugcheck holders with AMM/curve/pool accounts removed |
| Bundled / insider holding | ≤ 15% | Dexploit actor aggregates when available; otherwise Rugcheck insider networks plus the local bundle heuristic |
| Sniper holding | ≤ 15% | Dexploit sniper actor share when available; otherwise the local early-acquisition heuristic |
| Unique holders | ≥ 80 | Dexploit distinct-holder census when complete; otherwise Rugcheck holder count minus excluded vault accounts |
| Liquidity after migration | ≥ 45 SOL | Applied once the migration is confirmed (`Just migrated`); pre-migration it is `pending`. Confirmed directly from the PumpSwap pool (WSOL quote vault + virtual quote reserves), not from an aggregator report |
| Token age | ≤ 8 h | Launch/creation time, not first-discovery time |
| Mint authority | revoked | Both authorities must be revoked |
| Freeze authority | revoked | Both authorities must be revoked |
| LP status | locked/burned | Applied once migrated (`Just migrated`); the burned LP share must be at least `lp_lock_min_pct` (default 95%, PumpSwap migration normally burns 100%). Computed from the pool's `lp_supply` and the current LP mint supply. Before migration this is `pending` |

### Quality checks

| Check | Default | Behaviour |
| --- | --- | --- |
| At least one X link | 1 | Counts **X (Twitter) links only**. Telegram, Discord, websites and other social links are shown in the token detail but do not satisfy the check |
| No instant graduation | migration < 60 s after launch is rejected | Applied after confirmation; missing launch or migration time is `pending` (data gap), not a failure |
| Dev did not sell heavily in the 15 min before graduation | max 2.0 percentage-point drop | Uses observed dev-holding samples in the window ending at migration, ideally from the PumpPortal early-creation watch. With fewer than two samples the check is `pending` (data gap, shown, not failed) |

Notes:

- Before migration, the LP and post-migration liquidity checks are reported as `pending` and do not
  reject a near-graduation token. They keep the token in **awaiting** status until the token is
  `Just migrated` (confirmed PumpSwap pair) and those checks can pass.
- Dev-sell tracking normally starts when the PumpPortal create stream reports a new launch. A token
  that is only discovered after its migration, or while the bot was offline, can still have no
  pre-graduation dev history; that data gap is reported as `pending` and does not reject the token,
  but it does keep the token awaiting. There is no strict mode that turns missing history into a
  failure.
- **All missing data is a data gap, not an error.** Missing authority data, holder counts, dev
  holdings, bundle/sniper shares, social counts, launch/migration timestamps or any other metric
  produce `pending` checks. A token with open checks is listed separately under `Prüfung ausstehend`
  and is never counted in the passed feed; it moves to the passed feed only after its remaining
  checks have been read and passed. Only a value that was actually read and exceeds/falls below a
  threshold fails a check. A failed check rejects the token even if other checks are still pending.
- Bundler/sniper numbers from the local fallback are estimates based on RPC-visible top holders. The
  token detail and the feed mark heuristic values, and the coverage panel lists the data source
  limits.

## Configuration reference

`<data-dir>/migration.toml` is generated with the defaults below. Restart after editing it by hand.

```toml
[discovery]
pump_portal_enabled = true
dexploit_api_key = ""
enable_local_heuristics = true
pumpfun_graduation_sol = 85.0
heuristic_top_holders = 10

[thresholds]
# Mandatory checks
curve_progress_min_pct = 85.0
dev_holding_max_pct = 3.0
top10_holders_max_pct = 28.0
top1_holder_max_pct = 10.0
bundled_insider_max_pct = 15.0
sniper_holding_max_pct = 15.0
unique_holders_min = 80
min_liquidity_sol = 45.0
token_age_max_hours = 8.0
lp_lock_min_pct = 95.0
# Quality checks (min_socials counts X/Twitter links only)
min_socials = 1
instant_graduation_min_secs = 60
dev_sell_window_minutes = 15
dev_sell_max_drop_pct = 2.0

[runtime]
refresh_interval_secs = 10
enrichment_interval_secs = 45
just_migrated_window_minutes = 60
retention_hours = 24
# First-pass enrichment batch per tick. 16 clears the Dexploit seed
# backlog much faster than the old value of 4.
max_enrich_per_cycle = 16
# Tokens enriched concurrently. Bounded to stay friendly to free APIs.
enrich_concurrency = 4
request_timeout_secs = 12
intel_refresh_secs = 120
heuristic_refresh_secs = 900
override_ttl_minutes = 30
dev_history_retention_minutes = 60
max_tracked_tokens = 500
```

### Dashboard adjustment

- The **Quick adjust** form updates Dev holding, Top 10 holders and minimum post-migration liquidity
  globally. Saving calls `POST /api/migration/filters`, validates the patch, writes
  `migration.toml`, immediately re-evaluates all tracked tokens and keeps the change across restarts.
- The token detail view exposes all thresholds for a **temporary override**. The override is applied
  only to that token, stored in memory for `override_ttl_minutes` (default 30) and can be cleared
  from the same view. A temporary override never edits `migration.toml`.
- Runtime fields (polling, retention, enrichment rate) are file-only. Changes take effect after a
  restart.

## Dashboard

The `/migration` page is a German-language, self-contained dark dashboard that polls
`/api/migration/dashboard` every 5 seconds (paused when the tab is hidden by the shared Poller
lifecycle).

- **Live Migration Feed**: only tokens currently passing every filter, with status tabs for
  Almost graduating / Migrating / Just migrated, curve progress, dev %, top-10/top-1, bundled/insider,
  sniper, holders, SOL liquidity, LP lock, X links and age. Missing measurements are shown as pending
  and never reject a token. A token with no failed check but at least one pending check is shown in
  the separate **Prüfung ausstehend** tab (`awaiting_feed`) and excluded from the passed feed. A
  token remains in the active feed for `just_migrated_window_minutes` after confirmation.
- **Filter overview**: every active check with its threshold, passed/failed/pending counts and a
  quick-adjust form. Per-token overrides are counted at the top.
- **Stats**: filter-passing migrations and observed migrations for 1 h / 6 h / 24 h. Performance is
  shown separately for the fixed 1 h, 6 h and 24 h horizons as the **median return of passed
  migrations only**, together with the sample count and the number of passed migrations that have a
  confirmed entry and horizon price. Rejected and awaiting tokens never contribute to performance.
  The first confirmed price at or after each horizon is stored in history; old rows without a
  horizon price are not counted. There is no "latest price" performance number any more.
- **Positions**: only open positions whose mint is still tracked by the migration screener or is
  present in the persisted migration history are shown. The table includes the position's origin
  (auto/manual/copy/external) and management mode so migration-related positions can be
  distinguished from unrelated positions; the legacy unfiltered position list is not used here.
- **Discovery sources & coverage**: connection state of PumpPortal, Dexploit, DexScreener, Rugcheck
  and the on-chain RPC path, plus warnings for missing near-graduation coverage or heuristic metrics.
- **Recent migrations**: the persisted history (`migration_history.json`), including passed,
  awaiting (`Prüfung ausstehend`) and rejected filter states, the **complete persisted check snapshot**
  (Pass/Fail/Pending per check) and the fixed 1 h / 6 h / 24 h prices. The history detail button works
  from the stored record even after the live token record has been pruned.
- **Quick actions**: **Buy** opens the existing manual-trade dialog via `manualTrade`; **Details**
  opens the full check-by-check view with a per-token override form; the detail view links to
  DexScreener.

### HTTP API

All endpoints are mounted under `/api/migration` and return bare JSON on success. Errors use
`{"error":{"code":"...","message":"..."}}`.

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/dashboard` | Passed feed, awaiting feed, counts, filter stats, stats windows, positions, source status and thresholds |
| GET | `/token/{mint}` | Detail for a tracked token, including effective thresholds and matching history |
| POST | `/filters` | Apply a partial global threshold update; persists `migration.toml` |
| POST | `/token/{mint}/override` | Apply a temporary partial threshold override for one token |
| DELETE | `/token/{mint}/override` | Clear that temporary override |

## Legacy mode and safety

- `FilteringService::start()` no longer spawns the generic refresh/cleanup loops. Its name,
  dependencies and enabled state are kept because the trader, copy-trading, LLM and pool services
  depend on it by name; this preserves manual trading and service startup ordering.
- `start_automated_trading()` waits for the transaction system and then starts **only** the position
  exit monitor. The legacy auto-entry monitor is not spawned. Manual buys are still placed through
  `/api/trader/manual/buy` and the shared `manualTrade` UI.
- `TokensService` now starts **only** the open-position update loop. The legacy discovery, security
  seeding, pool-priority and background token loops are no longer started in this build; they were
  competing with the migration enricher for DexScreener/GeckoTerminal rate limits and delaying new
  migration checks. Token cleanup, media sync and creator-reputation maintenance still run.
- The old Filtering page has a visible legacy-disabled banner linking to `/migration`.
- Buying from the dashboard uses the normal wallet/confirmation/risk checks of the shared trade
  dialog. The migration screener itself never auto-buys.

## Source layout

| File | Responsibility |
| --- | --- |
| `src/migration/settings.rs` | `migration.toml` schema, defaults, validation and persistence |
| `src/migration/model.rs` | Serializable records, checks, dashboard and token-detail models |
| `src/migration/filters.rs` | Pure filter engine and active-filter descriptors |
| `src/migration/sources.rs` | DexScreener, Rugcheck, Dexploit, Pump.fun curve, direct PumpSwap pool read, creator balances, RPC launch-time and local heuristics |
| `src/migration/manager.rs` | In-memory tracker, early creator watches, ingestion, enrichment merge, curve ticks, overrides, persisted history with check snapshots and horizon prices, stats and dashboard assembly |
| `src/migration/service.rs` | `MigrationService`: tick loop, PumpPortal WebSocket (`subscribeMigration` + `subscribeNewToken`) and optional Dexploit WebSocket/REST seed |
| `src/migration/api.rs` | Axum handlers for `/api/migration/*` |
| `src/webserver/templates/pages/migration.html` | Dashboard shell |
| `src/webserver/templates/styles/pages/migration.css` | Scoped dark dashboard styles |
| `src/webserver/templates/scripts/pages/migration.js` | Polling page, feed/filter/stats rendering, detail/override modal and Buy wiring |

The models keep source labels for dev holding, top holders, bundled/insider, sniper, curve,
liquidity and LP so the dashboard can show whether a number is exact provider data, a direct
PumpSwap RPC measurement or a local heuristic. History is capped and pruned to
`max(24 h, retention_hours) + 24 h` so the fixed 24 h horizon sample remains visible after the
live record itself has expired; in-memory records are capped at `max_tracked_tokens` and pruned as
described in the runtime settings. History rows store the full check snapshot and the three
fixed-horizon prices; missing fields in older history files deserialize to empty checks/default
horizons.

### Known limits

- The 1 h / 6 h / 24 h price is the first confirmed price at or after the horizon. If the bot was
  offline when a horizon elapsed, the first price after restart is used; the sample count remains
  visible but the observation is not continuous.
- Early dev watches are in-memory and are lost on restart. A token can therefore still have fewer
  than two dev samples in its last 15 minutes before graduation, in which case the dev-sell check stays
  `pending`.
- The direct PumpSwap reader only handles WSOL-quoted pools. Any other quote mint keeps liquidity and
  LP `pending` rather than attempting a conversion.
