// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! The Axiom router's multi-hop swaps, read from the wire and rebuilt natively.
//!
//! The DEV wallets buy through the router's `multi_hop_swap`: one instruction
//! that walks two to four pump.fun AMM venues, starting in wrapped SOL and
//! ending in the token. No aggregator quotes the token, so a copy cannot be
//! routed; the route itself is the quote, and the copy is the same instruction
//! with our own wallet in place of the trader's.
//!
//! The account list of that instruction, measured on the DEV wallets'
//! transactions of 2026-12-08 and 2026-12-09:
//!
//! ```text
//! … the router's own accounts …
//! the trader            (signer)
//! 16 accounts           pump.fun AMM's fixed list, `multi_hop_swap`
//! 5 accounts per hop    base mint, quote mint, venue, vault, vault
//! 9 accounts            the router's trailer
//! ```
//!
//! `(base, quote)` is each venue's own order, not the direction of the trade: a
//! buy runs quote → base (`hop[i].base == hop[i+1].quote`), a sell runs
//! base → quote. Wrapped SOL sits at exactly one end, which is what tells the
//! two apart.

use std::str::FromStr;
use std::sync::OnceLock;

use crate::chains::solana::constants::{
    AXIOM_ROUTER_PROGRAM_ID, PUMP_FUN_AMM_PROGRAM_ID, PUMP_FUN_LEGACY_PROGRAM_ID, SOL_MINT,
};
use crate::chains::solana::solana_sdk::instruction::{AccountMeta, Instruction};
use crate::chains::solana::solana_sdk::pubkey::Pubkey;
use crate::chains::solana::solana_system_interface::instruction as system_instruction;
use crate::chains::solana::spl_associated_token_account::{
    get_associated_token_address_with_program_id, instruction::create_associated_token_account_idempotent,
};
use crate::chains::solana::{spl_token, spl_token_2022};

/// The accounts pump.fun's AMM names in front of the hops.
const FIXED: usize = 16;
/// The accounts the router appends behind the hops.
const TRAILER: usize = 9;
/// The accounts one hop names.
const PER_HOP: usize = 5;
/// The fewest hops a copy is built for.
pub const MIN_HOPS: usize = 2;
/// The most hops a copy is built for. Five hops do not fit a packet, and
/// nothing beyond four was ever seen.
pub const MAX_HOPS: usize = 4;

/// The lookup tables a copy may be built around, best first.
///
/// A copy of a route names more accounts than a packet holds as static keys,
/// so its message loads the pump.fun constants from a table. Any active table
/// that holds them will do; these are the ones that make a copy of four hops
/// fit, measured on 2026-12-09. A table is public and append-only, so naming
/// a table here costs nothing and gives nothing away.
pub const TABLES: [&str; 2] = [
    "Gn3DJUzkAnRpiA8uJgCiYGpgvfjenJr8oS2r9cE199Tb",
    "74kACmzivEKeAZMNKrWUvcHMy9Mh2h2fzp2ffEThWedo",
];

/// Pump's separate fee programme, which owns both fee configuration accounts.
const FEE_PROGRAM_ID: &str = "pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ";

/// The discriminator of pump.fun AMM's `multi_hop_swap`.
const MULTI_HOP_SWAP: [u8; 8] = [0x2b, 0x64, 0x49, 0x13, 0xe9, 0xf6, 0x6f, 0x94];

/// One venue on the route, with the two mints in the venue's own order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hop {
    /// The venue's base mint.
    pub base_mint: Pubkey,
    /// The venue's quote mint.
    pub quote_mint: Pubkey,
    /// The pool or bonding curve.
    pub venue: Pubkey,
    /// The venue's account for the base mint.
    pub vault_a: Pubkey,
    /// The venue's account for the quote mint.
    pub vault_b: Pubkey,
}

/// A route the copy path can rebuild for its own wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiHopRoute {
    /// The venues, in the order they are traded.
    pub hops: Vec<Hop>,
    /// The account the AMM collects its buyback fee in.
    pub buyback_recipient: Pubkey,
    /// The token programme that owns the bought mint.
    pub token_program: Pubkey,
}

