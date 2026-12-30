// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Pure migration filter engine.
//!
//! This module has no network, RPC or database access. It receives one enriched
//! `TokenRecord` and the effective thresholds and produces a list of checks. That
//! separation is deliberate: data collection can fail or change provider without
//! changing the strategy, and every decision can be replayed in tests.
//!
//! Mandatory filters (all configured in `settings::FilterThresholds`):
//! curve progress, dev holding, top 10, top 1, bundled/insider, sniper, unique
//! holders, post-migration SOL liquidity, token age, mint/freeze authority, LP.
//! Quality filters: at least one X (Twitter) link, no instant graduation, no large
//! dev sell in the 15 minutes before graduation.
//!
//! Missing measurements are data gaps, not failures: they are reported with
//! `CheckStatus::Pending`. Only a concrete, known violation of a threshold
//! produces `Fail` and rejects a token. A token without a `Fail` but with at
//! least one `Pending` check is classified as "Prüfung ausstehend" instead of
//! "bestanden", so an incomplete evaluation is never shown as a pass.

use super::model::{
    CheckGroup, CheckStatus, DevSample, FilterCheck, FilterEvaluation, MigrationStatus,
    TokenRecord,
};
use super::settings::FilterThresholds;

/// A check that must pass for the token to enter the live feed.
fn check(
    id: &str,
    label: &str,
    group: CheckGroup,
    status: CheckStatus,
    value: Option<f64>,
    limit: Option<f64>,
    value_text: String,
    limit_text: String,
    detail: Option<String>,
) -> FilterCheck {
    FilterCheck {
        id: id.to_string(),
        label: label.to_string(),
        group,
        status,
        value,
        limit,
        value_text,
        limit_text,
        detail,
    }
}

/// Format a number with a decimal comma, as expected by the German UI.
fn de(value: f64, decimals: usize) -> String {
    format!("{:.*}", decimals, value).replace('.', ",")
}

fn pct(v: f64) -> String {
    format!("{} %", de(v, 2))
}

fn fmt_limit_max_pct(limit: f64) -> String {
    format!("≤ {} %", de(limit, 2))
}

fn fmt_limit_min_pct(limit: f64) -> String {
    format!("≥ {} %", de(limit, 2))
}

/// Report a metric that could not be read yet. Data gaps are not filter errors,
/// so this is `Pending` (not `Fail`); the token stays in the "Prüfung
/// ausstehend" bucket until the metric is resolved. Only a known value
/// below/above a threshold fails.
fn missing(id: &str, label: &str, group: CheckGroup, limit_text: String) -> FilterCheck {
    check(
        id,
        label,
        group,
        CheckStatus::Pending,
        None,
        None,
        "ausstehend".into(),
        limit_text,
        Some(
            "Messwert ist aus den konfigurierten Datenquellen derzeit nicht verfügbar und wird nicht als Fehler gewertet"
                .into(),
        ),
    )
}

/// German display text for X (Twitter) links, used by the social filter.
fn x_links(n: u32) -> String {
    if n == 1 {
        "1 X-Link".to_string()
    } else {
        format!("{n} X-Links")
    }
}

