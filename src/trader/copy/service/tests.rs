// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Stable-quoted consent, uncopyable-trade skips and the shared copy gate recorded by
//! the copy consumer.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::Utc;

use super::{admit_stable_quoted, process_activity, record_uncopyable, PaperRuntime, Scope};
use crate::chains::ChainId;
use crate::helius::claims::ClaimRegistry;
use crate::trader::copy::paper_execution::{
    observation_telemetry, PaperExecutionHandle, Settlement,
};
use crate::trader::copy::{
    CopyDatabase, CopyOutcome, CopySkip, CopyTask, ExitMode, PaperDecision, SizingMode,
};
use crate::trader::paper::{PaperFill, PaperModel, TradingMode};
use crate::wallets::watch::{ActivityKind, SwapSide, WalletActivity, WatchSource};

const TARGET: &str = "target-wallet";
const MINT: &str = "traded-mint";

fn task(enabled: bool, mode: TradingMode, copy_stable_quoted: Option<bool>) -> CopyTask {
    CopyTask {
        id: 0,
        chain: ChainId::Solana,
        target_address: TARGET.to_owned(),
        label: None,
        enabled,
        mode,
        sizing: SizingMode::Fixed { sol: 0.1 },
        exit_mode: ExitMode::Mirror,
        exit_policy_overrides: Default::default(),
        max_native_per_trade: 0.2,
        max_native_per_token: 1.0,
        total_budget_native: 5.0,
        min_target_trade_native: None,
        max_target_trade_native: None,
        buy_once_per_token: false,
        slippage_pct: 1.0,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        require_filter_pass: None,
        copy_stable_quoted,
        pause_reason: None,
        paused_at: None,
        paper_started_at: None,
    }
}

fn activity(signature: &str, kind: ActivityKind, task_ids: &[i64]) -> WalletActivity {
    WalletActivity {
        subject: TARGET.to_owned(),
        signature: signature.to_owned(),
        slot: 1,
        block_time: Some(Utc::now().timestamp()),
        detected_at: Utc::now(),
        decoded_at: Utc::now(),
        success: true,
        kind,
        sources: task_ids
            .iter()
            .map(|task_id| WatchSource::Copy { task_id: *task_id })
            .collect(),
        backfill: false,
        slot_delta: None,
    }
}

fn stable_buy() -> ActivityKind {
    ActivityKind::StableSwap {
        mint: MINT.to_owned(),
        side: SwapSide::Buy,
        stable_mint: crate::chains::adapter_for(ChainId::Solana).stable_assets()[0].to_owned(),
        stable_amount: 250.0,
        token_amount: 1_000.0,
        venue: None,
    }
}

async fn database() -> (tempfile::TempDir, CopyDatabase) {
    let dir = tempfile::tempdir().unwrap();
    let database = CopyDatabase::open(dir.path().join("copy_trading.db"), ChainId::Solana).unwrap();
    (dir, database)
}

