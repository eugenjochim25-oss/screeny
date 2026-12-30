// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The failure vocabulary of the perps module.
//!
//! Every error the module raises is declared here, beside the other errors of the
//! module rather than in the file that happens to raise it.

use super::control::MAX_NAME_CHARS;

/// What went wrong on the way to or back from the exchange. Every text is already
/// freed of addresses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    #[error("the exchange could not be reached: {0}")]
    Transport(String),
    #[error("the exchange answered with HTTP {code}: {body}")]
    Status { code: u16, body: String },
    #[error("the exchange answer could not be read: {0}")]
    Body(String),
}

/// Why a task was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("the name is longer than {MAX_NAME_CHARS} characters")]
    InvalidName,
    #[error("the address is not a 0x wallet address")]
    InvalidAddress,
    #[error("no market was selected")]
    NoMarkets,
    #[error("the market is not a main-universe perpetual")]
    InvalidMarket(String),
    #[error("the margin per trade is outside its limits")]
    InvalidMargin,
    #[error("the leverage is outside its limits")]
    InvalidLeverage,
    #[error("the minimum source size is outside its limits")]
    InvalidMinNotional,
    #[error("the slippage cap is outside its limits")]
    InvalidSlippage,
    #[error("a task for this wallet already exists")]
    DuplicateAddress,
    #[error("the task limit is reached")]
    TaskLimit,
    #[error("arming live needs the confirmation phrase")]
    LiveConfirmationRequired,
    #[error("the task is paused")]
    TaskPaused,
    #[error("the task still has open positions")]
    OpenPositions,
    #[error("a live task must be paused before it is deleted")]
    TaskLive,
}

/// Why a key or a signature was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignerError {
    #[error("the key must be 0x followed by 64 hexadecimal digits")]
    Format,
    #[error("the key is not a valid secp256k1 private key")]
    Key,
    #[error("the action could not be signed")]
    Sign,
}