/// Numeric "value must not exceed limit" check.
fn upper_bound(
    id: &str,
    label: &str,
    group: CheckGroup,
    value: Option<f64>,
    limit: f64,
    unit_value: &str,
    value_text_override: Option<String>,
    zero_ok: bool,
) -> FilterCheck {
    let limit_text = format!("≤ {}{unit_value}", de(limit, 2));
    match value {
        None => missing(id, label, group, limit_text),
        Some(v) => {
            let ok = if zero_ok {
                v >= 0.0 && v <= limit
            } else {
                v > 0.0 && v <= limit
            };
            check(
                id,
                label,
                group,
                if ok {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                Some(v),
                Some(limit),
                value_text_override.unwrap_or_else(|| format!("{}{unit_value}", de(v, 2))),
                limit_text,
                if ok {
                    None
                } else {
                    Some(format!("Über dem konfigurierten Höchstwert von {}{unit_value}", de(limit, 2)))
                },
            )
        }
    }
}

/// Numeric "value must be at least limit" check.
fn lower_bound(
    id: &str,
    label: &str,
    group: CheckGroup,
    value: Option<f64>,
    limit: f64,
    unit_value: &str,
    value_text_override: Option<String>,
) -> FilterCheck {
    let limit_text = format!("≥ {}{unit_value}", de(limit, 2));
    match value {
        None => missing(id, label, group, limit_text),
        Some(v) => {
            let ok = v >= limit;
            check(
                id,
                label,
                group,
                if ok {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                Some(v),
                Some(limit),
                value_text_override.unwrap_or_else(|| format!("{}{unit_value}", de(v, 2))),
                limit_text,
                if ok {
                    None
                } else {
                    Some(format!("Unter dem konfigurierten Mindestwert von {}{unit_value}", de(limit, 2)))
                },
            )
        }
    }
}

fn bool_check(
    id: &str,
    label: &str,
    revoked: Option<bool>,
    expected_text: &str,
) -> FilterCheck {
    match revoked {
        Some(true) => check(
            id,
            label,
            CheckGroup::Mandatory,
            CheckStatus::Pass,
            None,
            None,
            "widerrufen".into(),
            expected_text.into(),
            None,
        ),
        Some(false) => check(
            id,
            label,
            CheckGroup::Mandatory,
            CheckStatus::Fail,
            None,
            None,
            "noch aktiv".into(),
            expected_text.into(),
            Some("Authority ist nicht widerrufen".into()),
        ),
        None => check(
            id,
            label,
            CheckGroup::Mandatory,
            CheckStatus::Pending,
            None,
            None,
            "unbekannt".into(),
            expected_text.into(),
            Some(
                "Authority konnte nicht über Rugcheck gelesen werden und wird nicht als Fehler gewertet"
                    .into(),
            ),
        ),
    }
}

fn pending(
    id: &str,
    label: &str,
    group: CheckGroup,
    limit_text: String,
    detail: &str,
) -> FilterCheck {
    check(
        id,
        label,
        group,
        CheckStatus::Pending,
        None,
        None,
        "ausstehend".into(),
        limit_text,
        Some(detail.to_string()),
    )
}

/// Evaluate all mandatory and quality filters for one candidate.
pub fn evaluate(
    record: &TokenRecord,
    thresholds: &FilterThresholds,
    now: i64,
) -> FilterEvaluation {
    let m = &record.metrics;
    let mut checks = Vec::with_capacity(15);

    // --- Mandatory: the screener's universe -------------------------------
    // Curve progress is the entry criterion. A migration pending/confirmed
    // token passes this check by status, because its curve reserves are zeroed
    // as soon as it graduates.
    let curve_check = match record.status {
        MigrationStatus::AlmostGraduating => match m.curve_progress_pct {
            None => missing(
                "curve_progress",
                "Kurvenfortschritt",
                CheckGroup::Mandatory,
                fmt_limit_min_pct(thresholds.curve_progress_min_pct),
            ),
            Some(progress) => {
                let progress = progress.clamp(0.0, 100.0);
                let ok = progress >= thresholds.curve_progress_min_pct;
                check(
                    "curve_progress",
                    "Kurvenfortschritt",
                    CheckGroup::Mandatory,
                    if ok {
                        CheckStatus::Pass
                    } else {
                        CheckStatus::Fail
                    },
                    Some(progress),
                    Some(thresholds.curve_progress_min_pct),
                    pct(progress),
                    format!("{} – 100 %", fmt_limit_min_pct(thresholds.curve_progress_min_pct)),
                    if ok {
                        None
                    } else {
                        Some("Die Bonding Curve liegt unter der Mindestgrenze für die nahende Graduation".into())
                    },
                )
            }
        },
        MigrationStatus::Migrating | MigrationStatus::JustMigrated => check(
            "curve_progress",
            "Kurvenfortschritt",
            CheckGroup::Mandatory,
            CheckStatus::Pass,
            Some(100.0),
            Some(thresholds.curve_progress_min_pct),
            format!("{} / migriert", pct(100.0)),
            "85–100 % oder Migration ausstehend/gerade migriert".into(),
            Some("Aufgrund des Migrationsstatus bestanden; Pump.fun setzt die Kurvenreserven bei der Graduation auf null".into()),
        ),
    };
    checks.push(curve_check);

    checks.push(upper_bound(
        "dev_holding",
        "Dev-Anteil",
        CheckGroup::Mandatory,
        m.dev_holding_pct,
        thresholds.dev_holding_max_pct,
        " %",
        None,
        true,
    ));
    checks.push(upper_bound(
        "top10_holders",
        "Top-10-Halter",
        CheckGroup::Mandatory,
        m.top10_holders_pct,
        thresholds.top10_holders_max_pct,
        " %",
        None,
        true,
    ));
    checks.push(upper_bound(
        "top1_holder",
        "Top-1-Halter (ohne Curve/Pool)",
        CheckGroup::Mandatory,
        m.top1_holder_pct,
        thresholds.top1_holder_max_pct,
        " %",
        None,
        true,
    ));

    // Bundled/insider and sniper values may be exact (Dexploit) or local
    // top-holder heuristics. The source is included in the check detail so a
    // pass on a heuristic value is never shown as if it were exchange data.
    let mut bundled = upper_bound(
        "bundled_insider",
        "Bundled-/Insider-Bestand",
        CheckGroup::Mandatory,
        m.bundled_insider_pct,
        thresholds.bundled_insider_max_pct,
        " %",
        None,
        true,
    );
    if let Some(source) = &m.bundled_insider_source {
        bundled.detail = Some(match bundled.status {
            CheckStatus::Pass => format!("Quelle: {source}"),
            _ => format!("Quelle: {source}; der Wert muss unter dem konfigurierten Höchstwert bleiben"),
        });
    }
    checks.push(bundled);

    let mut sniper = upper_bound(
        "sniper_holding",
        "Sniper-Bestand",
        CheckGroup::Mandatory,
        m.sniper_holding_pct,
        thresholds.sniper_holding_max_pct,
        " %",
        None,
        true,
    );
    if let Some(source) = &m.sniper_source {
        sniper.detail = Some(match sniper.status {
            CheckStatus::Pass => format!("Quelle: {source}"),
            _ => format!("Quelle: {source}; der Wert muss unter dem konfigurierten Höchstwert bleiben"),
        });
    }
    checks.push(sniper);

    let unique = m.unique_holders.map(|v| v as f64);
    checks.push(lower_bound(
        "unique_holders",
        "Eindeutige Halter",
        CheckGroup::Mandatory,
        unique,
        thresholds.unique_holders_min as f64,
        "",
        m.unique_holders.map(|v| v.to_string()),
    ));

    // Post-migration checks: unavailable until the PumpSwap pool exists. For
    // `Migrating` they stay pending; for `JustMigrated` they are mandatory.
    if record.status == MigrationStatus::JustMigrated {
        checks.push(lower_bound(
            "liquidity_after_migration",
            "Liquidität nach Migration",
            CheckGroup::Mandatory,
            m.liquidity_sol,
            thresholds.min_liquidity_sol,
            " SOL",
            None,
        ));
    } else {
        checks.push(pending(
            "liquidity_after_migration",
            "Liquidität nach Migration",
            CheckGroup::Mandatory,
            format!("≥ {} SOL (nach Migration)", de(thresholds.min_liquidity_sol, 2)),
            "Gilt erst, sobald der PumpSwap-Pool bestätigt ist",
        ));
    }

    // Token age: measured from launch, not from discovery.
    let age_check = match m.created_at {
        None => missing(
            "token_age",
            "Token-Alter",
            CheckGroup::Mandatory,
            format!("≤ {} h", de(thresholds.token_age_max_hours, 2)),
        ),
        Some(created_at) => {
            let age_secs = (now - created_at).max(0) as f64;
            let age_hours = age_secs / 3600.0;
            let ok = age_hours <= thresholds.token_age_max_hours;
            check(
                "token_age",
                "Token-Alter",
                CheckGroup::Mandatory,
                if ok {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                Some(age_hours),
                Some(thresholds.token_age_max_hours),
                format!("{} h", de(age_hours, 2)),
                format!("≤ {} h", de(thresholds.token_age_max_hours, 2)),
                if ok {
                    None
                } else {
                    Some("Der Token ist älter als der konfigurierte Höchstwert".into())
                },
            )
        }
    };
    checks.push(age_check);

    checks.push(bool_check(
        "mint_authority",
        "Mint-Authority widerrufen",
        m.mint_authority_revoked,
        "widerrufen",
    ));
    checks.push(bool_check(
        "freeze_authority",
        "Freeze-Authority widerrufen",
        m.freeze_authority_revoked,
        "widerrufen",
    ));

    if record.status == MigrationStatus::JustMigrated {
        checks.push(lower_bound(
            "lp_status",
            "LP verbrannt / gesperrt",
            CheckGroup::Mandatory,
            m.lp_locked_pct,
            thresholds.lp_lock_min_pct,
            " %",
            None,
        ));
    } else {
        checks.push(pending(
            "lp_status",
            "LP verbrannt / gesperrt",
            CheckGroup::Mandatory,
            format!("≥ {} % gesperrt", de(thresholds.lp_lock_min_pct, 2)),
            "Gilt erst, sobald der PumpSwap-LP existiert",
        ));
    }

    // --- Quality filters ---------------------------------------------------
    // Only X (Twitter) links count. Telegram, Discord, websites and other
    // social links may still be shown in the token detail, but they cannot
    // satisfy this check. `social_count` is maintained by the sources using the
    // same X-only rule (see sources::count_socials).
    let social_check = match m.social_count {
        None => missing(
            "socials",
            "X-Präsenz (Twitter)",
            CheckGroup::Quality,
            format!("≥ {}", x_links(thresholds.min_socials)),
        ),
        Some(count) => {
            let ok = count >= thresholds.min_socials;
            check(
                "socials",
                "X-Präsenz (Twitter)",
                CheckGroup::Quality,
                if ok {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                Some(count as f64),
                Some(thresholds.min_socials as f64),
                x_links(count),
                format!("≥ {}", x_links(thresholds.min_socials)),
                if ok {
                    None
                } else if thresholds.min_socials == 1 {
                    Some(
                        "Mindestens ein X-(Twitter-)Link ist erforderlich; Telegram- und andere Links werden nicht gezählt"
                            .into(),
                    )
                } else {
                    Some(format!(
                        "Mindestens {} sind erforderlich; Telegram- und andere Links werden nicht gezählt",
                        x_links(thresholds.min_socials)
                    ))
                },
            )
        }
    };
    checks.push(social_check);

    let instant_check = match record.status {
        MigrationStatus::JustMigrated => match (m.created_at, record.migrated_at) {
            (Some(created_at), Some(migrated_at)) => {
                let seconds = (migrated_at - created_at).max(0);
                let ok = seconds >= thresholds.instant_graduation_min_secs;
                check(
                    "instant_graduation",
                    "Keine Instant-Graduation",
                    CheckGroup::Quality,
                    if ok {
                        CheckStatus::Pass
                    } else {
                        CheckStatus::Fail
                    },
                    Some(seconds as f64),
                    Some(thresholds.instant_graduation_min_secs as f64),
                    format!("{seconds} s"),
                    format!("≥ {} s", thresholds.instant_graduation_min_secs),
                    if ok {
                        None
                    } else {
                        Some("Die Bonding Curve wurde in weniger als der konfigurierten Mindestzeit gefüllt".into())
                    },
                )
            }
            _ => pending(
                "instant_graduation",
                "Keine Instant-Graduation",
                CheckGroup::Quality,
                format!("≥ {} s", thresholds.instant_graduation_min_secs),
                "Start- und/oder Migrationszeitpunkt konnte nicht ermittelt werden und wird nicht als Fehler gewertet",
            ),
        },
        MigrationStatus::AlmostGraduating | MigrationStatus::Migrating => pending(
            "instant_graduation",
            "Keine Instant-Graduation",
            CheckGroup::Quality,
            format!("≥ {} s", thresholds.instant_graduation_min_secs),
            "Gilt erst, sobald die Migration bestätigt ist",
        ),
    };
    checks.push(instant_check);

    checks.push(dev_sell_check(record, thresholds, now));

    // A token is only reported as passed when every check is a real Pass.
    // Pending checks (data gaps or not-yet-applicable post-migration checks)
    // do not reject the token, but they keep it in "Prüfung ausstehend".
    let has_fail = checks.iter().any(|c| c.status == CheckStatus::Fail);
    let has_pending = checks.iter().any(|c| c.status == CheckStatus::Pending);
    let passed = !has_fail && !has_pending;
    let awaiting = !has_fail && has_pending;
    FilterEvaluation {
        passed,
        awaiting,
        checks,
    }
}

/// Peak-to-current creator holding drop over the configured window (default
/// 15 minutes). If the token is already migrated, the window is evaluated up to
/// the migration timestamp rather than "now", so post-migration sells do not
/// retroactively fail the pre-graduation check.
fn dev_sell_check(record: &TokenRecord, thresholds: &FilterThresholds, now: i64) -> FilterCheck {
    let label = "Dev-Verkäufe vor der Graduation";
    let window_secs = thresholds.dev_sell_window_minutes.max(1) * 60;
    let end = match record.status {
        MigrationStatus::JustMigrated | MigrationStatus::Migrating => {
            record.migrated_at.unwrap_or(now)
        }
        MigrationStatus::AlmostGraduating => now,
    };
    let start = end - window_secs;
    let window: Vec<&DevSample> = record
        .dev_history
        .iter()
        .filter(|sample| sample.ts >= start && sample.ts <= end)
        .collect();

    // Two observations are the minimum for a peak-to-current statement. A
    // missing pre-graduation history is a data gap, not a failed filter.
    if window.len() < 2 {
        return pending(
            "dev_sell_15m",
            label,
            CheckGroup::Quality,
            format!(
                "≤ {} Pp. Rückgang in {} Min.",
                de(thresholds.dev_sell_max_drop_pct, 2),
                thresholds.dev_sell_window_minutes
            ),
            "Der Bot hat in diesem Zeitfenster vor der Graduation weniger als zwei Beobachtungen des Entwickler-Bestands; die Datenlücke wird nicht als Fehler gewertet",
        );
    }

    let peak = window
        .iter()
        .map(|sample| sample.pct)
        .fold(f64::NEG_INFINITY, f64::max);
    let latest = window
        .iter()
        .max_by_key(|sample| sample.ts)
        .map(|sample| sample.pct)
        .unwrap_or(peak);
    let drop = (peak - latest).max(0.0);
    let ok = drop <= thresholds.dev_sell_max_drop_pct;
    check(
        "dev_sell_15m",
        label,
        CheckGroup::Quality,
        if ok {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        },
        Some(drop),
        Some(thresholds.dev_sell_max_drop_pct),
        format!("{} Pp. Rückgang", de(drop, 2)),
        format!("≤ {} Pp. Rückgang", de(thresholds.dev_sell_max_drop_pct, 2)),
        if ok {
            Some(format!(
                "Höchststand {} → zuletzt {} über {}",
                pct(peak),
                pct(latest),
                if window.len() == 1 {
                    "1 Beobachtung".to_string()
                } else {
                    format!("{} Beobachtungen", window.len())
                }
            ))
        } else {
            Some(format!(
                "Der Entwickler hat den Bestand im Zeitfenster vor der Graduation von {} auf {} reduziert",
                pct(peak),
                pct(latest)
            ))
        },
    )
}

/// Build the "active filters" explanation list from the effective thresholds.
/// The dashboard uses this to show exactly which rules are currently enforced.
pub fn active_filters(thresholds: &FilterThresholds, now: i64) -> Vec<super::model::ActiveFilter> {
    use super::model::ActiveFilter;
    let _ = now;
    let mut out = Vec::with_capacity(15);
    macro_rules! push {
        ($id:expr, $label:expr, $group:expr, $limit:expr, $unit:expr, $limit_text:expr, $desc:expr) => {
            out.push(ActiveFilter {
                id: $id.into(),
                label: $label.into(),
                group: $group,
                limit: $limit,
                unit: $unit.into(),
                limit_text: $limit_text,
                description: $desc.into(),
            });
        };
    }
    push!(
        "curve_progress",
        "Kurvenfortschritt",
        CheckGroup::Mandatory,
        thresholds.curve_progress_min_pct,
        "%",
        format!("{} – 100 % oder Migrationsstatus", fmt_limit_min_pct(thresholds.curve_progress_min_pct)),
        "Nur Token kurz vor der Graduation oder bereits migrierend/kürzlich migriert"
    );
    push!(
        "dev_holding",
        "Dev-Anteil",
        CheckGroup::Mandatory,
        thresholds.dev_holding_max_pct,
        "%",
        fmt_limit_max_pct(thresholds.dev_holding_max_pct),
        "Entwickler-Bestand als Anteil am Gesamtangebot"
    );
    push!(
        "top10_holders",
        "Top-10-Halter",
        CheckGroup::Mandatory,
        thresholds.top10_holders_max_pct,
        "%",
        fmt_limit_max_pct(thresholds.top10_holders_max_pct),
        "Curve- und Pool-Vaults ausgeschlossen"
    );
    push!(
        "top1_holder",
        "Top-1-Halter (ohne Curve/Pool)",
        CheckGroup::Mandatory,
        thresholds.top1_holder_max_pct,
        "%",
        fmt_limit_max_pct(thresholds.top1_holder_max_pct),
        "Größter Halter ohne Vaults"
    );
    push!(
        "bundled_insider",
        "Bundled-/Insider-Bestand",
        CheckGroup::Mandatory,
        thresholds.bundled_insider_max_pct,
        "%",
        fmt_limit_max_pct(thresholds.bundled_insider_max_pct),
        "Dexploit-Akteurdaten, sofern konfiguriert, sonst eine klar gekennzeichnete Top-Halter-Heuristik"
    );
    push!(
        "sniper_holding",
        "Sniper-Bestand",
        CheckGroup::Mandatory,
        thresholds.sniper_holding_max_pct,
        "%",
        fmt_limit_max_pct(thresholds.sniper_holding_max_pct),
        "Token, die in den ersten 30 Slots nach dem Start erworben wurden"
    );
    push!(
        "unique_holders",
        "Eindeutige Halter",
        CheckGroup::Mandatory,
        thresholds.unique_holders_min as f64,
        "Halter",
        format!("≥ {}", thresholds.unique_holders_min),
        "Verschiedene Halter-Wallets (ohne Vaults)"
    );
    push!(
        "liquidity_after_migration",
        "Liquidität nach Migration",
        CheckGroup::Mandatory,
        thresholds.min_liquidity_sol,
        "SOL",
        format!("≥ {} SOL", de(thresholds.min_liquidity_sol, 2)),
        "PumpSwap-Quote-Reserve, sobald die Migration bestätigt ist"
    );
    push!(
        "token_age",
        "Token-Alter",
        CheckGroup::Mandatory,
        thresholds.token_age_max_hours,
        "h",
        format!("≤ {} h", de(thresholds.token_age_max_hours, 2)),
        "Zeit seit dem Start, nicht seit der Entdeckung"
    );
    push!(
        "mint_authority",
        "Mint-Authority widerrufen",
        CheckGroup::Mandatory,
        1.0,
        "bool",
        "widerrufen".into(),
        "Mint-Authority muss widerrufen werden"
    );
    push!(
        "freeze_authority",
        "Freeze-Authority widerrufen",
        CheckGroup::Mandatory,
        1.0,
        "bool",
        "widerrufen".into(),
        "Freeze-Authority muss widerrufen werden"
    );
    push!(
        "lp_status",
        "LP verbrannt / gesperrt",
        CheckGroup::Mandatory,
        thresholds.lp_lock_min_pct,
        "%",
        fmt_limit_min_pct(thresholds.lp_lock_min_pct),
        "Gesperrter Anteil des PumpSwap-LP, sobald der Pool existiert"
    );
    push!(
        "socials",
        "X-Präsenz (Twitter)",
        CheckGroup::Quality,
        thresholds.min_socials as f64,
        "X-Links",
        format!("≥ {}", x_links(thresholds.min_socials)),
        "Zählt ausschließlich X-(Twitter-)Links; Telegram und andere Netzwerke werden nicht berücksichtigt"
    );
    push!(
        "instant_graduation",
        "Keine Instant-Graduation",
        CheckGroup::Quality,
        thresholds.instant_graduation_min_secs as f64,
        "s",
        format!("≥ {} s von Start bis Migration", thresholds.instant_graduation_min_secs),
        "Lehnt Curves ab, die schneller als die konfigurierte Dauer gefüllt wurden"
    );
    push!(
        "dev_sell_15m",
        "Dev-Verkäufe vor der Graduation",
        CheckGroup::Quality,
        thresholds.dev_sell_max_drop_pct,
        "Pp.",
        format!("≤ {} Pp. Rückgang in {} Min.", de(thresholds.dev_sell_max_drop_pct, 2), thresholds.dev_sell_window_minutes),
        "Rückgang des Entwickler-Bestands vom Höchststand bis zum aktuellen Stand vor der Migration"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::model::{DevSample, FilterEvaluation, MigrationStatus, TokenMetrics, TokenRecord};

    fn sample_record() -> TokenRecord {
        TokenRecord {
            mint: "mint".into(),
            first_seen_at: 1_000,
            last_updated_at: 1_000,
            last_enriched_at: Some(1_000),
            last_enrich_attempt_at: None,
            last_onchain_at: None,
            status: MigrationStatus::AlmostGraduating,
            migrated_at: None,
            migration_confirmed: false,
            entry_price_usd: None,
            entry_price_finalized: false,
            discovery_sources: vec!["test".into()],
            metrics: TokenMetrics {
                created_at: Some(940),
                curve_progress_pct: Some(90.0),
                dev_holding_pct: Some(2.0),
                top1_holder_pct: Some(8.0),
                top10_holders_pct: Some(22.0),
                bundled_insider_pct: Some(5.0),
                sniper_holding_pct: Some(4.0),
                unique_holders: Some(120),
                liquidity_sol: None,
                mint_authority_revoked: Some(true),
                freeze_authority_revoked: Some(true),
                lp_locked_pct: None,
                social_count: Some(1),
                ..TokenMetrics::default()
            },
            evaluation: FilterEvaluation::default(),
            dev_history: vec![],
            override_active: false,
            holders: None,
            heuristic: None,
            last_heuristic_at: None,
        }
    }

    #[test]
    fn a_near_graduation_token_with_pending_checks_awaits_instead_of_passing() {
        let record = sample_record();
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(evaluation.awaiting);
        assert!(evaluation.failed_ids().is_empty());
        let lp = evaluation.checks.iter().find(|c| c.id == "lp_status").unwrap();
        assert_eq!(lp.status, CheckStatus::Pending);
        let liq = evaluation
            .checks
            .iter()
            .find(|c| c.id == "liquidity_after_migration")
            .unwrap();
        assert_eq!(liq.status, CheckStatus::Pending);
    }

    #[test]
    fn one_bad_metric_fails_the_token() {
        let mut record = sample_record();
        record.metrics.dev_holding_pct = Some(3.1);
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(!evaluation.awaiting);
        assert_eq!(evaluation.failed_ids(), vec!["dev_holding"]);
    }

    #[test]
    fn just_migrated_enforces_liquidity_lp_and_instant_graduation() {
        let mut record = sample_record();
        record.status = MigrationStatus::JustMigrated;
        record.migration_confirmed = true;
        // 40 seconds after launch: deliberately inside the 60 second
        // instant-graduation window so the quality check must reject it.
        record.migrated_at = Some(980);
        record.metrics.created_at = Some(940);
        record.metrics.liquidity_sol = Some(44.0);
        record.metrics.lp_locked_pct = Some(100.0);
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_200);
        assert!(!evaluation.passed);
        let failed = evaluation.failed_ids();
        assert!(failed.contains(&"liquidity_after_migration".to_string()));
        assert!(failed.contains(&"instant_graduation".to_string()));
    }

    #[test]
    fn a_large_pre_graduation_dev_sell_fails() {
        let mut record = sample_record();
        record.dev_history = vec![
            DevSample { ts: 700, pct: 5.5 },
            DevSample { ts: 950, pct: 2.0 },
        ];
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(evaluation.failed_ids().contains(&"dev_sell_15m".to_string()));
    }

    #[test]
    fn missing_metrics_are_pending_and_await_instead_of_passing() {
        // A freshly discovered token that has not been enriched yet has no
        // measurements at all. Every data-dependent check must be Pending, and
        // because Pending is not a failure the token is not rejected for the
        // data gap. It is awaiting checks instead of being counted as passed.
        // Real threshold violations are still failures (see below).
        let mut record = sample_record();
        record.metrics = TokenMetrics::default();
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(evaluation.awaiting);
        assert!(
            evaluation.failed_ids().is_empty(),
            "data gaps must not fail: {:?}",
            evaluation.failed_ids()
        );
        assert!(
            evaluation
                .checks
                .iter()
                .all(|check| check.status == CheckStatus::Pending),
            "non-pending checks: {:?}",
            evaluation
                .checks
                .iter()
                .filter(|check| check.status != CheckStatus::Pending)
                .map(|check| (&check.id, check.status))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unknown_authorities_are_pending_not_failed() {
        let mut record = sample_record();
        record.metrics.mint_authority_revoked = None;
        record.metrics.freeze_authority_revoked = None;
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(evaluation.awaiting);
        for id in ["mint_authority", "freeze_authority"] {
            let check = evaluation.checks.iter().find(|check| check.id == id).unwrap();
            assert_eq!(check.status, CheckStatus::Pending, "{id}");
            assert_eq!(check.value_text, "unbekannt");
        }
    }

    #[test]
    fn just_migrated_without_launch_time_is_pending_not_failed() {
        let mut record = sample_record();
        record.status = MigrationStatus::JustMigrated;
        record.migration_confirmed = true;
        record.migrated_at = Some(1_100);
        record.metrics.created_at = None;
        record.metrics.liquidity_sol = Some(60.0);
        record.metrics.lp_locked_pct = Some(100.0);

        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_200);
        assert!(
            !evaluation.passed,
            "a pending check must not count as passed"
        );
        assert!(
            evaluation.awaiting,
            "missing timestamps must not fail: {:?}",
            evaluation.failed_ids()
        );
        for id in ["token_age", "instant_graduation"] {
            let check = evaluation.checks.iter().find(|check| check.id == id).unwrap();
            assert_eq!(check.status, CheckStatus::Pending, "{id}");
        }
    }

    #[test]
    fn social_filter_is_x_only() {
        let evaluation = evaluate(&sample_record(), &FilterThresholds::default(), 1_000);
        let check = evaluation.checks.iter().find(|check| check.id == "socials").unwrap();
        assert_eq!(check.label, "X-Präsenz (Twitter)");
        assert_eq!(check.limit_text, "≥ 1 X-Link");
        assert_eq!(check.value_text, "1 X-Link");

        let mut record = sample_record();
        record.metrics.social_count = Some(0);
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        let check = evaluation.checks.iter().find(|check| check.id == "socials").unwrap();
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.detail.as_deref().unwrap_or("").contains("Telegram"));
    }

    #[test]
    fn missing_dev_history_is_pending_not_failed() {
        let mut record = sample_record();
        record.dev_history = vec![DevSample { ts: 950, pct: 2.0 }];
        let evaluation = evaluate(&record, &FilterThresholds::default(), 1_000);
        assert!(!evaluation.passed);
        assert!(evaluation.awaiting);
        let check = evaluation
            .checks
            .iter()
            .find(|check| check.id == "dev_sell_15m")
            .unwrap();
        assert_eq!(check.status, CheckStatus::Pending);
    }

    #[test]
    fn a_fully_enriched_just_migrated_token_passes_without_pending_checks() {
        let mut record = sample_record();
        record.status = MigrationStatus::JustMigrated;
        record.migration_confirmed = true;
        record.migrated_at = Some(2_000);
        record.metrics.created_at = Some(940);
        record.metrics.liquidity_sol = Some(60.0);
        record.metrics.lp_locked_pct = Some(100.0);
        // Two observations inside the pre-graduation window, with a small drop
        // that stays below the configured maximum.
        record.dev_history = vec![
            DevSample { ts: 1_500, pct: 3.0 },
            DevSample { ts: 1_900, pct: 2.5 },
        ];

        let evaluation = evaluate(&record, &FilterThresholds::default(), 2_100);
        assert!(evaluation.passed, "failures: {:?}", evaluation.failed_ids());
        assert!(!evaluation.awaiting);
        assert_eq!(evaluation.pending_count(), 0);
    }
}
