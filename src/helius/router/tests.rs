// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

use std::collections::BTreeSet;
use std::sync::Arc;

use super::*;
use crate::chains::solana::solana_sdk::instruction::AccountMeta;
use crate::chains::solana::solana_sdk::message::v0::MessageAddressTableLookup;
use crate::chains::solana::solana_sdk::message::{AddressLookupTableAccount, MessageHeader};
use crate::chains::solana::solana_sdk::signature::{Keypair, Signature, Signer};

fn transfer(from: Pubkey, to: Pubkey, lamports: u64) -> Instruction {
    crate::chains::solana::solana_system_interface::instruction::transfer(&from, &to, lamports)
}

fn system_program() -> Pubkey {
    crate::chains::solana::solana_system_interface::program::id()
}

fn token_program() -> Pubkey {
    crate::chains::solana::spl_token::ID
}

/// A swap on a venue that reads and writes the first two accounts it names. No
/// account signs: a router's transaction is signed by the wallet alone.
fn swap(program: Pubkey, accounts: usize) -> Instruction {
    Instruction::new_with_bytes(
        program,
        &[9, 9],
        (0..accounts)
            .map(|position| {
                let key = Pubkey::new_unique();
                if position < 2 {
                    AccountMeta::new(key, false)
                } else {
                    AccountMeta::new_readonly(key, false)
                }
            })
            .collect(),
    )
}

/// A transaction the way a router delivers it: unsigned, built around `payer`.
fn routed(payer: &Keypair, instructions: &[Instruction]) -> VersionedTransaction {
    let message = MessageV0::try_compile(&payer.pubkey(), instructions, &[], Hash::default())
        .expect("the router's instructions compile");
    VersionedTransaction {
        signatures: vec![Default::default()],
        message: VersionedMessage::V0(message),
    }
}

/// Move every account of the transaction that is not a signer into one lookup
/// table, the writable addresses first, the way a router that compiles with
/// lookup tables delivers it.
fn through_table(
    transaction: VersionedTransaction,
    key: Pubkey,
) -> (VersionedTransaction, AddressLookupTableAccount) {
    let VersionedMessage::V0(message) = transaction.message else {
        panic!("a router's transaction is version 0");
    };
    let signers = usize::from(message.header.num_required_signatures);
    let keys: Vec<Pubkey> = message.account_keys.to_vec();
    let readonly_from = keys.len() - usize::from(message.header.num_readonly_unsigned_accounts);
    let addresses: Vec<Pubkey> = keys[signers..].to_vec();
    let writable = readonly_from - signers;
    let index_of = |key: Pubkey| -> u8 {
        u8::try_from(
            addresses
                .iter()
                .position(|candidate| *candidate == key)
                .expect("the key moved into the table"),
        )
        .expect("fewer than 256 addresses")
    };
    let remap = |index: u8| -> u8 {
        let index = usize::from(index);
        if index < signers {
            index as u8
        } else {
            signers as u8 + index_of(keys[index])
        }
    };
    let remapped: Vec<CompiledInstruction> = message
        .instructions
        .iter()
        .map(|instruction| CompiledInstruction {
            program_id_index: remap(instruction.program_id_index),
            accounts: instruction
                .accounts
                .iter()
                .map(|index| remap(*index))
                .collect(),
            data: instruction.data.clone(),
        })
        .collect();
    let with_table = MessageV0 {
        header: MessageHeader {
            num_required_signatures: message.header.num_required_signatures,
            num_readonly_signed_accounts: message.header.num_readonly_signed_accounts,
            num_readonly_unsigned_accounts: 0,
        },
        account_keys: keys.into_iter().take(signers).collect(),
        recent_blockhash: message.recent_blockhash,
        instructions: remapped,
        address_table_lookups: vec![MessageAddressTableLookup {
            account_key: key,
            writable_indexes: (0..writable as u8).collect(),
            readonly_indexes: (writable as u8..addresses.len() as u8).collect(),
        }],
    };
    (
        VersionedTransaction {
            signatures: transaction.signatures,
            message: VersionedMessage::V0(with_table),
        },
        AddressLookupTableAccount { key, addresses },
    )
}

