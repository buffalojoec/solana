use {
    crate::{
        Abi,
        harness::{
            BenchBank, MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES, MAX_PERMITTED_DATA_LENGTH, Scenario,
        },
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_instruction::{AccountMeta, Instruction},
    solana_message::v1::MAX_TRANSACTION_SIZE,
    solana_pubkey::Pubkey,
    solana_sbf_rust_abi_bench_dep::{
        stress::{
            ACCOUNT_MARKER, CHECKSUM_DISCRIMINATOR, COUNTER_OFFSET, MAX_PERMITTED_DATA_INCREASE,
            TOUCH_ACCOUNTS_DISCRIMINATOR, TouchMode,
        },
        token::ACCOUNT_LEN,
    },
    solana_transaction::versioned::VersionedTransaction,
    solana_transaction_context::MAX_INSTRUCTION_TRACE_LENGTH,
    std::cmp::Ordering,
};

pub const LARGE_ACCOUNT_BATCH_SIZE: usize = 8;
pub const HUGE_TRANSACTION_BATCH_SIZE: usize = 64;

const LARGE_ACCOUNTS_PER_TRANSACTION: usize =
    MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES / MAX_PERMITTED_DATA_LENGTH;

const LARGE_ACCOUNT_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;
const HUGE_TRANSACTION_COMPUTE_UNIT_LIMIT: u32 = 200_000;

const MAX_INSTRUCTIONS_COUNTERS: usize = 8;

struct ChecksumResult {
    account: Pubkey,
    expected: u64,
}

pub fn touch_mode_label(mode: TouchMode) -> &'static str {
    match mode {
        TouchMode::Read => "read_only",
        TouchMode::ReadWritable => "writable_untouched",
        TouchMode::Write => "written",
        TouchMode::Grow => "grown",
    }
}

pub fn large_accounts_scenario(bench_bank: &BenchBank, abi: Abi, mode: TouchMode) -> Scenario {
    let program = bench_bank.programs.stress(abi);
    let account_len = if mode == TouchMode::Grow {
        MAX_PERMITTED_DATA_LENGTH - MAX_PERMITTED_DATA_INCREASE
    } else {
        MAX_PERMITTED_DATA_LENGTH
    };
    // Pay rent for the grown size up front.
    let lamports = bench_bank.rent_exempt_lamports(MAX_PERMITTED_DATA_LENGTH);

    let mut instruction_data = vec![TOUCH_ACCOUNTS_DISCRIMINATOR, mode as u8];
    if mode == TouchMode::Grow {
        instruction_data.extend_from_slice(&(MAX_PERMITTED_DATA_INCREASE as u32).to_le_bytes());
    }

    let mut transactions = Vec::with_capacity(LARGE_ACCOUNT_BATCH_SIZE);
    let mut accounts_per_transaction = Vec::with_capacity(LARGE_ACCOUNT_BATCH_SIZE);
    for _ in 0..LARGE_ACCOUNT_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let accounts: Vec<Pubkey> = (0..LARGE_ACCOUNTS_PER_TRANSACTION)
            .map(|_| store_touched_account(bench_bank, &program, account_len, lamports))
            .collect();
        let metas = accounts
            .iter()
            .map(|address| {
                if mode == TouchMode::Read {
                    AccountMeta::new_readonly(*address, false)
                } else {
                    AccountMeta::new(*address, false)
                }
            })
            .collect();
        transactions.push(bench_bank.transaction(
            &payer,
            LARGE_ACCOUNT_COMPUTE_UNIT_LIMIT,
            &[Instruction::new_with_bytes(
                program,
                &instruction_data,
                metas,
            )],
        ));
        accounts_per_transaction.push(accounts);
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            for address in &accounts_per_transaction[index] {
                let data = post_state.data(address);
                let (expected_len, expected_counter) = match mode {
                    TouchMode::Read | TouchMode::ReadWritable => (account_len, 0),
                    TouchMode::Write => (account_len, 1),
                    TouchMode::Grow => {
                        assert_eq!(data[account_len - 1], ACCOUNT_MARKER);
                        let new_len = account_len + MAX_PERMITTED_DATA_INCREASE;
                        assert!(data[account_len..new_len - 1].iter().all(|byte| *byte == 0));
                        (new_len, 0)
                    }
                };
                assert_eq!(data.len(), expected_len);
                assert_touched_account(data, expected_counter);
            }
        }),
    }
}

pub fn max_accounts_scenario(bench_bank: &BenchBank, abi: Abi) -> Scenario {
    let program = bench_bank.programs.stress(abi);
    let lock_limit = bench_bank.bank.get_transaction_account_lock_limits().v1;
    // The fee payer and the program take a lock each.
    let accounts_per_transaction = lock_limit - 2;
    let lamports = bench_bank.rent_exempt_lamports(ACCOUNT_LEN);

    let mut transactions = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    let mut accounts = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    for _ in 0..HUGE_TRANSACTION_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let touched: Vec<Pubkey> = (0..accounts_per_transaction)
            .map(|_| store_touched_account(bench_bank, &program, ACCOUNT_LEN, lamports))
            .collect();
        let instruction = Instruction::new_with_bytes(
            program,
            &[TOUCH_ACCOUNTS_DISCRIMINATOR, TouchMode::Write as u8],
            touched
                .iter()
                .map(|address| AccountMeta::new(*address, false))
                .collect(),
        );
        let transaction =
            bench_bank.transaction(&payer, HUGE_TRANSACTION_COMPUTE_UNIT_LIMIT, &[instruction]);
        assert_eq!(transaction.message.static_account_keys().len(), lock_limit);
        transactions.push(transaction);
        accounts.push(touched);
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            for address in &accounts[index] {
                assert_touched_account(post_state.data(address), 1);
            }
        }),
    }
}

