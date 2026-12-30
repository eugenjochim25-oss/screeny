// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The own-RPC backend of Solana chain access: every read and send through the user's configured RPC endpoints.
//!
//! The only file outside `chains/solana/rpc/` that obtains the process RPC
//! client; features that exist only with an own RPC obtain it through
//! [`own_rpc_client`].

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::sync::watch;

use super::facts::{
    account_control, decode_mint, AccountControl, Freshness, MintLookup, NetworkFacts,
};
use crate::chains::access::{self as chain_access, Capability};
use crate::chains::solana::rpc::{
    get_rpc_client, try_get_rpc_client, RpcClient, RpcClientMethods, SignatureInfo,
    TokenAccountInfo, TokenAccountsSnapshot, TransactionDetails,
};
use crate::chains::solana::settlement::{
    FinalizedTip, EXPIRY_BOUND_COMMITMENT, SOLANA_BLOCKHASH_VALIDITY_SLOTS,
};
use crate::chains::solana::solana_sdk::commitment_config::CommitmentLevel;
use crate::chains::solana::solana_sdk::hash::Hash;
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_sdk::signature::Signature;
use crate::chains::solana::solana_sdk::transaction::VersionedTransaction;
use crate::chains::solana::solana_transaction_status::{
    EncodedConfirmedTransactionWithStatusMeta, TransactionStatus,
};
use crate::chains::solana::swaps::presend::SenderTip;
use crate::chains::ChainId;
use crate::config::HeliusConfig;
use crate::helius::sender::{HeliusSenderClient, TIP_ACCOUNTS};
use crate::helius::service::HeliusCopyService;
use crate::logger::{self, LogTag};

/// Accounts read per `getMultipleAccounts` call.
const ACCOUNTS_PER_READ: usize = 50;

/// The settle loop's status cadence against an own RPC.
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long a send counts as young: a swap that lands within its first
/// seconds is reported on the next read.
const STATUS_POLL_FAST_WINDOW: Duration = Duration::from_secs(2);

/// How long a send keeps the medium cadence.
const STATUS_POLL_MEDIUM_WINDOW: Duration = Duration::from_secs(10);

/// How often the settle loop reads a signature's status, by the age of the
/// send.
///
/// A landed transaction is reported when the next status read sees it, so the
/// first seconds are polled tightly. The tightest step stays under ten reads
/// per second, the ceiling of Helius' free plan, which counts every RPC method
/// together. A transaction that has not landed after ten seconds is unlikely
/// to land soon and is polled at the plain cadence.
fn own_rpc_status_poll_interval(elapsed: Duration) -> Duration {
    if elapsed < STATUS_POLL_FAST_WINDOW {
        Duration::from_millis(150)
    } else if elapsed < STATUS_POLL_MEDIUM_WINDOW {
        Duration::from_millis(250)
    } else {
        STATUS_POLL_INTERVAL
    }
}

/// The process RPC client, for a feature that exists only with an own RPC.
/// `CapabilityUnavailable` when the access mode lacks `capability`.
pub fn own_rpc_client(capability: Capability) -> crate::chains::Result<&'static RpcClient> {
    chain_access::require(ChainId::Solana, capability)?;
    Ok(get_rpc_client())
}

/// The Sender client this process submits swaps through, built on first use
/// from the loaded configuration; `None` when the configuration names no
/// usable Sender. Built once: a changed key, region or tip takes effect on the
/// next start.
static SENDER: OnceLock<Option<HeliusSenderClient>> = OnceLock::new();

/// Keeps the Sender's warm loop alive for the life of the process.
static SENDER_WARM_STOP: OnceLock<watch::Sender<bool>> = OnceLock::new();

/// The tip a Sender submission carries for `config`, or why there is none.
fn sender_tip_for(config: Option<&HeliusConfig>) -> Result<SenderTip, String> {
    let config = config.ok_or_else(|| "the Helius configuration is not loaded".to_owned())?;
    if !config.is_runnable() {
        return Err("the Helius stack is off or has no key".to_owned());
    }
    let sender = HeliusCopyService::sender_config(config);
    sender.validate().map_err(|error| error.to_string())?;
    // One of the ten accounts, picked per transaction, as Sender's own
    // instructions do: a single hot account is what the spread avoids.
    let account = TIP_ACCOUNTS[usize::from(rand::random::<u8>()) % TIP_ACCOUNTS.len()];
    let account = Pubkey::from_str(account)
        .map_err(|_| "a Sender tip account does not parse".to_owned())?;
    Ok(SenderTip {
        account,
        lamports: sender.tip_lamports,
    })
}