/// The accounts of the message as the runtime sees them: the static keys, then
/// the addresses the tables load, writable ones first.
fn accounts_of(message: &MessageV0, loaded: &LoadedTables) -> Vec<(Pubkey, bool)> {
    let readonly_from =
        message.account_keys.len() - usize::from(message.header.num_readonly_unsigned_accounts);
    let mut accounts: Vec<(Pubkey, bool)> = message
        .account_keys
        .iter()
        .copied()
        .enumerate()
        .map(|(index, key)| (key, index < readonly_from))
        .collect();
    for lookup in &message.address_table_lookups {
        let addresses = &loaded[&lookup.account_key];
        for (writable, indexes) in [
            (true, &lookup.writable_indexes),
            (false, &lookup.readonly_indexes),
        ] {
            accounts.extend(
                indexes
                    .iter()
                    .map(|index| (addresses[usize::from(*index)], writable)),
            );
        }
    }
    accounts
}

/// One instruction of a message: the program it calls, the accounts it names
/// and whether each may be written.
type Resolved = (Pubkey, Vec<(Pubkey, bool)>, Vec<u8>);

/// Every instruction of the message as its program, accounts and permissions.
fn resolved(message: &MessageV0, loaded: &LoadedTables) -> Vec<Resolved> {
    let accounts = accounts_of(message, loaded);
    message
        .instructions
        .iter()
        .map(|instruction| {
            let named = |index: u8| accounts[usize::from(index)];
            (
                named(instruction.program_id_index).0,
                instruction
                    .accounts
                    .iter()
                    .map(|index| named(*index))
                    .collect(),
                instruction.data.clone(),
            )
        })
        .collect()
}

/// The leading instructions every copy carries: the fixed compute budget and
/// the tip transfer.
fn lead(payer: Pubkey, tip: Pubkey) -> Vec<Instruction> {
    vec![
        compute_budget::ComputeBudgetInstruction::set_compute_unit_limit(200_000),
        compute_budget::ComputeBudgetInstruction::set_compute_unit_price(50_000),
        transfer(payer, tip, 3_000_000),
    ]
}

/// The copy leads with the Sender instructions, keeps the router's swap behind
/// them, and lists no key the swap already has twice.
fn assert_valid_copy(
    result: &VersionedTransaction,
    payer: &Keypair,
    tip: Pubkey,
    router_swap: &[Instruction],
    loaded: &LoadedTables,
) -> MessageV0 {
    let VersionedMessage::V0(message) = &result.message else {
        panic!("the merged copy keeps a version 0 message");
    };
    let instructions = resolved(message, loaded);
    assert_eq!(
        instructions.len(),
        lead(payer.pubkey(), tip).len() + router_swap.len(),
        "the Sender instructions, then the router's swap: {instructions:?}"
    );

    // The Sender instructions, unchanged and in front.
    let budget = compute_budget::id();
    assert_eq!(instructions[0].0, budget);
    assert_eq!(
        instructions[0].2,
        compute_budget::ComputeBudgetInstruction::set_compute_unit_limit(200_000).data
    );
    assert_eq!(instructions[1].0, budget);
    assert_eq!(
        instructions[1].2,
        compute_budget::ComputeBudgetInstruction::set_compute_unit_price(50_000).data
    );
    assert_eq!(instructions[2].0, system_program());
    assert_eq!(
        instructions[2].1,
        vec![(payer.pubkey(), true), (tip, true)],
        "the payer pays the tip, and both accounts are writable"
    );

    // The router's swap, unchanged and behind.
    for ((program, accounts, data), original) in instructions[3..].iter().zip(router_swap) {
        assert_eq!(*program, original.program_id);
        assert_eq!(
            accounts.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            original
                .accounts
                .iter()
                .map(|meta| meta.pubkey)
                .collect::<Vec<_>>()
        );
        assert_eq!(data, &original.data);
    }

    let accounts = accounts_of(message, loaded);
    let unique: BTreeSet<Pubkey> = accounts.iter().map(|(key, _)| *key).collect();
    assert_eq!(unique.len(), accounts.len(), "no account is listed twice");
    let writable = |key: Pubkey| {
        accounts
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, writable)| *writable)
    };
    assert_eq!(
        writable(payer.pubkey()),
        Some(true),
        "the payer pays the tip"
    );
    assert_eq!(
        writable(tip),
        Some(true),
        "the tip account receives the tip"
    );
    assert_eq!(
        writable(system_program()),
        Some(false),
        "a program is read-only"
    );
    assert_eq!(writable(budget), Some(false), "a program is read-only");
    assert_eq!(message.header.num_required_signatures, 1);
    assert_eq!(message.header.num_readonly_signed_accounts, 0);
    message.clone()
}