pub fn max_instructions_scenario(bench_bank: &BenchBank, abi: Abi) -> Scenario {
    let program = bench_bank.programs.stress(abi);
    let instructions_per_transaction = MAX_INSTRUCTION_TRACE_LENGTH;
    let lamports = bench_bank.rent_exempt_lamports(ACCOUNT_LEN);

    let mut transactions = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    let mut counters = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    for _ in 0..HUGE_TRANSACTION_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let touched: [Pubkey; MAX_INSTRUCTIONS_COUNTERS] = std::array::from_fn(|_| {
            store_touched_account(bench_bank, &program, ACCOUNT_LEN, lamports)
        });
        let instructions: Vec<Instruction> = touched
            .iter()
            .cycle()
            .take(instructions_per_transaction)
            .map(|address| {
                Instruction::new_with_bytes(
                    program,
                    &[TOUCH_ACCOUNTS_DISCRIMINATOR, TouchMode::Write as u8],
                    vec![AccountMeta::new(*address, false)],
                )
            })
            .collect();
        transactions.push(bench_bank.transaction(
            &payer,
            HUGE_TRANSACTION_COMPUTE_UNIT_LIMIT,
            &instructions,
        ));
        counters.push(touched);
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            for (position, address) in counters[index].iter().enumerate() {
                let expected = (position..instructions_per_transaction)
                    .step_by(MAX_INSTRUCTIONS_COUNTERS)
                    .count();
                assert_touched_account(post_state.data(address), expected as u64);
            }
        }),
    }
}

pub fn max_instruction_data_scenario(bench_bank: &BenchBank, abi: Abi) -> Scenario {
    let program = bench_bank.programs.stress(abi);
    let mut transactions = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    let mut results = Vec::with_capacity(HUGE_TRANSACTION_BATCH_SIZE);
    for index in 0..HUGE_TRANSACTION_BATCH_SIZE {
        let payer = bench_bank.fee_payer();
        let checksum_account = bench_bank.store_owned_account(&program, &[0; 8]);
        let build = |payload_len: usize| {
            let mut data = vec![CHECKSUM_DISCRIMINATOR];
            data.extend((0..payload_len).map(|byte| (byte + index) as u8));
            let transaction = bench_bank.transaction(
                &payer,
                HUGE_TRANSACTION_COMPUTE_UNIT_LIMIT,
                &[Instruction::new_with_bytes(
                    program,
                    &data,
                    vec![AccountMeta::new(checksum_account, false)],
                )],
            );
            (transaction, data)
        };

        // The data's compact length prefix may grow with the payload.
        let mut payload_len = 0;
        let (transaction, data) = loop {
            let (transaction, data) = build(payload_len);
            let size = serialized_size(&transaction);
            match size.cmp(&MAX_TRANSACTION_SIZE) {
                Ordering::Equal => break (transaction, data),
                Ordering::Less => payload_len += MAX_TRANSACTION_SIZE - size,
                Ordering::Greater => payload_len -= size - MAX_TRANSACTION_SIZE,
            }
        };
        transactions.push(transaction);
        results.push(ChecksumResult {
            account: checksum_account,
            expected: expected_checksum(&data[1..]),
        });
    }

    Scenario {
        transactions,
        verify: Box::new(move |index, post_state| {
            let ChecksumResult { account, expected } = &results[index];
            assert_eq!(post_state.data(account), expected.to_le_bytes());
        }),
    }
}

fn store_touched_account(
    bench_bank: &BenchBank,
    program: &Pubkey,
    data_len: usize,
    lamports: u64,
) -> Pubkey {
    let mut data = vec![0; data_len];
    data[0] = ACCOUNT_MARKER;
    data[data_len - 1] = ACCOUNT_MARKER;
    let address = Pubkey::new_unique();
    let mut account = AccountSharedData::new(lamports, 0, program);
    account.set_data_from_slice(&data);
    assert!(account.lamports() >= bench_bank.rent_exempt_lamports(data_len));
    bench_bank.store_account(&address, &account);
    address
}

fn assert_touched_account(data: &[u8], expected_counter: u64) {
    assert_eq!(data[0], ACCOUNT_MARKER);
    assert_eq!(data[data.len() - 1], ACCOUNT_MARKER);
    assert_eq!(
        u64::from_le_bytes(data[COUNTER_OFFSET..COUNTER_OFFSET + 8].try_into().unwrap()),
        expected_counter
    );
}

fn serialized_size(transaction: &VersionedTransaction) -> usize {
    wincode::serialize(transaction).unwrap().len()
}

fn expected_checksum(payload: &[u8]) -> u64 {
    let (words, tail) = payload.as_chunks::<8>();
    let mut sum = 0u64;
    for word in words {
        sum = sum.wrapping_add(u64::from_le_bytes(*word));
    }
    for byte in tail {
        sum = sum.wrapping_add(u64::from(*byte));
    }
    sum
}