/// Every skip recorded for `task_id`, as (signature, mint, reason, paper-bound).
async fn skips(
    database: &CopyDatabase,
    task_id: i64,
) -> Vec<(String, Option<String>, CopySkip, bool)> {
    database
        .list_task_activity(task_id, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|row| match row.outcome {
            CopyOutcome::Skipped {
                signature,
                mint,
                reason,
                paper,
                ..
            } => Some((signature, mint, reason, paper.is_some())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn only_consenting_tasks_copy_a_stable_quoted_buy() {
    let (_dir, database) = database().await;
    let inherits = database
        .insert_task(task(true, TradingMode::Paper, None))
        .await
        .unwrap();
    let opted_in = database
        .insert_task(task(true, TradingMode::Paper, Some(true)))
        .await
        .unwrap();
    // A live task only arrives through a confirmed mode change; its skip carries
    // no paper book.
    let opted_out = CopyTask {
        mode: TradingMode::Live,
        ..database
            .insert_task(task(true, TradingMode::Paper, Some(false)))
            .await
            .unwrap()
    };
    let observed = activity(
        "stable-buy",
        stable_buy(),
        &[inherits.id, opted_in.id, opted_out.id],
    );
    let tasks = vec![inherits.clone(), opted_in.clone(), opted_out.clone()];

    let admitted = admit_stable_quoted(&database, tasks.clone(), &observed, MINT, false)
        .await
        .unwrap();
    assert_eq!(
        admitted.iter().map(|task| task.id).collect::<Vec<_>>(),
        [opted_in.id]
    );
    let expected = |paper| {
        vec![(
            "stable-buy".to_owned(),
            Some(MINT.to_owned()),
            CopySkip::StableQuoteDisabled,
            paper,
        )]
    };
    assert_eq!(skips(&database, inherits.id).await, expected(true));
    assert_eq!(skips(&database, opted_out.id).await, expected(false));
    assert!(skips(&database, opted_in.id).await.is_empty());

    let admitted = admit_stable_quoted(&database, tasks, &observed, MINT, true)
        .await
        .unwrap();
    assert_eq!(
        admitted.iter().map(|task| task.id).collect::<Vec<_>>(),
        [inherits.id, opted_in.id],
        "the global setting admits a task without an override"
    );
}

#[tokio::test]
async fn an_uncopyable_trade_is_shown_in_every_enabled_watching_task() {
    let (_dir, database) = database().await;
    let enabled = database
        .insert_task(task(true, TradingMode::Paper, None))
        .await
        .unwrap();
    let paused = database
        .insert_task(task(false, TradingMode::Paper, None))
        .await
        .unwrap();
    let observed = activity(
        "mixed-quote",
        ActivityKind::UnresolvedSwap {
            mint: None,
            reason: crate::wallets::watch::UnresolvedSwapReason::MultipleTokens,
            venue: None,
        },
        &[enabled.id, paused.id],
    );

    record_uncopyable(
        &database,
        &observed,
        None,
        CopySkip::SwapMultipleTokens,
        false,
    )
    .await
    .unwrap();
    assert!(
        skips(&database, enabled.id).await.is_empty(),
        "copy processing switched off records nothing"
    );

    record_uncopyable(
        &database,
        &observed,
        None,
        CopySkip::SwapMultipleTokens,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        skips(&database, enabled.id).await,
        vec![(
            "mixed-quote".to_owned(),
            None,
            CopySkip::SwapMultipleTokens,
            true
        )]
    );
    assert!(skips(&database, paused.id).await.is_empty());
}

fn buy() -> ActivityKind {
    ActivityKind::Swap {
        mint: MINT.to_owned(),
        side: SwapSide::Buy,
        native_amount: 0.2,
        token_amount: 1_000.0,
        venue: None,
        price_native: Some(0.0002),
    }
}

/// The target transaction a recorded copy belongs to.
fn target_signature(outcome: &CopyOutcome) -> Option<&str> {
    match outcome {
        CopyOutcome::PaperFilled(decision) => Some(&decision.signature),
        CopyOutcome::LiveSubmitted(decision)
        | CopyOutcome::LiveConfirmed(decision)
        | CopyOutcome::LiveFailed(decision) => Some(&decision.target_signature),
        CopyOutcome::PaperSellObserved(decision)
        | CopyOutcome::LiveSellSubmitted(decision)
        | CopyOutcome::LiveSellFailed(decision) => Some(&decision.target_signature),
        CopyOutcome::Skipped { signature, .. } => Some(signature),
    }
}

/// Wait until every job queued for `task_id` so far has run and been settled: the
/// step runs on the task's FIFO, behind them.
async fn settled_through(
    handle: &PaperExecutionHandle,
    database: &CopyDatabase,
    task_id: i64,
    step: &str,
) {
    handle
        .enqueue_step(task_id, format!("drain-{step}"), database.clone(), async {
            Ok(())
        })
        .expect("the pipeline takes the step")
        .await
        .expect("the pipeline is running")
        .expect("the step ran");
}

/// A target signature the way the chain names it. The gate is keyed by the
/// signature's bytes, so a label that is not a signature would pass it by.
fn signature(byte: u8) -> String {
    crate::chains::solana::solana_sdk::signature::Signature::from([byte; 64]).to_string()
}

/// The copy a paper task's entry job books. The shared paper executor needs a
/// paper book, a wallet and quotes to fill one; this is the fill it reports.
fn paper_fill(task_id: i64, activity: &WalletActivity, mint: &str) -> CopyOutcome {
    CopyOutcome::PaperFilled(PaperDecision {
        task_id,
        target_address: activity.subject.clone(),
        signature: activity.signature.clone(),
        mint: mint.to_owned(),
        target_size_sol: 0.2,
        target_token_amount: 1_000.0,
        sized_sol: 0.1,
        fill: PaperFill {
            input_sol: 0.1,
            market_price_sol: 0.0002,
            priced_from_pool: false,
            fill_price_sol: 0.00021,
            token_amount: 476.19,
            referral_fee_sol: 0.0,
            network_fee_sol: 0.000005,
            priority_fee_sol: 0.0,
            total_cost_sol: 0.100005,
            model: PaperModel::Quote,
            quote: None,
        },
        telemetry: observation_telemetry(activity),
    })
}

/// Deliver a target transaction to one of the two copy paths: the wallet watcher
/// copies for every task, the Helius fast path hands a paper task's copy to the
/// same pipeline for paper tasks only.
async fn deliver(
    database: &CopyDatabase,
    runtime: &PaperRuntime,
    observed: &WalletActivity,
    watcher: bool,
) {
    let scope = if watcher {
        Scope::All
    } else {
        Scope::PaperOnly
    };
    process_activity(database, Some(runtime), observed, scope)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_transaction_both_copy_paths_receive_is_copied_once() {
    crate::config::utils::install_default_config();
    // Copy processing is switched off by default; neither path copies then.
    crate::config::update_config_section(|config| config.copy_trading.enabled = true, false)
        .unwrap();
    let (_dir, database) = database().await;
    let task = database
        .insert_task(task(true, TradingMode::Paper, None))
        .await
        .unwrap();
    // Every copy the pipeline settles is counted before the copy store records it:
    // the store keeps one row per target transaction, so it cannot tell a second
    // copy from the first.
    let settled = Arc::new(AtomicUsize::new(0));
    let counter = settled.clone();
    let settlement: Settlement = Arc::new(move |database, outcome| {
        let counter = counter.clone();
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            super::super::notify::record(&database, outcome).await
        })
    });
    let (handle, stop, dispatcher) = super::super::paper_execution::install_with(settlement);
    let runtime = PaperRuntime {
        handle: handle.clone(),
        entry: Arc::new(|_database, activity, task_id, mint, _dispatch| {
            Box::pin(async move { paper_fill(task_id, &activity, &mint) })
        }),
    };
    // The table both paths ask before they copy.
    let registry = ClaimRegistry::shared();

    for (index, (watcher_first, byte)) in [(0, (true, 0x51)), (1, (false, 0x52))] {
        let observed = activity(&signature(byte), buy(), &[task.id]);
        // Whichever path sees the transaction first copies it.
        deliver(&database, &runtime, &observed, watcher_first).await;
        settled_through(&handle, &database, task.id, &format!("{byte}-first")).await;
        let copies = index + 1;
        assert_eq!(
            settled.load(Ordering::SeqCst),
            copies,
            "the first path makes the copy"
        );
        assert!(
            registry.is_complete(task.id, [byte; 64]),
            "the copy is on record for the other path"
        );

        // The other path receives the very same transaction afterwards: the copy
        // is already made, so it runs no copy of its own.
        deliver(&database, &runtime, &observed, !watcher_first).await;
        settled_through(&handle, &database, task.id, &format!("{byte}-again")).await;
        assert_eq!(
            settled.load(Ordering::SeqCst),
            copies,
            "the second path copies nothing"
        );
        let rows = database.list_task_activity(task.id, 100).await.unwrap();
        let mut copied: Vec<_> = rows
            .iter()
            .filter_map(|row| target_signature(&row.outcome))
            .collect();
        copied.sort_unstable();
        let mut expected: Vec<_> = (0x51..=byte).map(signature).collect();
        expected.sort_unstable();
        assert_eq!(copied, expected, "each target transaction is copied once");
    }

    // The gate stands on the signature: a transaction neither path has seen is copied.
    let unseen = activity(&signature(0x53), buy(), &[task.id]);
    deliver(&database, &runtime, &unseen, false).await;
    settled_through(&handle, &database, task.id, "unseen").await;
    assert_eq!(settled.load(Ordering::SeqCst), 3);

    let _ = stop.send(true);
    dispatcher.await.unwrap();
}
