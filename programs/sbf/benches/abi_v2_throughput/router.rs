//! Each transaction routes tokens A -> B -> C -> D through `ROUTE_HOPS`
//! constant product pools. The router CPIs into the swap program once per hop,
//! feeding each hop's output into the next, and each swap CPIs into the token
//! program twice.
//!
//! Variants are named `router->callees` by ABI. For example, `abiv2->abiv1` is
//! an ABIv2 router calling ABIv1 swap and token programs.

use {
    crate::{
        Abi,
        harness::{BenchBank, Scenario},
        pool::{ExpectedSwap, POOL_RESERVE, Pool},
        token,
    },
    solana_instruction::{AccountMeta, Instruction},
    solana_pubkey::Pubkey,
    solana_sbf_rust_abi_bench_dep::router::ROUTE_DISCRIMINATOR,
    solana_signer::Signer,
};

pub const ROUTER_BATCH_SIZE: usize = 64;

const ROUTER_COMPUTE_UNIT_LIMIT: u32 = 400_000;

const ROUTE_HOPS: usize = 3;

const USER_BALANCE: u64 = 1_000_000_000_000;
const ROUTE_AMOUNT_IN: u64 = 1_000_000;

#[derive(Clone, Copy, Debug)]
pub struct RouterVariant {
    router: Abi,
    callees: Abi,
}

impl RouterVariant {
    pub const ALL: [RouterVariant; 3] = [
        RouterVariant {
            router: Abi::V1,
            callees: Abi::V1,
        },
        RouterVariant {
            router: Abi::V2,
            callees: Abi::V2,
        },
        RouterVariant {
            router: Abi::V2,
            callees: Abi::V1,
        },
    ];

    pub fn label(self) -> &'static str {
        match (self.router, self.callees) {
            (Abi::V1, Abi::V1) => "abiv1->abiv1",
            (Abi::V1, Abi::V2) => "abiv1->abiv2",
            (Abi::V2, Abi::V1) => "abiv2->abiv1",
            (Abi::V2, Abi::V2) => "abiv2->abiv2",
        }
    }
}

struct RouteAccounts {
    pools: [Pool; ROUTE_HOPS],
    user_accounts: [Pubkey; ROUTE_HOPS + 1],
}

pub fn router_scenario(bench_bank: &BenchBank, variant: RouterVariant) -> Scenario {
    let router_program = bench_bank.programs.router(variant.router);
    let swap_program = bench_bank.programs.swap(variant.callees);
    let token_program = bench_bank.programs.token(variant.callees);
    let mints: [Pubkey; ROUTE_HOPS + 1] =
        std::array::from_fn(|_| token::store_mint(bench_bank, &token_program));

    let mut transactions = Vec::with_capacity(ROUTER_BATCH_SIZE);
    let mut routes = Vec::with_capacity(ROUTER_BATCH_SIZE);
    for _ in 0..ROUTER_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let route = RouteAccounts {
            user_accounts: std::array::from_fn(|hop| {
                let balance = if hop == 0 { USER_BALANCE } else { 0 };
                token::store_token_account(
                    bench_bank,
                    &token_program,
                    &mints[hop],
                    &payer.pubkey(),
                    balance,
                )
            }),
            pools: std::array::from_fn(|hop| {
                Pool::store(
                    bench_bank,
                    &swap_program,
                    &token_program,
                    &mints[hop],
                    &mints[hop + 1],
                )
            }),
        };

        let mut accounts = vec![
            AccountMeta::new_readonly(swap_program, false),
            AccountMeta::new_readonly(payer.pubkey(), true),
            AccountMeta::new_readonly(token_program, false),
        ];
        for (hop, pool) in route.pools.iter().enumerate() {
            accounts.extend([
                AccountMeta::new_readonly(pool.swap, false),
                AccountMeta::new_readonly(pool.authority, false),
                AccountMeta::new(route.user_accounts[hop], false),
                AccountMeta::new(pool.vault_a, false),
                AccountMeta::new(pool.vault_b, false),
                AccountMeta::new(route.user_accounts[hop + 1], false),
                AccountMeta::new(pool.pool_mint, false),
                AccountMeta::new(pool.pool_fee_account, false),
                AccountMeta::new_readonly(mints[hop], false),
                AccountMeta::new_readonly(mints[hop + 1], false),
            ]);
        }
        let mut data = vec![ROUTE_DISCRIMINATOR];
        data.extend_from_slice(&ROUTE_AMOUNT_IN.to_le_bytes());
        data.extend_from_slice(&1u64.to_le_bytes()); // minimum amount out
        let instruction = Instruction::new_with_bytes(router_program, &data, accounts);

        transactions.push(bench_bank.transaction(
            &payer,
            ROUTER_COMPUTE_UNIT_LIMIT,
            &[instruction],
        ));
        routes.push(route);
    }

    let mut hops = Vec::with_capacity(ROUTE_HOPS);
    let mut amount_in = ROUTE_AMOUNT_IN;
    for _ in 0..ROUTE_HOPS {
        let expected = ExpectedSwap::new(amount_in, POOL_RESERVE, POOL_RESERVE);
        amount_in = expected.amount_out;
        hops.push(expected);
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            let RouteAccounts {
                pools,
                user_accounts,
            } = &routes[index];
            let amount = |address| token::token_amount(post_state.data(address));
            assert_eq!(amount(&user_accounts[0]), USER_BALANCE - hops[0].amount_in);
            for (hop, (pool, expected)) in pools.iter().zip(&hops).enumerate() {
                assert_eq!(amount(&pool.vault_a), POOL_RESERVE + expected.amount_in);
                assert_eq!(amount(&pool.vault_b), POOL_RESERVE - expected.amount_out);
                // Each hop swaps all of the previous hop's output.
                let kept = if hop + 1 == ROUTE_HOPS {
                    expected.amount_out
                } else {
                    0
                };
                assert_eq!(amount(&user_accounts[hop + 1]), kept);
            }
        }),
    }
}