/// A swap that names none of the keys the Sender instructions need: the system
/// program, the compute budget program and the tip account are all inserted.
fn token_swap() -> Vec<Instruction> {
    vec![swap(token_program(), 3), swap(Pubkey::new_unique(), 2)]
}

#[test]
fn missing_keys_are_inserted_and_the_routers_swap_follows_the_sender_instructions() {
    let payer = Keypair::new();
    let tip = Pubkey::new_unique();
    let router_swap = token_swap();
    let router = routed(&payer, &router_swap);
    let loaded = LoadedTables::new();

    let result = with_leading(
        &router,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        Hash::default(),
        &loaded,
    )
    .expect("the copy is built");

    let message = assert_valid_copy(&result, &payer, tip, &router_swap, &loaded);
    let VersionedMessage::V0(router_message) = &router.message else {
        panic!("version 0");
    };
    assert_eq!(
        message.header.num_readonly_unsigned_accounts,
        router_message.header.num_readonly_unsigned_accounts + 2,
        "the two read-only programs the swap did not name are appended"
    );
    assert_eq!(
        message.account_keys.len(),
        router_message.account_keys.len() + 3,
        "compute budget, system program and tip account are inserted"
    );
}

#[test]
fn a_lookup_table_transaction_keeps_its_table_and_borrows_the_loaded_programs() {
    let payer = Keypair::new();
    let tip = Pubkey::new_unique();
    // The router's swap pays SOL, so it already names the system program.
    let router_swap = vec![
        transfer(payer.pubkey(), Pubkey::new_unique(), 1_000),
        swap(token_program(), 2),
    ];
    let (router, table) = through_table(routed(&payer, &router_swap), Pubkey::new_unique());
    let loaded = loaded_tables(&[Arc::new(table)]);

    let result = with_leading(
        &router,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        Hash::default(),
        &loaded,
    )
    .expect("the copy is built");

    let message = assert_valid_copy(&result, &payer, tip, &router_swap, &loaded);
    assert_eq!(
        message.address_table_lookups.len(),
        1,
        "the router's table is kept"
    );
    let keys: Vec<Pubkey> = message.account_keys.to_vec();
    assert!(
        !keys.contains(&system_program()) && !keys.contains(&token_program()),
        "a program the table loads is not listed as a static key: {keys:?}"
    );
    // The router's transaction carried no compute budget, so its table does not
    // load the program: the copy's own budget needs it as a static key.
    assert!(
        keys.contains(&compute_budget::id()) && keys.contains(&tip),
        "the compute budget program and the tip account are in no table, so they become static keys: {keys:?}"
    );
}

#[test]
fn the_routers_compute_budget_is_replaced_by_the_copies_own() {
    let payer = Keypair::new();
    let tip = Pubkey::new_unique();
    let recipient = Pubkey::new_unique();
    let swap_instruction = swap(token_program(), 2);
    let router_swap = vec![
        transfer(payer.pubkey(), recipient, 1_000),
        swap_instruction.clone(),
    ];
    let router = routed(
        &payer,
        &[
            compute_budget::ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            compute_budget::ComputeBudgetInstruction::set_compute_unit_price(9),
            router_swap[0].clone(),
            swap_instruction,
        ],
    );
    let loaded = LoadedTables::new();

    let result = with_leading(
        &router,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        Hash::default(),
        &loaded,
    )
    .expect("the copy is built");

    assert_valid_copy(&result, &payer, tip, &router_swap, &loaded);
}