/// The Sender client for a swap submission, or why there is none.
fn sender_client() -> Result<&'static HeliusSenderClient, String> {
    SENDER
        .get_or_init(|| {
            let config = crate::config::try_with_config(|config| config.helius.clone())?;
            if !config.is_runnable() {
                return None;
            }
            let sender = HeliusCopyService::sender_config(&config);
            if sender.validate().is_err() {
                return None;
            }
            let client = HeliusSenderClient::new(sender).ok()?;
            logger::info(
                LogTag::Swap,
                &format!(
                    "Helius Sender ready for swap submissions: region {}, tip {} lamports",
                    client.config().region,
                    client.config().tip_lamports
                ),
            );
            warm_sender(
                client.clone(),
                Duration::from_millis(config.sender_warm_interval_ms),
            );
            Some(client)
        })
        .as_ref()
        .ok_or_else(|| "the Helius Sender is not configured for this process".to_owned())
}

/// Keep the Sender's connection warm for the life of the process. Sender
/// closes idle connections, and a swap that arrives on a cold path pays the
/// handshake on its critical path.
fn warm_sender(client: HeliusSenderClient, warm_interval: Duration) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        logger::debug(
            LogTag::Swap,
            "The Helius Sender connection is not warmed: no Tokio runtime is running",
        );
        return;
    };
    let (stop, shutdown) = watch::channel(false);
    // The stop handle is kept for the life of the process and never signalled:
    // the warm loop ends with the runtime.
    let _ = SENDER_WARM_STOP.set(stop);
    runtime.spawn(client.warm_loop(warm_interval, shutdown));
}

/// Reads and sends through the user's own RPC endpoints.
pub struct OwnRpcBackend;

fn parse_pubkey(kind: &'static str, value: &str) -> crate::Result<Pubkey> {
    Pubkey::from_str(value).map_err(|_| {
        crate::chains::solana::Error::InvalidAddress {
            kind,
            value: value.to_owned(),
        }
        .into()
    })
}