impl MultiHopRoute {
    /// The token a buy of this route ends in.
    pub fn target(&self) -> Pubkey {
        self.hops
            .last()
            .map(|hop| hop.base_mint)
            .expect("a route has at least two hops")
    }

    /// Our own account for wrapped SOL.
    pub fn wsol_account(user: &Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(user, &keys().wsol, &keys().token)
    }

    /// Our own account for the bought token.
    pub fn output_account(&self, user: &Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(user, &self.target(), &self.token_program)
    }

    /// The AMM's own `multi_hop_swap` for our wallet: the route's venues in
    /// the route's order, paid from our wrapped SOL account.
    pub fn swap_instruction(
        &self,
        user: &Pubkey,
        wsol_account: &Pubkey,
        output_account: &Pubkey,
        amount_in: u64,
        min_amount_out: u64,
    ) -> Instruction {
        let keys = keys();
        let mut accounts = vec![
            AccountMeta::new(*user, true),
            AccountMeta::new(*wsol_account, false),
            AccountMeta::new(*output_account, false),
            AccountMeta::new_readonly(keys.amm_global_config, false),
            AccountMeta::new_readonly(keys.amm_fee_config, false),
            AccountMeta::new(user_volume_accumulator(user), false),
            AccountMeta::new(self.buyback_recipient, false),
            AccountMeta::new_readonly(keys.token, false),
            AccountMeta::new_readonly(keys.token_2022, false),
            AccountMeta::new_readonly(keys.system, false),
            AccountMeta::new_readonly(keys.amm_event_authority, false),
            AccountMeta::new_readonly(keys.amm, false),
            AccountMeta::new_readonly(keys.legacy, false),
            AccountMeta::new_readonly(keys.legacy_global, false),
            AccountMeta::new_readonly(keys.legacy_fee_config, false),
            AccountMeta::new_readonly(keys.legacy_event_authority, false),
        ];
        for hop in &self.hops {
            accounts.push(AccountMeta::new_readonly(hop.base_mint, false));
            accounts.push(AccountMeta::new_readonly(hop.quote_mint, false));
            accounts.push(AccountMeta::new(hop.venue, false));
            accounts.push(AccountMeta::new(hop.vault_a, false));
            accounts.push(AccountMeta::new(hop.vault_b, false));
        }
        let mut data = MULTI_HOP_SWAP.to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        Instruction {
            program_id: keys.amm,
            accounts,
            data,
        }
    }

    /// Everything a copy buy sends between the budget instructions and the
    /// tip: both token accounts created if missing, the SOL wrapped, the swap.
    ///
    /// No quote exists for a route no aggregator knows, so the swap asks for
    /// at least one unit of the token: the copy takes whatever the route pays
    /// at the moment it lands.
    pub fn buy_instructions(&self, user: &Pubkey, spend: u64) -> Vec<Instruction> {
        let keys = keys();
        let wsol_account = Self::wsol_account(user);
        let output_account = self.output_account(user);
        vec![
            create_associated_token_account_idempotent(user, user, &keys.wsol, &keys.token),
            create_associated_token_account_idempotent(
                user,
                user,
                &self.target(),
                &self.token_program,
            ),
            system_instruction::transfer(user, &wsol_account, spend),
            spl_token::instruction::sync_native(&keys.token, &wsol_account)
                .expect("sync_native builds for a token account"),
            self.swap_instruction(user, &wsol_account, &output_account, spend, 1),
        ]
    }
}

/// What the account list of a router swap instruction is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chain {
    /// A buy the copy path can rebuild.
    Buy(MultiHopRoute),
    /// A multi-hop swap the copy path does not rebuild, with the reason.
    Unsupported(String),
    /// Not a multi-hop swap.
    NotAChain,
}

