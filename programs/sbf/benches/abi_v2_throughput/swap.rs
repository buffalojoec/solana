//! Each transaction swaps token A for token B against its own constant
//! product pool. The swap program moves the tokens with two `TransferChecked`
//! CPIs into the token program: the user's tokens into the pool, then the
//! pool's tokens out, signed by the pool's PDA.
//!
//! Variants are named `swap->token` by ABI. For example, `abiv2->abiv1` is an
//! ABIv2 swap program calling an ABIv1 token program.

use {
    crate::{
        Abi,
        harness::{BenchBank, Scenario},
        pool::{ExpectedSwap, POOL_RESERVE, Pool},
        token,
    },
    solana_instruction::{AccountMeta, Instruction},
    solana_pubkey::Pubkey,
    solana_sbf_rust_abi_bench_dep::swap::SWAP_DISCRIMINATOR,
    solana_signer::Signer,
};

pub const SWAP_BATCH_SIZE: usize = 64;

const SWAP_COMPUTE_UNIT_LIMIT: u32 = 100_000;

const USER_BALANCE: u64 = 1_000_000_000_000;
const SWAP_AMOUNT_IN: u64 = 1_000_000;

#[derive(Clone, Copy, Debug)]
pub struct SwapVariant {
    swap: Abi,
    token: Abi,
}

impl SwapVariant {
    pub const ALL: [SwapVariant; 4] = [
        SwapVariant {
            swap: Abi::V1,
            token: Abi::V1,
        },
        SwapVariant {
            swap: Abi::V1,
            token: Abi::V2,
        },
        SwapVariant {
            swap: Abi::V2,
            token: Abi::V2,
        },
        SwapVariant {
            swap: Abi::V2,
            token: Abi::V1,
        },
    ];

    pub fn label(self) -> &'static str {
        match (self.swap, self.token) {
            (Abi::V1, Abi::V1) => "abiv1->abiv1",
            (Abi::V1, Abi::V2) => "abiv1->abiv2",
            (Abi::V2, Abi::V2) => "abiv2->abiv2",
            (Abi::V2, Abi::V1) => "abiv2->abiv1",
        }
    }
}

struct SwapAccounts {
    pool: Pool,
    user_a: Pubkey,
    user_b: Pubkey,
}

pub fn swap_scenario(bench_bank: &BenchBank, variant: SwapVariant) -> Scenario {
    let swap_program = bench_bank.programs.swap(variant.swap);
    let token_program = bench_bank.programs.token(variant.token);
    let mint_a = token::store_mint(bench_bank, &token_program);
    let mint_b = token::store_mint(bench_bank, &token_program);

    let mut transactions = Vec::with_capacity(SWAP_BATCH_SIZE);
    let mut swaps = Vec::with_capacity(SWAP_BATCH_SIZE);
    for _ in 0..SWAP_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let accounts = SwapAccounts {
            pool: Pool::store(bench_bank, &swap_program, &token_program, &mint_a, &mint_b),
            user_a: token::store_token_account(
                bench_bank,
                &token_program,
                &mint_a,
                &payer.pubkey(),
                USER_BALANCE,
            ),
            user_b: token::store_token_account(
                bench_bank,
                &token_program,
                &mint_b,
                &payer.pubkey(),
                0,
            ),
        };
        let instruction = swap_instruction(
            &swap_program,
            &token_program,
            &accounts.pool,
            &payer.pubkey(),
            [&accounts.user_a, &accounts.user_b],
            [&mint_a, &mint_b],
            SWAP_AMOUNT_IN,
        );
        transactions.push(bench_bank.transaction(&payer, SWAP_COMPUTE_UNIT_LIMIT, &[instruction]));
        swaps.push(accounts);
    }

    let expected = ExpectedSwap::new(SWAP_AMOUNT_IN, POOL_RESERVE, POOL_RESERVE);
    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            let SwapAccounts {
                pool,
                user_a,
                user_b,
            } = &swaps[index];
            let amount = |address| token::token_amount(post_state.data(address));
            assert_eq!(amount(user_a), USER_BALANCE - expected.amount_in);
            assert_eq!(amount(user_b), expected.amount_out);
            assert_eq!(amount(&pool.vault_a), POOL_RESERVE + expected.amount_in);
            assert_eq!(amount(&pool.vault_b), POOL_RESERVE - expected.amount_out);
        }),
    }
}

fn swap_instruction(
    swap_program: &Pubkey,
    token_program: &Pubkey,
    pool: &Pool,
    user_transfer_authority: &Pubkey,
    [user_source, user_destination]: [&Pubkey; 2],
    [source_mint, destination_mint]: [&Pubkey; 2],
    amount_in: u64,
) -> Instruction {
    let mut data = vec![SWAP_DISCRIMINATOR];
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&1u64.to_le_bytes()); // minimum amount out
    Instruction::new_with_bytes(
        *swap_program,
        &data,
        vec![
            AccountMeta::new_readonly(pool.swap, false),
            AccountMeta::new_readonly(pool.authority, false),
            AccountMeta::new_readonly(*user_transfer_authority, true),
            AccountMeta::new(*user_source, false),
            AccountMeta::new(pool.vault_a, false),
            AccountMeta::new(pool.vault_b, false),
            AccountMeta::new(*user_destination, false),
            AccountMeta::new(pool.pool_mint, false),
            AccountMeta::new(pool.pool_fee_account, false),
            AccountMeta::new_readonly(*source_mint, false),
            AccountMeta::new_readonly(*destination_mint, false),
            AccountMeta::new_readonly(*token_program, false),
            AccountMeta::new_readonly(*token_program, false),
            AccountMeta::new_readonly(*token_program, false),
        ],
    )
}
