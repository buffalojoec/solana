use {
    crate::{
        Abi,
        harness::{BenchBank, Scenario},
    },
    solana_instruction::{AccountMeta, Instruction},
    solana_pubkey::Pubkey,
    solana_sbf_rust_abi_bench_dep::token::{self as token_state, TRANSFER_CHECKED_DISCRIMINATOR},
    solana_signer::Signer,
};

pub const TOKEN_BATCH_SIZE: usize = 64;

const TRANSFER_COMPUTE_UNIT_LIMIT: u32 = 10_000;

const DECIMALS: u8 = 6;
const INITIAL_BALANCE: u64 = 1_000_000_000_000;
const TRANSFER_AMOUNT: u64 = 1_000_000;

pub fn transfer_checked_scenario(bench_bank: &BenchBank, abi: Abi) -> Scenario {
    let token_program = bench_bank.programs.token(abi);
    let mint = store_mint(bench_bank, &token_program);

    let mut transactions = Vec::with_capacity(TOKEN_BATCH_SIZE);
    let mut transfers = Vec::with_capacity(TOKEN_BATCH_SIZE);
    for _ in 0..TOKEN_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let source = store_token_account(
            bench_bank,
            &token_program,
            &mint,
            &payer.pubkey(),
            INITIAL_BALANCE,
        );
        let destination =
            store_token_account(bench_bank, &token_program, &mint, &Pubkey::new_unique(), 0);

        let mut data = vec![TRANSFER_CHECKED_DISCRIMINATOR];
        data.extend_from_slice(&TRANSFER_AMOUNT.to_le_bytes());
        data.push(DECIMALS);
        let instruction = Instruction::new_with_bytes(
            token_program,
            &data,
            vec![
                AccountMeta::new(source, false),
                AccountMeta::new_readonly(mint, false),
                AccountMeta::new(destination, false),
                AccountMeta::new_readonly(payer.pubkey(), true),
            ],
        );
        transactions.push(bench_bank.transaction(
            &payer,
            TRANSFER_COMPUTE_UNIT_LIMIT,
            &[instruction],
        ));
        transfers.push((source, destination));
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            let (source, destination) = &transfers[index];
            assert_eq!(
                token_amount(post_state.data(source)),
                INITIAL_BALANCE - TRANSFER_AMOUNT
            );
            assert_eq!(token_amount(post_state.data(destination)), TRANSFER_AMOUNT);
        }),
    }
}

pub fn store_mint(bench_bank: &BenchBank, token_program: &Pubkey) -> Pubkey {
    bench_bank.store_owned_account(token_program, &token_state::pack_mint(DECIMALS))
}

pub fn store_token_account(
    bench_bank: &BenchBank,
    token_program: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
    amount: u64,
) -> Pubkey {
    let data = token_state::pack_account(mint, owner, amount);
    bench_bank.store_owned_account(token_program, &data)
}

pub fn token_amount(data: &[u8]) -> u64 {
    token_state::unpack_amount(data).unwrap()
}