/// The programme and configuration accounts of the route, derived once.
struct Keys {
    router: Pubkey,
    wsol: Pubkey,
    token: Pubkey,
    token_2022: Pubkey,
    system: Pubkey,
    amm: Pubkey,
    amm_global_config: Pubkey,
    amm_fee_config: Pubkey,
    amm_event_authority: Pubkey,
    legacy: Pubkey,
    legacy_global: Pubkey,
    legacy_fee_config: Pubkey,
    legacy_event_authority: Pubkey,
}

static KEYS: OnceLock<Keys> = OnceLock::new();

fn keys() -> &'static Keys {
    KEYS.get_or_init(|| {
        let key = |text: &str| Pubkey::from_str(text).expect("a programme id constant is valid");
        let amm = key(PUMP_FUN_AMM_PROGRAM_ID);
        let legacy = key(PUMP_FUN_LEGACY_PROGRAM_ID);
        let fee_program = key(FEE_PROGRAM_ID);
        Keys {
            router: key(AXIOM_ROUTER_PROGRAM_ID),
            wsol: key(SOL_MINT),
            token: spl_token::id(),
            token_2022: spl_token_2022::id(),
            system: crate::chains::solana::solana_system_interface::program::id(),
            amm_global_config: Pubkey::find_program_address(&[b"global_config"], &amm).0,
            amm_fee_config: Pubkey::find_program_address(
                &[b"fee_config", amm.as_ref()],
                &fee_program,
            )
            .0,
            amm_event_authority: Pubkey::find_program_address(&[b"__event_authority"], &amm).0,
            legacy_global: Pubkey::find_program_address(&[b"global"], &legacy).0,
            legacy_fee_config: Pubkey::find_program_address(
                &[b"fee_config", legacy.as_ref()],
                &fee_program,
            )
            .0,
            legacy_event_authority: Pubkey::find_program_address(&[b"__event_authority"], &legacy)
                .0,
            amm,
            legacy,
        }
    })
}

/// The AMM's per-trader volume account, which the copy needs as its own.
pub fn user_volume_accumulator(user: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"user_volume_accumulator", user.as_ref()], &keys().amm).0
}

/// Where the trader's account list of fixed AMM accounts starts: behind the
/// trader, wherever the router put its own accounts.
fn block_start(accounts: &[Pubkey], trader: &Pubkey) -> Option<usize> {
    let keys = keys();
    let fixed = &keys.amm_global_config;
    let fee = &keys.amm_fee_config;
    let event = &keys.amm_event_authority;
    let legacy = &keys.legacy;
    let legacy_global = &keys.legacy_global;
    let legacy_fee = &keys.legacy_fee_config;
    let legacy_event = &keys.legacy_event_authority;
    (0..accounts.len()).find(|index| {
        let at = |offset: usize| accounts.get(index + offset);
        at(0) == Some(trader)
            && at(3) == Some(fixed)
            && at(4) == Some(fee)
            && at(7) == Some(&keys.token)
            && at(8) == Some(&keys.token_2022)
            && at(9) == Some(&keys.system)
            && at(10) == Some(event)
            && at(11) == Some(&keys.amm)
            && at(12) == Some(legacy)
            && at(13) == Some(legacy_global)
            && at(14) == Some(legacy_fee)
            && at(15) == Some(legacy_event)
    })
}

