// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The rules for creating, changing, arming and deleting a perps copy task.
//!
//! Everything here is pure: the caller passes the existing tasks and the
//! configured ceilings, so every rule can be tested without a database.

use serde::{Deserialize, Serialize};

use crate::perps::book::NewTask;
use crate::perps::error::ControlError;
use crate::perps::types::PerpsTask;
use crate::trader::paper::{confirm_live, TradingMode};

/// The phrase a user has to type to move a task from paper to live.
pub const PERPS_LIVE_CONFIRMATION: &str = "ARM LIVE PERPS COPY";

pub const MAX_TASKS: usize = 20;
pub const MAX_NAME_CHARS: usize = 60;
pub const MAX_MARKET_CHARS: usize = 12;
pub const MIN_MARGIN_USDC: f64 = 10.0;
pub const MAX_MARGIN_USDC: f64 = 100_000.0;
pub const MAX_LEVERAGE: u32 = 20;
pub const MAX_SLIPPAGE: f64 = 0.05;
pub const MAX_CLOSE_SLIPPAGE: f64 = 0.10;
pub const MAX_MIN_SOURCE_NOTIONAL: f64 = 1_000_000.0;

pub const DEFAULT_COINS: [&str; 3] = ["BTC", "ETH", "SOL"];
pub const DEFAULT_MARGIN_USDC: f64 = 50.0;
pub const DEFAULT_MIN_SOURCE_NOTIONAL_USDC: f64 = 100.0;
pub const DEFAULT_SLIPPAGE: f64 = 0.003;
pub const DEFAULT_CLOSE_SLIPPAGE: f64 = 0.01;

/// The limits the configuration puts on every task.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ceiling {
    pub max_leverage: u32,
    pub total_margin_usdc: f64,
}

impl Default for Ceiling {
    fn default() -> Self {
        Self {
            max_leverage: MAX_LEVERAGE,
            total_margin_usdc: 300.0,
        }
    }
}

/// What a user asks for when creating a task. Slippage values are fractions
/// (0.003 is 0.3 %).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskInput {
    pub name: String,
    pub address: String,
    pub coins: Vec<String>,
    pub margin_per_trade_usdc: f64,
    pub max_leverage: u32,
    pub min_source_notional_usdc: f64,
    pub slippage_pct: f64,
    pub close_slippage_pct: f64,
}

impl Default for TaskInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            address: String::new(),
            coins: DEFAULT_COINS.iter().map(|coin| coin.to_string()).collect(),
            margin_per_trade_usdc: DEFAULT_MARGIN_USDC,
            max_leverage: MAX_LEVERAGE,
            min_source_notional_usdc: DEFAULT_MIN_SOURCE_NOTIONAL_USDC,
            slippage_pct: DEFAULT_SLIPPAGE,
            close_slippage_pct: DEFAULT_CLOSE_SLIPPAGE,
        }
    }
}

/// What a user asks to change. The mode is never part of a patch; it has its
/// own confirmed action.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskPatch {
    pub name: Option<String>,
    pub address: Option<String>,
    pub coins: Option<Vec<String>>,
    pub enabled: Option<bool>,
    pub margin_per_trade_usdc: Option<f64>,
    pub max_leverage: Option<u32>,
    pub min_source_notional_usdc: Option<f64>,
    pub slippage_pct: Option<f64>,
    pub close_slippage_pct: Option<f64>,
}

/// Something the caller should tell the user about a change that was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Warning {
    /// The task was paused while positions are open; they are not closed.
    OpenPositions,
}

impl Warning {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenPositions => "open_positions",
        }
    }
}

/// A validated change of an existing task.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub task: PerpsTask,
    pub warning: Option<Warning>,
}

