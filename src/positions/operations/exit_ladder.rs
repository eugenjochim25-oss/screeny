// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The exit slippage ladder shared by full and partial exits: quote and sell at
//! each rung in turn, and send again only when the last attempt provably sold
//! nothing.

use std::future::Future;
use std::time::Duration;

use crate::logger::{self, LogTag};
use crate::swaps::{
    failed_swap, not_submitted_reason, program_error, FailedSwap, NotSubmittedReason, Quote,
    SwapResult,
};

/// The venue a graduated token's closed bonding curve is excluded as.
const CLOSED_CURVE_VENUE: &str = "Pump.fun Amm";

/// How an exit ladder ended.
#[derive(Debug)]
pub(super) enum ExitSwap {
    /// A rung's swap confirmed.
    Executed(SwapResult),
    /// A swap reached the chain or may still land: record and verify
    /// `signature`, and never sell again in its place.
    Submitted(String),
    /// Nothing was sold. `not_submitted` says why the last attempt stopped
    /// before it was sent, when it did.
    Failed {
        detail: String,
        not_submitted: Option<NotSubmittedReason>,
    },
    /// The last send failed and nothing proves it sold nothing: no signature
    /// to verify, and no proof that the share is still held.
    Unresolved { detail: String },
}

/// The Pump.fun program's error for a trade against a bonding curve that has
/// completed and migrated.
const BONDING_CURVE_COMPLETE: u32 = 0x1787;

/// Whether a swap failed on a graduated token's closed bonding curve, which
/// the same trade routed around that venue can still fill.
fn closed_bonding_curve(error: &crate::Error) -> bool {
    program_error(error) == Some(BONDING_CURVE_COMPLETE)
}

/// Run the exit ladder over `steps` (slippage percentages).
///
/// `quote` prices the exit at a slippage with optional excluded venues, and
/// `execute_quote` sends a quote. After a failed send the ladder reads
/// [`failed_swap`]: a signature that may still land ends it as
/// [`ExitSwap::Submitted`], a failure that cannot prove it sold nothing ends it
/// as [`ExitSwap::Unresolved`], and only a failure that provably sold nothing
/// moves on to another send. A partial exit re-sent after an unproven failure
/// would sell the same share twice while the position books one.
///
/// `rung_backoff` is the pause before the next rung: the caller picks the short
/// mirror pause for a sell that races the target's own exit and the ordinary rung
/// pause for every other exit. Every rung re-quotes and builds a new
/// transaction, so each retry carries a fresh blockhash.
pub(super) async fn run_exit_ladder<Q, QF, X, XF>(
    exit: &str,
    symbol: &str,
    steps: &[f64],
    rung_backoff: Duration,
    mut quote: Q,
    mut execute_quote: X,
) -> ExitSwap
where
    Q: FnMut(f64, Option<Vec<String>>) -> QF,
    QF: Future<Output = crate::Result<Quote>>,
    X: FnMut(Quote) -> XF,
    XF: Future<Output = crate::Result<SwapResult>>,
{
    let mut detail = format!("{exit} swap failed");
    let mut not_submitted = None;

    for (index, slippage) in steps.iter().copied().enumerate() {
        let rung = format!("step {} ({slippage}%)", index + 1);
        // The pause is the wait before the next rung, so the last rung never
        // pays it: nothing follows, and the caller is waiting for the answer.
        let another_rung_follows = index + 1 < steps.len();
        let rung_quote = match quote(slippage, None).await {
            Ok(rung_quote) => rung_quote,
            Err(e) => {
                detail = format!("Quote failed at {rung}: {e}");
                not_submitted = None;
                if another_rung_follows {
                    super::backoff_after(&e, rung_backoff).await;
                }
                continue;
            }
        };

        let error = match execute_quote(rung_quote).await {
            Ok(result) => return ExitSwap::Executed(result),
            Err(error) => error,
        };
        match failed_swap(&error) {
            FailedSwap::Reconcile { signature } => {
                logger::warning(
                    LogTag::Positions,
                    &format!(
                        "{exit} swap {signature} for {symbol} may still land - not selling again; verification will settle it"
                    ),
                );
                return ExitSwap::Submitted(signature);
            }
            FailedSwap::Unresolved => {
                logger::error(
                    LogTag::Positions,
                    &format!(
                        "{exit} swap for {symbol} failed at {rung}, and nothing proves it sold nothing - not selling again: {error}"
                    ),
                );
                return ExitSwap::Unresolved {
                    detail: format!("{exit} swap failed at {rung}: {error}"),
                };
            }
            FailedSwap::Resendable => {}
        }

        if closed_bonding_curve(&error) {
            logger::warning(
                LogTag::Positions,
                &format!(
                    "Pump.fun bonding curve error for {symbol}, retrying the {exit} without {CLOSED_CURVE_VENUE}"
                ),
            );
            let routed_around =
                match quote(slippage, Some(vec![CLOSED_CURVE_VENUE.to_owned()])).await {
                    Ok(routed_around) => routed_around,
                    Err(e) => {
                        detail = format!(
                            "Retry without {CLOSED_CURVE_VENUE} also failed (quote) at {rung}: {e}"
                        );
                        not_submitted = None;
                        continue;
                    }
                };
            let retry_error = match execute_quote(routed_around).await {
                Ok(result) => return ExitSwap::Executed(result),
                Err(retry_error) => retry_error,
            };
            match failed_swap(&retry_error) {
                FailedSwap::Reconcile { signature } => return ExitSwap::Submitted(signature),
                FailedSwap::Unresolved => {
                    return ExitSwap::Unresolved {
                        detail: format!(
                            "Retry without {CLOSED_CURVE_VENUE} failed at {rung}: {retry_error}"
                        ),
                    }
                }
                FailedSwap::Resendable => {
                    detail = format!(
                        "Retry without {CLOSED_CURVE_VENUE} failed at {rung}: {retry_error}"
                    );
                    not_submitted = not_submitted_reason(&retry_error);
                    continue;
                }
            }
        }

        detail = format!("{exit} swap failed at {rung}: {error}");
        not_submitted = not_submitted_reason(&error);
        if another_rung_follows {
            super::backoff_after(&error, rung_backoff).await;
        }
    }

    ExitSwap::Failed {
        detail,
        not_submitted,
    }
}