/// Read the account list of a router swap instruction.
///
/// `trader` is the wallet whose trade the instruction is. Only the keys are
/// read: no account is fetched, so this costs nothing on the hot path.
pub fn read(accounts: &[Pubkey], trader: &Pubkey) -> Chain {
    let keys = keys();
    let Some(start) = block_start(accounts, trader) else {
        return Chain::NotAChain;
    };
    let fixed = &accounts[start..start + FIXED];
    let rest = &accounts[start + FIXED..];
    if rest.len() < TRAILER + PER_HOP * MIN_HOPS
        || !(rest.len() - TRAILER).is_multiple_of(PER_HOP)
    {
        return Chain::NotAChain;
    }
    let (hop_accounts, trailer) = rest.split_at(rest.len() - TRAILER);
    if trailer[0] != keys.router || trailer[1] != keys.token || trailer[3] != keys.router {
        return Chain::NotAChain;
    }

    let hop_count = hop_accounts.len() / PER_HOP;
    if !(MIN_HOPS..=MAX_HOPS).contains(&hop_count) {
        return Chain::Unsupported(format!(
            "the route has {hop_count} hops, and a copy is built for {MIN_HOPS} to {MAX_HOPS}"
        ));
    }
    if fixed[1] == fixed[2] {
        return Chain::Unsupported("the trader pays itself".to_owned());
    }
    let hops: Vec<Hop> = hop_accounts
        .as_chunks::<PER_HOP>()
        .0
        .iter()
        .map(|hop| Hop {
            base_mint: hop[0],
            quote_mint: hop[1],
            venue: hop[2],
            vault_a: hop[3],
            vault_b: hop[4],
        })
        .collect();
    for hop in &hops {
        let distinct = [
            hop.base_mint,
            hop.quote_mint,
            hop.venue,
            hop.vault_a,
            hop.vault_b,
        ];
        if distinct.iter().enumerate().any(|(index, key)| {
            distinct[..index].contains(key) || fixed.contains(key) || *key == *trader
        }) {
            return Chain::Unsupported("a hop names one account twice".to_owned());
        }
    }

    // Wrapped SOL at exactly one end of the route says which way it runs: a buy
    // pays the first hop's quote, a sell is paid the last hop's quote.
    let first_quoted_in_wsol = hops[0].quote_mint == keys.wsol;
    let last_quoted_in_wsol = hops[hop_count - 1].quote_mint == keys.wsol;
    let wsol_as_base = hops.iter().any(|hop| hop.base_mint == keys.wsol);
    let sells = match (first_quoted_in_wsol, last_quoted_in_wsol) {
        (true, false) => false,
        (false, true) => true,
        _ => {
            return Chain::Unsupported(
                "wrapped SOL is not at exactly one end of the route".to_owned(),
            )
        }
    };
    if wsol_as_base {
        return Chain::Unsupported(
            "wrapped SOL is not at exactly one end of the route".to_owned(),
        );
    }
    if sells {
        // base → quote: the trader sells the first hop's base mint for SOL.
        if !hops
            .windows(2)
            .all(|pair| pair[0].quote_mint == pair[1].base_mint)
        {
            return Chain::Unsupported("the hops of the sell do not chain".to_owned());
        }
        return Chain::Unsupported("the route sells".to_owned());
    }
    if !hops
        .windows(2)
        .all(|pair| pair[0].base_mint == pair[1].quote_mint)
    {
        return Chain::Unsupported("the hops of the buy do not chain".to_owned());
    }

    // The bought token is only as good as the account it is paid into: the
    // trader's output account says which token programme owns the mint, and a
    // copy must derive its own account the same way.
    let target = hops[hop_count - 1].base_mint;
    let token_program = if fixed[2]
        == get_associated_token_address_with_program_id(trader, &target, &keys.token_2022)
    {
        keys.token_2022
    } else if fixed[2] == get_associated_token_address_with_program_id(trader, &target, &keys.token)
    {
        keys.token
    } else {
        return Chain::Unsupported(
            "the trader's output account is neither associated token account of the token"
                .to_owned(),
        );
    };
    if target == *trader || fixed.contains(&target) || super::decoder::is_known_program(&target) {
        return Chain::Unsupported("the route ends in something that is no token".to_owned());
    }

    Chain::Buy(MultiHopRoute {
        hops,
        buyback_recipient: fixed[6],
        token_program,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chains::solana::solana_sdk::address_lookup_table::state::AddressLookupTable;
    use crate::chains::solana::solana_sdk::message::VersionedMessage;
    use crate::chains::solana::spl_associated_token_account::ID as ATA_PROGRAM;
    use crate::helius::frame;

    /// What pump.fun's AMM answers to its `multi_hop_swap` instruction.
    const SWAP: [u8; 8] = [0x2b, 0x64, 0x49, 0x13, 0xe9, 0xf6, 0x6f, 0x94];

    /// The accounts of the router's swap instruction in a real wire, and
    /// whether the message declares each of them writable.
    fn swap_accounts(wire: &[u8]) -> (Vec<Pubkey>, Vec<bool>) {
        let transaction = frame::decode_wire(wire).expect("the v1 wire decodes");
        let VersionedMessage::Legacy(message) = transaction.message else {
            panic!("a v1 wire is presented as a legacy message");
        };
        let swap = message.instructions.get(1).expect("the swap instruction");
        let accounts = swap
            .accounts
            .iter()
            .map(|index| message.account_keys[*index as usize])
            .collect();
        let writable = swap
            .accounts
            .iter()
            .map(|index| message.is_maybe_writable(*index as usize, None))
            .collect();
        (accounts, writable)
    }

    fn fee_payer(wire: &[u8]) -> Pubkey {
        frame::decode_wire(wire)
            .expect("the v1 wire decodes")
            .message
            .static_account_keys()[0]
    }

    fn ata(user: &Pubkey, mint: &Pubkey, program: &Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(user, mint, program)
    }

    /// A route that buys: wrapped SOL pays the first hop's quote, and every
    /// hop's base pays the next hop's quote.
    fn buy_hops(count: usize) -> Vec<(Pubkey, Pubkey)> {
        let mints: Vec<Pubkey> = (0..count).map(|_| Pubkey::new_unique()).collect();
        (0..count)
            .map(|index| {
                (
                    mints[index],
                    if index == 0 {
                        keys().wsol
                    } else {
                        mints[index - 1]
                    },
                )
            })
            .collect()
    }

    /// The same route the other way round: the first hop's base is sold, every
    /// hop's quote is the next hop's base, and wrapped SOL is the last quote.
    fn sell_hops(count: usize) -> Vec<(Pubkey, Pubkey)> {
        let mints: Vec<Pubkey> = (0..count).map(|_| Pubkey::new_unique()).collect();
        (0..count)
            .map(|index| {
                (
                    mints[index],
                    if index + 1 == count {
                        keys().wsol
                    } else {
                        mints[index + 1]
                    },
                )
            })
            .collect()
    }

    /// An account list in the shape the router sends: its own accounts, the
    /// trader's, the AMM's fixed list, the hops and the trailer.
    fn chain(trader: Pubkey, hops: &[(Pubkey, Pubkey)], output: Pubkey) -> Vec<Pubkey> {
        let k = keys();
        let wsol_account = ata(&trader, &k.wsol, &k.token);
        let mut accounts = vec![
            wsol_account,
            trader,
            Pubkey::new_unique(),
            k.system,
            k.router,
            k.amm,
        ];
        accounts.extend([
            trader,
            wsol_account,
            output,
            k.amm_global_config,
            k.amm_fee_config,
            user_volume_accumulator(&trader),
            Pubkey::new_unique(),
            k.token,
            k.token_2022,
            k.system,
            k.amm_event_authority,
            k.amm,
            k.legacy,
            k.legacy_global,
            k.legacy_fee_config,
            k.legacy_event_authority,
        ]);
        for (base, quote) in hops {
            accounts.extend([
                *base,
                *quote,
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                Pubkey::new_unique(),
            ]);
        }
        accounts.extend([
            k.router,
            k.token,
            wsol_account,
            k.router,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            k.router,
            k.router,
            k.router,
        ]);
        accounts
    }

    fn buy_route(trader: Pubkey, hops: &[(Pubkey, Pubkey)]) -> (Vec<Pubkey>, MultiHopRoute) {
        let output = ata(&trader, &hops[hops.len() - 1].0, &keys().token_2022);
        let accounts = chain(trader, hops, output);
        let result = read(&accounts, &trader);
        let Chain::Buy(route) = result else {
            panic!("a buy, got {result:?}");
        };
        (accounts, route)
    }

    fn keys_of(instruction: &Instruction) -> Vec<Pubkey> {
        instruction
            .accounts
            .iter()
            .map(|meta| meta.pubkey)
            .collect()
    }

    #[test]
    fn a_buy_reads_its_hops_in_order() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(3);
        let (accounts, route) = buy_route(trader, &hops);

        assert_eq!(route.hops.len(), 3);
        assert_eq!(route.hops[0].quote_mint, keys().wsol);
        assert_eq!(route.target(), hops[2].0);
        assert_eq!(route.token_program, keys().token_2022);
        assert_eq!(route.buyback_recipient, accounts[6 + 6]);
        assert_eq!(route.hops[1].base_mint, hops[1].0);
        assert_eq!(route.hops[1].quote_mint, hops[0].0);
        assert_eq!(route.hops[1].venue, accounts[6 + FIXED + PER_HOP + 2]);
        assert_eq!(route.hops[1].vault_a, accounts[6 + FIXED + PER_HOP + 3]);
        assert_eq!(route.hops[1].vault_b, accounts[6 + FIXED + PER_HOP + 4]);
    }

    #[test]
    fn the_trader_may_sit_anywhere_in_front_of_the_fixed_accounts() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let (mut accounts, _) = buy_route(trader, &hops);
        let block = accounts.split_off(6);
        let mut moved = accounts;
        moved.extend([Pubkey::new_unique(), Pubkey::new_unique()]);
        moved.extend(block);

        assert!(matches!(read(&moved, &trader), Chain::Buy(_)));
    }

    #[test]
    fn a_route_that_sells_is_not_a_buy() {
        let trader = Pubkey::new_unique();
        let hops = sell_hops(3);
        let output = ata(&trader, &hops[0].0, &keys().token_2022);
        let accounts = chain(trader, &hops, output);

        let result = read(&accounts, &trader);
        assert!(
            matches!(&result, Chain::Unsupported(reason) if reason.contains("sells")),
            "{result:?}"
        );
    }

    #[test]
    fn hops_that_do_not_chain_are_not_a_buy() {
        let trader = Pubkey::new_unique();
        let mut hops = buy_hops(3);
        hops[1].1 = Pubkey::new_unique();
        let output = ata(&trader, &hops[2].0, &keys().token_2022);
        let accounts = chain(trader, &hops, output);

        assert!(matches!(
            read(&accounts, &trader),
            Chain::Unsupported(reason) if reason.contains("do not chain")
        ));
    }

    #[test]
    fn wrapped_sol_in_the_middle_of_a_route_is_not_a_buy() {
        let trader = Pubkey::new_unique();
        let mints: Vec<Pubkey> = (0..3).map(|_| Pubkey::new_unique()).collect();
        let hops = [
            (mints[0], keys().wsol),
            (keys().wsol, mints[1]),
            (mints[2], mints[1]),
        ];
        let output = ata(&trader, &mints[2], &keys().token_2022);
        let accounts = chain(trader, &hops, output);

        assert!(matches!(read(&accounts, &trader), Chain::Unsupported(_)));
    }

    #[test]
    fn a_route_of_five_hops_is_not_rebuilt() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(5);
        let output = ata(&trader, &hops[4].0, &keys().token_2022);
        let accounts = chain(trader, &hops, output);

        assert!(matches!(
            read(&accounts, &trader),
            Chain::Unsupported(reason) if reason.contains("5 hops")
        ));
    }

    #[test]
    fn a_list_with_a_single_hop_is_no_chain() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(1);
        let output = ata(&trader, &hops[0].0, &keys().token_2022);
        let accounts = chain(trader, &hops, output);

        assert_eq!(read(&accounts, &trader), Chain::NotAChain);
    }

    #[test]
    fn a_buy_into_an_account_that_is_no_associated_token_account_is_not_rebuilt() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let accounts = chain(trader, &hops, Pubkey::new_unique());

        assert!(matches!(read(&accounts, &trader), Chain::Unsupported(_)));
    }

    #[test]
    fn a_buy_into_a_legacy_token_account_names_the_legacy_programme() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let output = ata(&trader, &hops[1].0, &keys().token);
        let accounts = chain(trader, &hops, output);

        let result = read(&accounts, &trader);
        let Chain::Buy(route) = result else {
            panic!("a buy, got {result:?}");
        };
        assert_eq!(route.token_program, keys().token);
    }

    #[test]
    fn a_hop_that_names_one_account_twice_is_not_rebuilt() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let (mut accounts, _) = buy_route(trader, &hops);
        let hop = 6 + FIXED + PER_HOP;
        accounts[hop + 3] = accounts[hop + 4];

        assert!(matches!(read(&accounts, &trader), Chain::Unsupported(_)));
    }

    #[test]
    fn a_trader_who_pays_himself_is_not_rebuilt() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let (mut accounts, _) = buy_route(trader, &hops);
        accounts[6 + 2] = accounts[6 + 1];

        assert!(matches!(read(&accounts, &trader), Chain::Unsupported(_)));
    }

    #[test]
    fn an_account_list_without_the_amm_block_is_no_chain() {
        let trader = Pubkey::new_unique();
        let mut accounts: Vec<Pubkey> = (0..46).map(|_| Pubkey::new_unique()).collect();
        accounts[1] = trader;

        assert_eq!(read(&accounts, &trader), Chain::NotAChain);
    }

    #[test]
    fn a_chain_whose_trailer_is_another_programme_is_no_chain() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(2);
        let (mut accounts, _) = buy_route(trader, &hops);
        let last = accounts.len() - 1;
        accounts[last - 8] = Pubkey::new_unique();

        assert_eq!(read(&accounts, &trader), Chain::NotAChain);
    }

    #[test]
    fn the_copy_swap_names_the_same_accounts_as_the_traders_own() {
        for (wire, hop_count) in [
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-1.bin")
                    .as_slice(),
                3,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-2.bin")
                    .as_slice(),
                3,
            ),
            (
                include_bytes!("../../tests/fixtures/helius/axiom-multihop-v1-buy-3.bin")
                    .as_slice(),
                4,
            ),
        ] {
            let (accounts, writable) = swap_accounts(wire);
            let trader = fee_payer(wire);
            let result = read(&accounts, &trader);
            let Chain::Buy(route) = result else {
                panic!("a buy, got {result:?}");
            };
            let block = accounts.len() - TRAILER - PER_HOP * hop_count - FIXED;
            assert_eq!(block, 6, "the AMM block starts behind the router's accounts");

            let wsol_account = MultiHopRoute::wsol_account(&trader);
            let output = route.output_account(&trader);
            let copy = route.swap_instruction(&trader, &wsol_account, &output, 5_000_000, 1);

            assert_eq!(copy.program_id, keys().amm);
            assert_eq!(copy.accounts.len(), FIXED + PER_HOP * hop_count);
            for (index, meta) in copy.accounts.iter().enumerate() {
                let target = accounts[block + index];
                match index {
                    0 => {
                        assert_eq!(meta.pubkey, trader);
                        assert!(meta.is_signer && meta.is_writable);
                    }
                    1 => assert_eq!(meta.pubkey, wsol_account),
                    2 => assert_eq!(meta.pubkey, output),
                    5 => assert_eq!(meta.pubkey, user_volume_accumulator(&trader)),
                    _ => assert_eq!(meta.pubkey, target, "account {index}"),
                }
                if index != 0 {
                    assert!(!meta.is_signer, "account {index} signs");
                }
                if index > 2 {
                    assert_eq!(
                        meta.is_writable, writable[block + index],
                        "writability of account {index}"
                    );
                }
            }
            assert!(copy.accounts[1].is_writable && copy.accounts[2].is_writable);

            let mut data = SWAP.to_vec();
            data.extend_from_slice(&5_000_000u64.to_le_bytes());
            data.extend_from_slice(&1u64.to_le_bytes());
            assert_eq!(copy.data, data);
        }
    }

    #[test]
    fn our_accounts_are_the_associated_token_accounts_of_our_wallet() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(3);
        let (_, route) = buy_route(trader, &hops);

        assert_eq!(
            MultiHopRoute::wsol_account(&trader),
            ata(&trader, &keys().wsol, &keys().token)
        );
        assert_eq!(
            route.output_account(&trader),
            ata(&trader, &route.target(), &keys().token_2022)
        );
    }

    #[test]
    fn a_copy_buy_creates_both_accounts_wraps_the_sol_and_swaps() {
        let trader = Pubkey::new_unique();
        let hops = buy_hops(3);
        let (_, route) = buy_route(trader, &hops);
        let wsol_account = MultiHopRoute::wsol_account(&trader);
        let output = route.output_account(&trader);
        let spend = 5_000_000;

        let instructions = route.buy_instructions(&trader, spend);

        assert_eq!(instructions.len(), 5);
        for (index, (mint, program)) in [
            (keys().wsol, keys().token),
            (route.target(), route.token_program),
        ]
        .into_iter()
        .enumerate()
        {
            let create = &instructions[index];
            assert_eq!(create.program_id, ATA_PROGRAM);
            assert_eq!(create.data, [1]);
            assert_eq!(
                keys_of(create),
                vec![
                    trader,
                    ata(&trader, &mint, &program),
                    trader,
                    mint,
                    keys().system,
                    program,
                ]
            );
            assert!(create.accounts[0].is_signer && create.accounts[0].is_writable);
            assert!(create.accounts[1].is_writable);
        }

        let transfer = &instructions[2];
        assert_eq!(transfer.program_id, keys().system);
        assert_eq!(keys_of(transfer), vec![trader, wsol_account]);
        let mut expected = vec![2, 0, 0, 0];
        expected.extend_from_slice(&spend.to_le_bytes());
        assert_eq!(transfer.data, expected);

        let sync = &instructions[3];
        assert_eq!(sync.program_id, keys().token);
        assert_eq!(sync.data, [17]);
        assert_eq!(keys_of(sync), vec![wsol_account]);
        assert!(sync.accounts[0].is_writable);

        assert_eq!(
            instructions[4],
            route.swap_instruction(&trader, &wsol_account, &output, spend, 1)
        );
    }

    /// The tables a copy may be built around are distinct public keys, and
    /// none of them is a programme the copy calls: a message can neither load
    /// the account of a programme it invokes nor name its own table's key.
    #[test]
    fn the_tables_a_copy_may_use_are_distinct_and_name_no_programme() {
        let tables: Vec<Pubkey> = TABLES
            .iter()
            .map(|text| Pubkey::from_str(text).expect("a table key"))
            .collect();
        for (index, table) in tables.iter().enumerate() {
            assert!(
                !tables[..index].contains(table),
                "table {index} is listed twice"
            );
            assert!(
                !crate::helius::decoder::is_known_program(table),
                "table {index} is a programme"
            );
        }
    }

    /// The first table holds what every copy names whatever its route: the
    /// programmes, the wrapped-SOL mint and the fixed accounts of both pump
    /// programmes. Loaded from there, a copy of three or four hops fits a
    /// packet; written out as static keys it does not.
    #[test]
    fn the_first_table_holds_the_constants_every_copy_names() {
        let table = AddressLookupTable::deserialize(include_bytes!(
            "../../tests/fixtures/helius/lookup-table-gn3d.bin"
        ))
        .expect("the table account decodes");
        assert_eq!(table.meta.deactivation_slot, u64::MAX, "an active table");
        let keys = keys();
        for constant in [
            keys.amm,
            keys.legacy,
            keys.token,
            keys.token_2022,
            keys.system,
            keys.wsol,
            keys.amm_global_config,
            keys.amm_event_authority,
            keys.legacy_global,
            keys.legacy_fee_config,
            keys.legacy_event_authority,
            ATA_PROGRAM,
        ] {
            assert!(
                table.addresses.contains(&constant),
                "{constant} is not in the table"
            );
        }
    }
}