impl OwnRpcBackend {
    /// The process RPC client, for the pre-send gate's simulate and send.
    pub fn client(&self) -> &'static RpcClient {
        get_rpc_client()
    }

    /// Whether the process RPC client is running. A caller that must not
    /// start it (and must never fail on an unstartable client) checks this
    /// first.
    pub fn started(&self) -> bool {
        try_get_rpc_client().is_some()
    }

    pub async fn sol_balance(&self, wallet: &str) -> crate::Result<f64> {
        get_rpc_client().get_sol_balance(wallet).await
    }

    pub async fn lamports_many(&self, addresses: &[Pubkey]) -> crate::Result<Vec<Option<u64>>> {
        let mut lamports = Vec::with_capacity(addresses.len());
        for chunk in addresses.chunks(ACCOUNTS_PER_READ) {
            let accounts = get_rpc_client().get_multiple_accounts(chunk).await?;
            lamports.extend(
                accounts
                    .into_iter()
                    .map(|account| Some(account.map_or(0, |account| account.lamports))),
            );
        }
        Ok(lamports)
    }

    pub async fn token_balance(&self, wallet: &str, mint: &str) -> crate::Result<u64> {
        get_rpc_client().get_token_balance(wallet, mint).await
    }

    pub async fn token_accounts(
        &self,
        owner: &Pubkey,
        _freshness: Freshness,
    ) -> crate::Result<TokenAccountsSnapshot> {
        get_rpc_client().get_token_accounts_snapshot(owner).await
    }

    pub async fn all_token_accounts(&self, owner: &str) -> crate::Result<Vec<TokenAccountInfo>> {
        get_rpc_client().get_all_token_accounts_str(owner).await
    }

    pub async fn associated_token_account(
        &self,
        wallet: &str,
        mint: &str,
    ) -> crate::Result<String> {
        get_rpc_client()
            .get_associated_token_account(wallet, mint)
            .await
    }

    pub async fn is_token_account_token_2022(&self, token_account: &str) -> crate::Result<bool> {
        get_rpc_client()
            .is_token_account_token_2022(token_account)
            .await
    }

    pub async fn account_exists(&self, address: &Pubkey) -> crate::Result<bool> {
        Ok(get_rpc_client().get_account(address).await?.is_some())
    }

    pub async fn wallet_signatures(
        &self,
        wallet: &Pubkey,
        limit: usize,
        before: Option<&str>,
        until: Option<&str>,
    ) -> crate::Result<Vec<SignatureInfo>> {
        get_rpc_client()
            .get_wallet_signatures_main_rpc(wallet, limit, before, until)
            .await
    }

    pub async fn transaction(
        &self,
        signature: &Signature,
    ) -> crate::Result<Option<EncodedConfirmedTransactionWithStatusMeta>> {
        get_rpc_client().get_transaction(signature).await
    }

    pub async fn transaction_details(
        &self,
        signature: &str,
        commitment: CommitmentLevel,
    ) -> crate::Result<TransactionDetails> {
        get_rpc_client()
            .get_transaction_details_with_commitment(signature, commitment)
            .await
    }

    pub async fn mints(
        &self,
        mints: &[String],
        with_metadata: bool,
    ) -> crate::Result<Vec<MintLookup>> {
        let keys = mints
            .iter()
            .map(|mint| parse_pubkey("mint", mint))
            .collect::<crate::Result<Vec<_>>>()?;
        let mut lookups = Vec::with_capacity(mints.len());
        for (chunk, names) in keys
            .chunks(ACCOUNTS_PER_READ)
            .zip(mints.chunks(ACCOUNTS_PER_READ))
        {
            let accounts = get_rpc_client().get_multiple_accounts(chunk).await?;
            lookups.extend(
                names
                    .iter()
                    .zip(accounts)
                    .map(|(mint, account)| match account {
                        Some(account) => decode_mint(mint, &account),
                        None => MintLookup::Absent,
                    }),
            );
        }

        if with_metadata {
            let metadata = self.token_metadata(&keys).await?;
            for (lookup, metadata) in lookups.iter_mut().zip(metadata) {
                if let MintLookup::Mint(facts) = lookup {
                    facts.metadata = metadata;
                }
            }
        }
        Ok(lookups)
    }

    /// The Metaplex metadata of each mint, `None` where it is absent or does
    /// not decode.
    async fn token_metadata(
        &self,
        mints: &[Pubkey],
    ) -> crate::Result<Vec<Option<super::TokenMetadata>>> {
        use crate::chains::solana::assets::metaplex::{decode_metadata_account, metadata_address};
        let pdas: Vec<Option<Pubkey>> = mints.iter().map(metadata_address).collect();
        let readable: Vec<Pubkey> = pdas.iter().flatten().copied().collect();
        let mut decoded: HashMap<Pubkey, super::TokenMetadata> = HashMap::new();
        for chunk in readable.chunks(ACCOUNTS_PER_READ) {
            let accounts = get_rpc_client().get_multiple_accounts(chunk).await?;
            for (pda, account) in chunk.iter().zip(accounts) {
                if let Some(metadata) =
                    account.and_then(|account| decode_metadata_account(&account.data))
                {
                    decoded.insert(*pda, metadata);
                }
            }
        }
        Ok(pdas
            .into_iter()
            .map(|pda| pda.and_then(|pda| decoded.remove(&pda)))
            .collect())
    }

    pub async fn account_controls(
        &self,
        addresses: &[String],
    ) -> crate::Result<HashMap<String, AccountControl>> {
        let keys: Vec<Pubkey> = addresses
            .iter()
            .filter_map(|address| Pubkey::from_str(address).ok())
            .collect();
        let mut controls = HashMap::new();
        for chunk in keys.chunks(ACCOUNTS_PER_READ) {
            let accounts = get_rpc_client().get_multiple_accounts(chunk).await?;
            for (key, account) in chunk.iter().zip(accounts) {
                if let Some(account) = account {
                    let program = account.owner.to_string();
                    controls.insert(key.to_string(), account_control(program, &account.data));
                }
            }
        }
        Ok(controls)
    }

    pub async fn network(&self) -> crate::Result<NetworkFacts> {
        let rpc = get_rpc_client();
        let (slot, confirmed_height) = rpc
            .get_slot_and_block_height(CommitmentLevel::Confirmed)
            .await?;
        let (_, finalized_height) = rpc
            .get_slot_and_block_height(CommitmentLevel::Finalized)
            .await?;
        let epoch = rpc.get_epoch().await?;
        Ok(NetworkFacts {
            slot,
            epoch,
            confirmed_height,
            finalized_height,
        })
    }

    pub async fn finalized_tip(&self) -> crate::Result<FinalizedTip> {
        crate::chains::solana::settlement::finalized_tip(get_rpc_client()).await
    }

    pub async fn expiry_bound(&self) -> crate::Result<u64> {
        let height = get_rpc_client()
            .get_block_height_with_commitment(EXPIRY_BOUND_COMMITMENT)
            .await?;
        Ok(height.saturating_add(SOLANA_BLOCKHASH_VALIDITY_SLOTS))
    }

    pub async fn epoch(&self) -> crate::Result<u64> {
        get_rpc_client().get_epoch().await
    }

    pub async fn rent_minimum(&self, data_len: usize) -> crate::Result<u64> {
        get_rpc_client()
            .get_minimum_balance_for_rent_exemption(data_len)
            .await
    }

    pub async fn latest_blockhash(&self) -> crate::Result<(Hash, u64)> {
        get_rpc_client()
            .get_latest_blockhash_with_commitment(CommitmentLevel::Confirmed)
            .await
    }

    pub async fn signature_statuses(
        &self,
        signatures: &[Signature],
    ) -> crate::Result<(u64, Vec<Option<TransactionStatus>>)> {
        get_rpc_client().get_signature_statuses(signatures).await
    }

    pub fn status_poll_interval(&self, elapsed: Duration) -> Duration {
        own_rpc_status_poll_interval(elapsed)
    }

    /// The tip a Sender submission through this backend carries, or why there
    /// is none: the Helius stack is off, has no key, or is configured with a
    /// tip the Sender would refuse.
    pub fn sender_tip(&self) -> Result<SenderTip, String> {
        sender_tip_for(crate::config::try_with_config(|config| config.helius.clone()).as_ref())
    }

    /// Hand signed bytes to the Sender and report the signature it answered
    /// with. One attempt: what a Sender that does not take the swap means is
    /// the caller's decision.
    pub async fn send_through_sender(
        &self,
        transaction: &VersionedTransaction,
    ) -> Result<Signature, String> {
        let answered = sender_client()?
            .send(transaction)
            .await
            .map_err(|error| error.to_string())?;
        Signature::from_str(&answered)
            .map_err(|_| "the Sender's answer is not a signature".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that never started its RPC client reports so without
    /// starting one, so a caller can skip a read instead of panicking on a
    /// client that cannot be built.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unstarted_client_is_reported_without_starting_it() {
        assert!(!OwnRpcBackend.started());
        assert!(try_get_rpc_client().is_none());
    }

    /// A swap carries a Sender tip only when the Helius stack is on, has a
    /// key and is configured with a tip the Sender accepts; the tip then goes
    /// to one of the Sender's own accounts.
    #[test]
    fn a_sender_tip_needs_an_enabled_stack_with_a_key_and_a_valid_tip() {
        let stack = |key: &str| HeliusConfig {
            enabled: true,
            api_key: key.to_owned(),
            ..HeliusConfig::default()
        };

        assert!(sender_tip_for(None).is_err(), "no configuration loaded");
        assert!(
            sender_tip_for(Some(&HeliusConfig::default())).is_err(),
            "the stack is off"
        );
        assert!(sender_tip_for(Some(&stack(""))).is_err(), "no key");
        let mut below_minimum = stack("key");
        below_minimum.sender_tip_lamports = 999_999;
        assert!(sender_tip_for(Some(&below_minimum)).is_err());

        let mut configured = stack("key");
        configured.sender_tip_lamports = 1_000_000;
        let tip = sender_tip_for(Some(&configured)).expect("a runnable stack with a valid tip");
        assert_eq!(tip.lamports, 1_000_000);
        assert!(TIP_ACCOUNTS.contains(&tip.account.to_string().as_str()));
    }

    /// A swap is reported when the next status read sees it, so the cadence is
    /// what turns a landed transaction into a reported one: tight while the
    /// send is young, easing off once a transaction that has not landed by
    /// then is unlikely to land soon.
    #[test]
    fn the_status_cadence_is_tight_while_a_send_is_young() {
        assert_eq!(
            own_rpc_status_poll_interval(Duration::ZERO),
            Duration::from_millis(150)
        );
        assert_eq!(
            own_rpc_status_poll_interval(Duration::from_millis(1_999)),
            Duration::from_millis(150)
        );
        assert_eq!(
            own_rpc_status_poll_interval(Duration::from_secs(2)),
            Duration::from_millis(250)
        );
        assert_eq!(
            own_rpc_status_poll_interval(Duration::from_millis(9_999)),
            Duration::from_millis(250)
        );
        assert_eq!(
            own_rpc_status_poll_interval(Duration::from_secs(10)),
            Duration::from_millis(500)
        );
        assert_eq!(
            OwnRpcBackend.status_poll_interval(Duration::from_millis(500)),
            Duration::from_millis(150)
        );
    }
}