#[cfg(test)]
mod tests {
    use super::super::MIRROR_RUNG_BACKOFF;
    use super::*;
    use crate::chains::ExecutionFailure;
    use crate::swaps::{SwapExecutionError, SwapMode, SwapResult};
    use std::sync::Mutex;

    const STEPS: [f64; 3] = [3.0, 10.0, 25.0];

    fn quote_at(slippage: f64) -> Quote {
        Quote {
            chain: crate::chains::ChainId::Solana,
            router_id: "jupiter".to_owned(),
            router_name: "Jupiter".to_owned(),
            input_mint: "TokenMint1111111111111111111111111111111111".to_owned(),
            output_mint: "So11111111111111111111111111111111111111112".to_owned(),
            input_amount: 1_000u64.into(),
            output_amount: 900u64.into(),
            minimum_output_amount: 850u64.into(),
            price_impact_pct: 0.1,
            platform_fee_lamports: None,
            estimated_network_fee_lamports: None,
            slippage_bps: (slippage * 100.0) as u16,
            route_plan: "test".to_owned(),
            swap_mode: SwapMode::ExactIn,
            wallet_address: "Wallet111111111111111111111111111111111111".to_owned(),
            exclude_dexes: None,
            execution_data: Vec::new(),
        }
    }

    /// Runs the ladder with every send failing as `fail` and returns the
    /// outcome with the quotes that were sent, as (slippage bps, exclusions).
    async fn ladder(
        fail: impl Fn() -> crate::Error,
    ) -> (ExitSwap, Vec<(u16, Option<Vec<String>>)>) {
        let sent = Mutex::new(Vec::new());
        let outcome = run_exit_ladder(
            "Partial exit",
            "TEST",
            &STEPS,
            super::super::SLIPPAGE_RUNG_BACKOFF,
            |slippage, exclude_dexes| {
                let mut quote = quote_at(slippage);
                quote.exclude_dexes = exclude_dexes;
                async move { Ok(quote) }
            },
            |quote: Quote| {
                sent.lock()
                    .unwrap()
                    .push((quote.slippage_bps, quote.exclude_dexes));
                let error = fail();
                async move { Err(error) }
            },
        )
        .await;
        (outcome, sent.into_inner().unwrap())
    }