/// A 0x address with exactly forty hexadecimal digits.
pub fn is_address(value: &str) -> bool {
    let Some(digits) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) else {
        return false;
    };
    digits.len() == 40 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn normalize_address(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

/// The first six and the last four characters, e.g. `0x1234…5678`.
pub fn short_address(address: &str) -> String {
    let chars: Vec<char> = address.chars().collect();
    if chars.len() <= 10 {
        return address.to_string();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// Trims and upper-cases the market names, drops empty entries and duplicates.
/// Only names of main-universe perpetuals pass: letters and digits, nothing
/// that could name a spot pair (`@1`) or another venue's market (`BTC:PERP`).
pub fn normalize_coins(coins: &[String]) -> Result<Vec<String>, ControlError> {
    let mut normalized: Vec<String> = Vec::new();
    for raw in coins {
        let coin = raw.trim().to_ascii_uppercase();
        if coin.is_empty() {
            continue;
        }
        if coin.chars().count() > MAX_MARKET_CHARS
            || !coin.chars().all(|character| character.is_ascii_alphanumeric())
        {
            return Err(ControlError::InvalidMarket(coin));
        }
        if !normalized.contains(&coin) {
            normalized.push(coin);
        }
    }
    if normalized.is_empty() {
        return Err(ControlError::NoMarkets);
    }
    Ok(normalized)
}

/// Checks a new task against every rule and returns it ready for the book.
/// A new task always starts enabled and in paper mode.
pub fn validate_new_task(
    input: TaskInput,
    existing: &[PerpsTask],
    ceiling: Ceiling,
) -> Result<NewTask, ControlError> {
    let address = normalize_address(&input.address);
    if !is_address(&address) {
        return Err(ControlError::InvalidAddress);
    }
    let name = clean_name(&input.name, &address)?;
    let coins = normalize_coins(&input.coins)?;
    check_margin(input.margin_per_trade_usdc, ceiling)?;
    check_leverage(input.max_leverage, ceiling)?;
    check_slippage(input.slippage_pct, input.close_slippage_pct)?;
    check_min_notional(input.min_source_notional_usdc)?;

    if existing.len() >= MAX_TASKS {
        return Err(ControlError::TaskLimit);
    }
    if existing
        .iter()
        .any(|task| task.address.eq_ignore_ascii_case(&address))
    {
        return Err(ControlError::DuplicateAddress);
    }

    Ok(NewTask {
        name,
        address,
        coins,
        enabled: true,
        mode: TradingMode::Paper,
        margin_per_trade_usdc: input.margin_per_trade_usdc,
        max_leverage: input.max_leverage,
        min_source_notional_usdc: input.min_source_notional_usdc,
        slippage_pct: input.slippage_pct,
        close_slippage_pct: input.close_slippage_pct,
    })
}

/// Applies a patch to a task and checks the result. While the task has open
/// positions its wallet and its markets are frozen.
pub fn validate_update(
    task: &PerpsTask,
    patch: TaskPatch,
    existing: &[PerpsTask],
    ceiling: Ceiling,
    open_positions: usize,
) -> Result<Update, ControlError> {
    let mut next = task.clone();

    if let Some(address) = patch.address.as_deref() {
        let address = normalize_address(address);
        if !is_address(&address) {
            return Err(ControlError::InvalidAddress);
        }
        next.address = address;
    }
    if let Some(name) = patch.name.as_deref() {
        next.name = clean_name(name, &next.address)?;
    }
    if let Some(coins) = patch.coins.as_deref() {
        next.coins = normalize_coins(coins)?;
    }
    if let Some(margin) = patch.margin_per_trade_usdc {
        check_margin(margin, ceiling)?;
        next.margin_per_trade_usdc = margin;
    }
    if let Some(leverage) = patch.max_leverage {
        check_leverage(leverage, ceiling)?;
        next.max_leverage = leverage;
    }
    if let Some(slippage) = patch.slippage_pct {
        check_slippage(slippage, next.close_slippage_pct)?;
        next.slippage_pct = slippage;
    }
    if let Some(slippage) = patch.close_slippage_pct {
        check_slippage(next.slippage_pct, slippage)?;
        next.close_slippage_pct = slippage;
    }
    if let Some(notional) = patch.min_source_notional_usdc {
        check_min_notional(notional)?;
        next.min_source_notional_usdc = notional;
    }
    if let Some(enabled) = patch.enabled {
        next.enabled = enabled;
    }

    if open_positions > 0 && (next.address != task.address || !same_coins(&next.coins, &task.coins))
    {
        return Err(ControlError::OpenPositions);
    }
    if existing
        .iter()
        .any(|other| other.id != task.id && other.address.eq_ignore_ascii_case(&next.address))
    {
        return Err(ControlError::DuplicateAddress);
    }

    let warning = (open_positions > 0 && patch.enabled == Some(false))
        .then_some(Warning::OpenPositions);
    Ok(Update {
        task: next,
        warning,
    })
}

/// Checks a mode change. Moving to live needs the confirmation phrase; moving back
/// to paper needs neither. Which markets other tasks watch plays no part: tasks
/// may share a market.
pub fn mode_change_allowed(
    task: &PerpsTask,
    requested: TradingMode,
    confirmation: Option<&str>,
    open_positions: usize,
) -> Result<TradingMode, ControlError> {
    if requested == task.mode {
        return Ok(requested);
    }
    if !task.enabled {
        return Err(ControlError::TaskPaused);
    }
    if open_positions > 0 {
        return Err(ControlError::OpenPositions);
    }
    confirm_live(task.mode, requested, confirmation, PERPS_LIVE_CONFIRMATION)
        .map_err(|_| ControlError::LiveConfirmationRequired)
}

/// A task with open positions is never deleted; a live task has to be paused
/// first, so that no armed task disappears by accident.
pub fn delete_allowed(task: &PerpsTask, open_positions: usize) -> Result<(), ControlError> {
    if open_positions > 0 {
        return Err(ControlError::OpenPositions);
    }
    if task.mode == TradingMode::Live && task.enabled {
        return Err(ControlError::TaskLive);
    }
    Ok(())
}

fn clean_name(raw: &str, address: &str) -> Result<String, ControlError> {
    let trimmed = raw.trim();
    let name = if trimmed.is_empty() {
        short_address(address)
    } else {
        trimmed.to_string()
    };
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ControlError::InvalidName);
    }
    Ok(name)
}

fn check_margin(margin: f64, ceiling: Ceiling) -> Result<(), ControlError> {
    let valid = margin.is_finite()
        && (MIN_MARGIN_USDC..=MAX_MARGIN_USDC).contains(&margin)
        && margin <= ceiling.total_margin_usdc;
    if valid {
        Ok(())
    } else {
        Err(ControlError::InvalidMargin)
    }
}

fn check_leverage(leverage: u32, ceiling: Ceiling) -> Result<(), ControlError> {
    if (1..=MAX_LEVERAGE).contains(&leverage) && leverage <= ceiling.max_leverage {
        Ok(())
    } else {
        Err(ControlError::InvalidLeverage)
    }
}

fn check_slippage(open: f64, close: f64) -> Result<(), ControlError> {
    let open_ok = open.is_finite() && open > 0.0 && open <= MAX_SLIPPAGE;
    let close_ok = close.is_finite() && close > 0.0 && close <= MAX_CLOSE_SLIPPAGE;
    if open_ok && close_ok {
        Ok(())
    } else {
        Err(ControlError::InvalidSlippage)
    }
}

fn check_min_notional(notional: f64) -> Result<(), ControlError> {
    if notional.is_finite() && (0.0..=MAX_MIN_SOURCE_NOTIONAL).contains(&notional) {
        Ok(())
    } else {
        Err(ControlError::InvalidMinNotional)
    }
}

fn same_coins(left: &[String], right: &[String]) -> bool {
    let mut left: Vec<&str> = left.iter().map(String::as_str).collect();
    let mut right: Vec<&str> = right.iter().map(String::as_str).collect();
    left.sort_unstable();
    right.sort_unstable();
    left == right
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trader::paper::TradingMode;

    const ADDRESS: &str = "0x1234567890abcdef1234567890abcdef12345678";
    const OTHER_ADDRESS: &str = "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd";
    const THIRD_ADDRESS: &str = "0x00000000000000000000000000000000000000ff";

    fn ceiling() -> Ceiling {
        Ceiling {
            max_leverage: 20,
            total_margin_usdc: 300.0,
        }
    }

    fn input() -> TaskInput {
        TaskInput {
            name: "top trader".to_string(),
            address: ADDRESS.to_string(),
            coins: vec!["BTC".to_string(), "ETH".to_string(), "SOL".to_string()],
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
        }
    }

    fn task(id: i64, address: &str, coins: &[&str], mode: TradingMode, enabled: bool) -> PerpsTask {
        PerpsTask {
            id,
            name: format!("task {id}"),
            address: address.to_string(),
            coins: coins.iter().map(|coin| coin.to_string()).collect(),
            enabled,
            mode,
            margin_per_trade_usdc: 50.0,
            max_leverage: 20,
            min_source_notional_usdc: 100.0,
            slippage_pct: 0.003,
            close_slippage_pct: 0.01,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn an_address_is_0x_and_forty_hex_digits() {
        assert!(is_address(ADDRESS));
        assert!(is_address(&ADDRESS.to_uppercase().replace("0X", "0x")));
        assert!(is_address(OTHER_ADDRESS));
        assert!(!is_address(""));
        assert!(!is_address(&ADDRESS[2..]), "the prefix is required");
        assert!(!is_address(&ADDRESS[..41]), "39 digits are one too few");
        assert!(!is_address(&format!("{ADDRESS}0")), "41 digits are one too many");
        assert!(!is_address(&ADDRESS.replace('1', "g")), "g is not a hex digit");
        assert!(!is_address(&format!(" {ADDRESS}")), "surrounding space is not part of it");
    }

    #[test]
    fn a_new_task_is_normalised_and_starts_enabled_in_paper_mode() {
        let mut raw = input();
        raw.name = "  top trader  ".to_string();
        raw.address = ADDRESS.to_uppercase().replace("0X", "0x");
        raw.coins = vec![
            " btc ".to_string(),
            "ETH".to_string(),
            "Btc".to_string(),
            "sol".to_string(),
        ];

        let created = validate_new_task(raw, &[], ceiling()).expect("the task is valid");

        assert_eq!(created.name, "top trader");
        assert_eq!(created.address, ADDRESS);
        assert_eq!(created.coins, ["BTC", "ETH", "SOL"]);
        assert!(created.enabled);
        assert_eq!(created.mode, TradingMode::Paper);
        assert_eq!(created.margin_per_trade_usdc, 50.0);
        assert_eq!(created.max_leverage, 20);
        assert_eq!(created.min_source_notional_usdc, 100.0);
        assert_eq!(created.slippage_pct, 0.003);
        assert_eq!(created.close_slippage_pct, 0.01);
    }

    #[test]
    fn an_empty_name_becomes_the_short_form_of_the_address() {
        let mut raw = input();
        raw.name = "   ".to_string();

        let created = validate_new_task(raw, &[], ceiling()).expect("the task is valid");

        assert_eq!(created.name, short_address(ADDRESS));
        assert_eq!(created.name, "0x1234…5678");
    }

    #[test]
    fn a_name_longer_than_sixty_characters_is_refused() {
        let mut raw = input();
        raw.name = "x".repeat(61);
        assert_eq!(
            validate_new_task(raw.clone(), &[], ceiling()),
            Err(ControlError::InvalidName)
        );
        raw.name = "x".repeat(60);
        assert!(validate_new_task(raw, &[], ceiling()).is_ok());
    }

    #[test]
    fn an_address_that_is_not_a_wallet_is_refused() {
        for address in [
            "",
            "1234567890abcdef1234567890abcdef12345678",
            "0x1234",
            "0xZZ34567890abcdef1234567890abcdef12345678",
            "0x1234567890abcdef1234567890abcdef1234567g",
        ] {
            let mut raw = input();
            raw.address = address.to_string();
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidAddress),
                "{address:?}"
            );
        }
    }

    #[test]
    fn a_task_without_markets_is_refused() {
        for coins in [vec![], vec!["".to_string()], vec!["  ".to_string()]] {
            let mut raw = input();
            raw.coins = coins;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::NoMarkets)
            );
        }
    }

    #[test]
    fn a_market_outside_the_main_universe_is_refused() {
        for coin in ["BTC:PERP", "@1", "BTC-PERP", "BTC ETH", "BTC/USDC", "BTC.P"] {
            let mut raw = input();
            raw.coins = vec!["BTC".to_string(), coin.to_string()];
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidMarket(coin.to_string())),
                "{coin:?}"
            );
        }
    }

    #[test]
    fn a_market_name_is_limited_to_twelve_characters() {
        let mut raw = input();
        raw.coins = vec!["A".repeat(13)];
        assert_eq!(
            validate_new_task(raw.clone(), &[], ceiling()),
            Err(ControlError::InvalidMarket("A".repeat(13)))
        );
        raw.coins = vec!["A".repeat(12)];
        assert!(validate_new_task(raw, &[], ceiling()).is_ok());
    }

    #[test]
    fn a_margin_outside_its_limits_is_refused() {
        for margin in [0.0, -5.0, 9.99, f64::NAN, f64::INFINITY, 100_001.0, 300.01] {
            let mut raw = input();
            raw.margin_per_trade_usdc = margin;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidMargin),
                "{margin}"
            );
        }
    }

    #[test]
    fn a_leverage_outside_one_to_twenty_is_refused() {
        for leverage in [0, 21, 100] {
            let mut raw = input();
            raw.max_leverage = leverage;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidLeverage),
                "{leverage}"
            );
        }

        let lower = Ceiling {
            max_leverage: 10,
            total_margin_usdc: 300.0,
        };
        let mut raw = input();
        raw.max_leverage = 11;
        assert_eq!(
            validate_new_task(raw.clone(), &[], lower),
            Err(ControlError::InvalidLeverage)
        );
        raw.max_leverage = 10;
        assert!(validate_new_task(raw, &[], lower).is_ok());
    }

    #[test]
    fn a_slippage_cap_outside_its_range_is_refused() {
        for slippage in [0.0, -0.001, 0.0501, f64::NAN] {
            let mut raw = input();
            raw.slippage_pct = slippage;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidSlippage),
                "open {slippage}"
            );
        }
        for slippage in [0.0, -0.001, 0.1001, f64::NAN] {
            let mut raw = input();
            raw.close_slippage_pct = slippage;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidSlippage),
                "close {slippage}"
            );
        }
    }

    #[test]
    fn a_minimum_source_size_outside_its_range_is_refused() {
        for notional in [-1.0, f64::NAN, f64::INFINITY, 1_000_001.0] {
            let mut raw = input();
            raw.min_source_notional_usdc = notional;
            assert_eq!(
                validate_new_task(raw, &[], ceiling()),
                Err(ControlError::InvalidMinNotional),
                "{notional}"
            );
        }
    }

    #[test]
    fn a_second_task_for_the_same_wallet_is_refused_whatever_its_case() {
        let existing = [task(1, &ADDRESS.to_uppercase().replace("0X", "0x"), &["BTC"], TradingMode::Paper, true)];
        assert_eq!(
            validate_new_task(input(), &existing, ceiling()),
            Err(ControlError::DuplicateAddress)
        );
    }

    #[test]
    fn a_market_watched_by_another_paper_task_is_free_for_a_new_task() {
        let existing = [task(1, OTHER_ADDRESS, &["BTC", "SOL"], TradingMode::Paper, true)];
        let mut raw = input();
        raw.coins = vec!["ETH".to_string(), "sol".to_string()];
        let created = validate_new_task(raw, &existing, ceiling()).expect("the market is free");
        assert_eq!(created.coins, ["ETH", "SOL"]);
    }

    #[test]
    fn a_market_watched_by_a_live_task_is_free_for_a_new_paper_task() {
        let existing = [task(1, OTHER_ADDRESS, &["BTC", "ETH", "SOL"], TradingMode::Live, true)];
        assert!(validate_new_task(input(), &existing, ceiling()).is_ok());
    }

    #[test]
    fn the_task_limit_is_enforced() {
        let existing: Vec<PerpsTask> = (0..MAX_TASKS)
            .map(|index| {
                task(
                    index as i64 + 1,
                    &format!("0x{index:040x}"),
                    &["BTC"],
                    TradingMode::Paper,
                    true,
                )
            })
            .collect();
        assert_eq!(
            validate_new_task(input(), &existing, ceiling()),
            Err(ControlError::TaskLimit)
        );
    }

    #[test]
    fn an_update_changes_only_the_fields_it_carries() {
        let existing = task(7, ADDRESS, &["BTC", "ETH"], TradingMode::Paper, true);
        let patch = TaskPatch {
            name: Some("  renamed ".to_string()),
            max_leverage: Some(5),
            margin_per_trade_usdc: Some(75.0),
            ..TaskPatch::default()
        };

        let update = validate_update(&existing, patch, std::slice::from_ref(&existing), ceiling(), 0)
            .expect("the update is valid");

        assert_eq!(update.task.id, 7);
        assert_eq!(update.task.name, "renamed");
        assert_eq!(update.task.max_leverage, 5);
        assert_eq!(update.task.margin_per_trade_usdc, 75.0);
        assert_eq!(update.task.address, ADDRESS);
        assert_eq!(update.task.coins, ["BTC", "ETH"]);
        assert!(update.task.enabled);
        assert_eq!(update.task.mode, TradingMode::Paper);
        assert_eq!(update.task.created_at_ms, existing.created_at_ms);
        assert_eq!(update.warning, None);
    }

    #[test]
    fn an_empty_patch_changes_nothing() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Live, false);
        let update = validate_update(
            &existing,
            TaskPatch::default(),
            std::slice::from_ref(&existing),
            ceiling(),
            0,
        )
        .expect("an empty patch is valid");
        assert_eq!(update.task, existing);
        assert_eq!(update.warning, None);
    }

    #[test]
    fn an_update_is_validated_like_a_new_task() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        let others = [
            existing.clone(),
            task(8, OTHER_ADDRESS, &["SOL"], TradingMode::Paper, true),
        ];

        let bad_address = TaskPatch {
            address: Some("0x1234".to_string()),
            ..TaskPatch::default()
        };
        assert_eq!(
            validate_update(&existing, bad_address, &others, ceiling(), 0),
            Err(ControlError::InvalidAddress)
        );

        let taken_address = TaskPatch {
            address: Some(OTHER_ADDRESS.to_string()),
            ..TaskPatch::default()
        };
        assert_eq!(
            validate_update(&existing, taken_address, &others, ceiling(), 0),
            Err(ControlError::DuplicateAddress)
        );

        let shared_market = TaskPatch {
            coins: Some(vec!["SOL".to_string()]),
            ..TaskPatch::default()
        };
        let update = validate_update(&existing, shared_market, &others, ceiling(), 0)
            .expect("a market another task watches is free");
        assert_eq!(update.task.coins, ["SOL"]);

        let bad_leverage = TaskPatch {
            max_leverage: Some(21),
            ..TaskPatch::default()
        };
        assert_eq!(
            validate_update(&existing, bad_leverage, &others, ceiling(), 0),
            Err(ControlError::InvalidLeverage)
        );
    }

    #[test]
    fn a_task_may_keep_its_own_address_and_markets() {
        let existing = task(7, ADDRESS, &["BTC", "ETH"], TradingMode::Paper, true);
        let patch = TaskPatch {
            address: Some(ADDRESS.to_uppercase().replace("0X", "0x")),
            coins: Some(vec!["eth".to_string(), "BTC".to_string()]),
            ..TaskPatch::default()
        };
        let update = validate_update(&existing, patch, std::slice::from_ref(&existing), ceiling(), 0)
            .expect("the update is valid");
        assert_eq!(update.task.address, ADDRESS);
        assert_eq!(update.task.coins, ["ETH", "BTC"]);
    }

    #[test]
    fn the_address_and_markets_of_a_task_with_open_positions_are_frozen() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        let others = [existing.clone()];

        let address = TaskPatch {
            address: Some(THIRD_ADDRESS.to_string()),
            ..TaskPatch::default()
        };
        assert_eq!(
            validate_update(&existing, address, &others, ceiling(), 1),
            Err(ControlError::OpenPositions)
        );

        let coins = TaskPatch {
            coins: Some(vec!["ETH".to_string()]),
            ..TaskPatch::default()
        };
        assert_eq!(
            validate_update(&existing, coins, &others, ceiling(), 1),
            Err(ControlError::OpenPositions)
        );

        let margin = TaskPatch {
            margin_per_trade_usdc: Some(80.0),
            ..TaskPatch::default()
        };
        assert!(validate_update(&existing, margin, &others, ceiling(), 1).is_ok());
    }

    #[test]
    fn pausing_a_task_with_open_positions_is_allowed_and_warns() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        let patch = TaskPatch {
            enabled: Some(false),
            ..TaskPatch::default()
        };

        let update = validate_update(&existing, patch.clone(), std::slice::from_ref(&existing), ceiling(), 2)
            .expect("pausing is allowed");
        assert!(!update.task.enabled);
        assert_eq!(update.warning, Some(Warning::OpenPositions));

        let without = validate_update(&existing, patch, std::slice::from_ref(&existing), ceiling(), 0)
            .expect("pausing is allowed");
        assert_eq!(without.warning, None);
    }

    #[test]
    fn arming_live_needs_the_confirmation_phrase() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        for confirmation in [None, Some(""), Some("arm live perps copy"), Some("ARM LIVE COPY TRADING")] {
            assert_eq!(
                mode_change_allowed(&existing, TradingMode::Live, confirmation, 0),
                Err(ControlError::LiveConfirmationRequired),
                "{confirmation:?}"
            );
        }
        assert_eq!(
            mode_change_allowed(&existing, TradingMode::Live, Some(PERPS_LIVE_CONFIRMATION), 0),
            Ok(TradingMode::Live)
        );
    }

    #[test]
    fn a_paused_task_cannot_change_its_mode() {
        let existing = task(7, ADDRESS, &["BTC"], TradingMode::Paper, false);
        assert_eq!(
            mode_change_allowed(&existing, TradingMode::Live, Some(PERPS_LIVE_CONFIRMATION), 0),
            Err(ControlError::TaskPaused)
        );
        assert_eq!(
            mode_change_allowed(&existing, TradingMode::Paper, None, 0),
            Ok(TradingMode::Paper),
            "staying in the mode is not a change"
        );
    }

    #[test]
    fn a_task_with_open_positions_cannot_change_its_mode() {
        let paper = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        assert_eq!(
            mode_change_allowed(&paper, TradingMode::Live, Some(PERPS_LIVE_CONFIRMATION), 1),
            Err(ControlError::OpenPositions)
        );

        let live = task(7, ADDRESS, &["BTC"], TradingMode::Live, true);
        assert_eq!(
            mode_change_allowed(&live, TradingMode::Paper, None, 1),
            Err(ControlError::OpenPositions)
        );
    }

    #[test]
    fn returning_to_paper_needs_no_confirmation() {
        let live = task(7, ADDRESS, &["BTC"], TradingMode::Live, true);
        assert_eq!(
            mode_change_allowed(&live, TradingMode::Paper, None, 0),
            Ok(TradingMode::Paper)
        );
    }

    #[test]
    fn a_live_task_must_be_paused_and_flat_before_it_is_deleted() {
        let live = task(7, ADDRESS, &["BTC"], TradingMode::Live, true);
        assert_eq!(delete_allowed(&live, 0), Err(ControlError::TaskLive));
        assert_eq!(delete_allowed(&live, 1), Err(ControlError::OpenPositions));

        let paused = task(7, ADDRESS, &["BTC"], TradingMode::Live, false);
        assert_eq!(delete_allowed(&paused, 1), Err(ControlError::OpenPositions));
        assert_eq!(delete_allowed(&paused, 0), Ok(()));

        let paper = task(7, ADDRESS, &["BTC"], TradingMode::Paper, true);
        assert_eq!(delete_allowed(&paper, 0), Ok(()));
    }
}
