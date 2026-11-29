//! Constant product pools shared by the swap and router scenarios, and the
//! amounts a swap must move, computed independently of the swap program.

use {
    crate::{harness::BenchBank, token},
    solana_account::AccountSharedData,
    solana_pubkey::Pubkey,
    solana_sbf_rust_abi_bench_dep::swap::{
        SwapStateFields, TRADE_FEE_DENOMINATOR, TRADE_FEE_NUMERATOR,
    },
};

pub const POOL_RESERVE: u64 = 1_000_000_000_000;

pub struct Pool {
    pub swap: Pubkey,
    pub authority: Pubkey,
    pub vault_a: Pubkey,
    pub vault_b: Pubkey,
    pub pool_mint: Pubkey,
    pub pool_fee_account: Pubkey,
}

impl Pool {
    pub fn store(
        bench_bank: &BenchBank,
        swap_program: &Pubkey,
        token_program: &Pubkey,
        mint_a: &Pubkey,
        mint_b: &Pubkey,
    ) -> Self {
        let swap = Pubkey::new_unique();
        let (authority, bump_seed) = Pubkey::find_program_address(&[swap.as_ref()], swap_program);
        let vault_a =
            token::store_token_account(bench_bank, token_program, mint_a, &authority, POOL_RESERVE);
        let vault_b =
            token::store_token_account(bench_bank, token_program, mint_b, &authority, POOL_RESERVE);
        let pool_mint = token::store_mint(bench_bank, token_program);
        let pool_fee_account = token::store_token_account(
            bench_bank,
            token_program,
            &pool_mint,
            &Pubkey::new_unique(),
            0,
        );

        let data = SwapStateFields {
            bump_seed,
            token_program_id: *token_program,
            token_a: vault_a,
            token_b: vault_b,
            pool_mint,
            pool_fee_account,
        }
        .pack();

        let mut account =
            AccountSharedData::new(bench_bank.rent_exempt_lamports(data.len()), 0, swap_program);
        account.set_data_from_slice(&data);
        bench_bank.store_account(&swap, &account);

        Self {
            swap,
            authority,
            vault_a,
            vault_b,
            pool_mint,
            pool_fee_account,
        }
    }
}

pub struct ExpectedSwap {
    pub amount_in: u64,
    pub amount_out: u64,
}

impl ExpectedSwap {
    pub fn new(amount_in: u64, reserve_in: u64, reserve_out: u64) -> Self {
        let (input, reserve_in, reserve_out) = (
            u128::from(amount_in),
            u128::from(reserve_in),
            u128::from(reserve_out),
        );
        let trade_fee =
            (input * u128::from(TRADE_FEE_NUMERATOR) / u128::from(TRADE_FEE_DENOMINATOR)).max(1);
        let new_reserve_out = (reserve_in * reserve_out).div_ceil(reserve_in + input - trade_fee);
        Self {
            amount_in,
            amount_out: u64::try_from(reserve_out - new_reserve_out).unwrap(),
        }
    }
}