    /// A send that failed without proving it sold nothing is the last send:
    /// another rung would sell the same share a second time.
    #[tokio::test(start_paused = true)]
    async fn an_unproven_failure_stops_the_ladder_after_one_send() {
        let (outcome, sent) = ladder(|| {
            crate::Error::Rpc(crate::rpc::RpcError::Network {
                message: "connection reset during sendTransaction".to_owned(),
                is_timeout: true,
            })
        })
        .await;
        assert_eq!(sent.len(), 1);
        assert!(matches!(outcome, ExitSwap::Unresolved { .. }));
    }

    /// A send error that carries no signature and is not a provable refusal is
    /// the last send too: nothing shows whether the share was sold.
    #[tokio::test(start_paused = true)]
    async fn a_send_error_with_no_signature_ends_the_ladder_unresolved_after_one_send() {
        let (outcome, sent) = ladder(|| {
            crate::Error::Rpc(crate::rpc::RpcError::Network {
                message: "broken pipe while sending the transaction".to_owned(),
                is_timeout: false,
            })
        })
        .await;
        assert_eq!(sent.len(), 1);
        assert!(matches!(outcome, ExitSwap::Unresolved { .. }));
    }

    /// A signature that may still land is handed back to be verified, never
    /// sold again.
    #[tokio::test(start_paused = true)]
    async fn a_swap_that_may_still_land_is_submitted_not_resold() {
        let (outcome, sent) = ladder(|| {
            crate::Error::Solana(crate::chains::solana::Error::Execution(
                ExecutionFailure::ConfirmationTimeout {
                    reference: "sig".to_owned(),
                    waited_ms: 60_000,
                },
            ))
        })
        .await;
        assert_eq!(sent.len(), 1);
        assert!(matches!(outcome, ExitSwap::Submitted(signature) if signature == "sig"));
    }