#[test]
fn a_transaction_for_another_wallet_is_refused() {
    let payer = Keypair::new();
    let router = routed(&Keypair::new(), &token_swap());
    let error = with_leading(
        &router,
        &lead(payer.pubkey(), Pubkey::new_unique()),
        payer.pubkey(),
        Hash::default(),
        &LoadedTables::new(),
    )
    .unwrap_err();
    assert!(error.contains("another fee payer"), "{error}");
}

#[test]
fn a_transaction_whose_table_is_unknown_is_refused() {
    let payer = Keypair::new();
    let (router, _table) = through_table(routed(&payer, &token_swap()), Pubkey::new_unique());
    let error = with_leading(
        &router,
        &lead(payer.pubkey(), Pubkey::new_unique()),
        payer.pubkey(),
        Hash::default(),
        &LoadedTables::new(),
    )
    .unwrap_err();
    assert!(error.contains("not available"), "{error}");
}

#[test]
fn a_legacy_transaction_is_carried_into_a_version_zero_copy() {
    let payer = Keypair::new();
    let tip = Pubkey::new_unique();
    let router_swap = token_swap();
    let legacy = VersionedTransaction::from(
        crate::chains::solana::solana_sdk::transaction::Transaction::new_signed_with_payer(
            &router_swap,
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        ),
    );
    let blockhash = Hash::new_unique();
    let loaded = LoadedTables::new();

    let result = with_leading(
        &legacy,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        blockhash,
        &loaded,
    )
    .expect("the copy is built");

    let message = assert_valid_copy(&result, &payer, tip, &router_swap, &loaded);
    assert_eq!(
        message.recent_blockhash, blockhash,
        "the copy carries the cached blockhash"
    );
    assert!(message.address_table_lookups.is_empty());
}

#[test]
fn the_copy_is_signed_by_the_payer_alone() {
    let payer = Keypair::new();
    let tip = Pubkey::new_unique();
    let (router, table) = through_table(routed(&payer, &token_swap()), Pubkey::new_unique());
    let mut result = with_leading(
        &router,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        Hash::default(),
        &loaded_tables(&[Arc::new(table)]),
    )
    .expect("the copy is built");
    assert!(
        result
            .signatures
            .iter()
            .all(|signature| *signature == Signature::default()),
        "the merged copy waits for the payer's signature"
    );

    result.signatures[0] = payer.sign_message(&result.message.serialize());
    assert!(
        result.signatures[0].verify(payer.pubkey().as_ref(), &result.message.serialize()),
        "the payer's signature verifies the merged message"
    );
}

#[test]
fn an_account_the_table_already_loads_is_not_listed_again() {
    let payer = Keypair::new();
    // The router's swap already pays the tip account, and its table loads it.
    let tip = Pubkey::new_unique();
    let router_swap = vec![
        transfer(payer.pubkey(), tip, 1_000),
        swap(token_program(), 2),
    ];
    let (router, table) = through_table(routed(&payer, &router_swap), Pubkey::new_unique());
    let loaded = loaded_tables(&[Arc::new(table)]);

    let result = with_leading(
        &router,
        &lead(payer.pubkey(), tip),
        payer.pubkey(),
        Hash::default(),
        &loaded,
    )
    .expect("the copy is built");

    let message = assert_valid_copy(&result, &payer, tip, &router_swap, &loaded);
    let keys: Vec<Pubkey> = message.account_keys.to_vec();
    assert!(
        !keys.contains(&tip),
        "the tip account stays loaded by the table: {keys:?}"
    );
}

#[test]
fn a_request_names_the_swap_the_router_prices() {
    let request = RouteRequest {
        side: Side::Sell,
        mint: Pubkey::new_unique(),
        amount: 12_500,
        slippage_bps: 300,
    };
    assert_eq!(request.side, Side::Sell);
    assert_eq!(request.amount, 12_500);
    assert_eq!(routed_dex(), DexKind::Router);
}

#[test]
fn a_route_reports_the_minimum_it_promises() {
    let payer = Keypair::new();
    let route = Routed {
        transaction: routed(&payer, &token_swap()),
        min_out: 12_500,
        expected_out: 13_000,
    };
    assert_eq!(route.min_out, 12_500);
    assert_eq!(route.expected_out, 13_000);
    assert_eq!(route.transaction.signatures.len(), 1);
}