    /// Only a failure that provably sold nothing climbs the ladder: a refusal
    /// before the send, and a sell the chain reverted at `Confirmed` (the usual
    /// slippage miss the ladder exists for).
    #[tokio::test(start_paused = true)]
    async fn a_provably_unsold_failure_climbs_every_rung() {
        let (outcome, sent) = ladder(|| {
            crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                router: "Jupiter".to_owned(),
                reason: NotSubmittedReason::SimulationFailed {
                    detail: "slippage".to_owned(),
                },
            })
        })
        .await;
        assert_eq!(
            sent.iter().map(|(bps, _)| *bps).collect::<Vec<_>>(),
            vec![300, 1000, 2500]
        );
        assert!(matches!(
            outcome,
            ExitSwap::Failed {
                not_submitted: Some(NotSubmittedReason::SimulationFailed { .. }),
                ..
            }
        ));

        let (_, sent) = ladder(|| {
            crate::Error::Solana(crate::chains::solana::Error::Execution(
                ExecutionFailure::Reverted {
                    reference: "sig".to_owned(),
                    detail: "custom program error: 0x1771".to_owned(),
                },
            ))
        })
        .await;
        assert_eq!(sent.len(), 3);
    }

    /// A refusal raised before anything was signed (a force stop, a missing
    /// router, a signing key that did not load, a quote that cannot be executed)
    /// ends the ladder as a failure that carries its reason, never as unresolved.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_before_signing_ends_failed_and_never_unresolved() {
        let reasons = [
            NotSubmittedReason::Halted,
            NotSubmittedReason::RouterUnavailable {
                detail: "router jupiter is not registered".to_owned(),
            },
            NotSubmittedReason::SignerUnavailable {
                detail: "no wallet is configured".to_owned(),
            },
            NotSubmittedReason::QuoteUnusable {
                detail: "the quote came from another router".to_owned(),
            },
            NotSubmittedReason::ServicePaused {
                detail: "sign in to use chain access through the service".to_owned(),
            },
        ];
        for reason in reasons {
            let (outcome, _) = ladder(|| {
                crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                    router: "Jupiter".to_owned(),
                    reason: reason.clone(),
                })
            })
            .await;
            assert!(
                matches!(
                    outcome,
                    ExitSwap::Failed {
                        not_submitted: Some(_),
                        ..
                    }
                ),
                "{reason}: {outcome:?}"
            );
        }
    }

    /// A closed bonding curve is routed around once per rung, and only after
    /// the curve's own failure proved nothing was sold.
    #[tokio::test(start_paused = true)]
    async fn a_closed_curve_is_routed_around_only_after_a_provable_refusal() {
        let (_, sent) = ladder(|| {
            crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                router: "Jupiter".to_owned(),
                reason: NotSubmittedReason::SimulationFailed {
                    detail: "custom program error: 0x1787".to_owned(),
                },
            })
        })
        .await;
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[1].1, Some(vec![CLOSED_CURVE_VENUE.to_owned()]));

        let (_, sent) = ladder(|| {
            crate::Error::Rpc(crate::rpc::RpcError::Other(
                "custom program error: 0x1787".to_owned(),
            ))
        })
        .await;
        assert_eq!(
            sent.len(),
            1,
            "an unproven curve failure is not routed around"
        );
    }

    /// The closed curve is read from the program error a provable failure
    /// carries, in either form a node reports it, and never from other numbers
    /// in the failure's text.
    #[tokio::test(start_paused = true)]
    async fn a_closed_curve_is_read_from_the_program_error_alone() {
        let closed: [fn() -> crate::Error; 3] = [
            || {
                crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                    router: "Jupiter".to_owned(),
                    reason: NotSubmittedReason::SimulationFailed {
                        detail: r#"{"InstructionError":[2,{"Custom":6023}]}"#.to_owned(),
                    },
                })
            },
            || {
                crate::Error::Solana(crate::chains::solana::Error::DirectSwap(
                    crate::chains::solana::swaps::direct::DirectSwapError::SimulationRejected {
                        detail: "Error processing Instruction 2: custom program error: 0x1787"
                            .to_owned(),
                        logs: Vec::new(),
                    },
                ))
            },
            || {
                crate::Error::Solana(crate::chains::solana::Error::Execution(
                    ExecutionFailure::Reverted {
                        reference: "sig".to_owned(),
                        detail: "Error processing Instruction 2: custom program error: 0x1787"
                            .to_owned(),
                    },
                ))
            },
        ];
        for fail in closed {
            let (_, sent) = ladder(fail).await;
            assert_eq!(sent[1].1, Some(vec![CLOSED_CURVE_VENUE.to_owned()]));
        }

        let other: [fn() -> crate::Error; 2] = [
            || {
                crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                    router: "Jupiter".to_owned(),
                    reason: NotSubmittedReason::SimulationFailed {
                        detail: "insufficient lamports 60230, need 6023".to_owned(),
                    },
                })
            },
            || {
                crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                    router: "Jupiter".to_owned(),
                    reason: NotSubmittedReason::SimulationFailed {
                        detail: "custom program error: 0x1771 at slot 6023".to_owned(),
                    },
                })
            },
        ];
        for fail in other {
            let (_, sent) = ladder(fail).await;
            assert!(
                sent.iter().all(|(_, excluded)| excluded.is_none()),
                "another failure is taken for a closed curve"
            );
        }
    }

    /// A mirrored sell that the chain reverted for slippage is sent again at once
    /// at the next rung, and the higher slippage fills it: the initial send plus two
    /// immediate retries are the whole ladder, and the wait between them is the
    /// short mirror pause, not the ordinary rung pause.
    #[tokio::test(start_paused = true)]
    async fn a_mirrored_sell_reverted_for_slippage_is_retried_higher_and_fills() {
        let sent = Mutex::new(Vec::new());
        let started = tokio::time::Instant::now();
        let outcome = run_exit_ladder(
            "Exit",
            "TEST",
            &[1.0, 6.0, 11.0],
            MIRROR_RUNG_BACKOFF,
            |slippage, exclude_dexes| {
                let mut quote = quote_at(slippage);
                quote.exclude_dexes = exclude_dexes;
                async move { Ok(quote) }
            },
            |quote: Quote| {
                let attempt = {
                    let mut sent = sent.lock().unwrap();
                    sent.push(quote.slippage_bps);
                    sent.len()
                };
                async move {
                    if attempt == 1 {
                        Err(crate::Error::Solana(
                            crate::chains::solana::Error::Execution(ExecutionFailure::Reverted {
                                reference: "sig".to_owned(),
                                detail: "custom program error: 0x1771".to_owned(),
                            }),
                        ))
                    } else {
                        Ok(SwapResult {
                            success: true,
                            router_id: quote.router_id.clone(),
                            router_name: quote.router_name.clone(),
                            transaction_signature: "sig".to_owned(),
                            input_amount: quote.input_amount,
                            output_amount: quote.output_amount,
                            price_impact_pct: quote.price_impact_pct,
                            fee_lamports: 0,
                            execution_time_ms: 1,
                            effective_price_sol: None,
                        })
                    }
                }
            },
        )
        .await;

        assert_eq!(sent.into_inner().unwrap(), vec![100, 600]);
        assert_eq!(
            started.elapsed(),
            MIRROR_RUNG_BACKOFF,
            "the retry waits the short mirror pause, not the ordinary rung pause"
        );
        assert!(matches!(outcome, ExitSwap::Executed(result) if result.success));
    }

    /// The pause before a rung is only paid when a rung follows: after the last
    /// failed rung the ladder answers at once.
    #[tokio::test(start_paused = true)]
    async fn the_ladder_does_not_pause_after_its_last_rung() {
        let started = tokio::time::Instant::now();
        let (outcome, sent) = ladder(|| {
            crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                router: "Jupiter".to_owned(),
                reason: NotSubmittedReason::SimulationFailed {
                    detail: "slippage".to_owned(),
                },
            })
        })
        .await;
        assert_eq!(sent.len(), 3);
        assert!(matches!(outcome, ExitSwap::Failed { .. }));
        assert_eq!(
            started.elapsed(),
            2 * super::super::SLIPPAGE_RUNG_BACKOFF,
            "three failed rungs pause twice, not three times"
        );
    }

    /// The same holds for a quote that failed: nothing follows the last rung,
    /// so nothing waits for it.
    #[tokio::test(start_paused = true)]
    async fn a_failed_quote_at_the_last_rung_does_not_pause_either() {
        let started = tokio::time::Instant::now();
        let quoted = Mutex::new(Vec::new());
        let outcome = run_exit_ladder(
            "Exit",
            "TEST",
            &STEPS,
            super::super::SLIPPAGE_RUNG_BACKOFF,
            |slippage, _exclude_dexes| {
                quoted.lock().unwrap().push(slippage);
                async {
                    Err(crate::Error::Swaps(SwapExecutionError::NotSubmitted {
                        router: "Jupiter".to_owned(),
                        reason: NotSubmittedReason::RouterUnavailable {
                            detail: "no route".to_owned(),
                        },
                    }))
                }
            },
            |_quote: Quote| async {
                Err::<SwapResult, crate::Error>(crate::Error::Swaps(
                    SwapExecutionError::NotSubmitted {
                        router: "Jupiter".to_owned(),
                        reason: NotSubmittedReason::Halted,
                    },
                ))
            },
        )
        .await;
        assert_eq!(quoted.into_inner().unwrap(), vec![3.0, 10.0, 25.0]);
        assert!(
            matches!(&outcome, ExitSwap::Failed { detail, .. } if detail.starts_with("Quote failed at step 3")),
            "{outcome:?}"
        );
        assert_eq!(
            started.elapsed(),
            2 * super::super::SLIPPAGE_RUNG_BACKOFF,
            "three failed quotes pause twice, not three times"
        );
    }
}
