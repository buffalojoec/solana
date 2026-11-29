use {
    crate::Abi,
    agave_feature_set::{
        direct_account_pointers_in_program_input, pass_input_metadata_in_vm_r3_r5,
        program_runtime_abiv2,
    },
    agave_transaction_view::{
        resolved_transaction_view::ResolvedTransactionView,
        transaction_view::UnsanitizedTransactionView,
    },
    solana_account::{AccountSharedData, ReadableAccount},
    solana_clock::MAX_PROCESSING_AGE,
    solana_fee_calculator::FeeRateGovernor,
    solana_instruction::Instruction,
    solana_keypair::Keypair,
    solana_message::{
        VersionedMessage,
        v1::{self, TransactionConfig},
    },
    solana_program_binaries::bpf_loader_upgradeable_program_accounts,
    solana_program_runtime::execution_budget,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::{Bank, LoadAndExecuteTransactionsOutput},
        bank_forks::BankForks,
        genesis_utils::{GenesisConfigInfo, create_genesis_config_with_default_rent},
    },
    solana_runtime_transaction::runtime_transaction::RuntimeTransaction,
    solana_signer::Signer,
    solana_svm::{
        transaction_error_metrics::TransactionErrorMetrics,
        transaction_processing_result::ProcessedTransaction,
        transaction_processor::{ExecutionRecordingConfig, TransactionProcessingConfig},
    },
    solana_svm_timings::{ExecuteTimingType, ExecuteTimings},
    solana_svm_transaction::svm_message::{SVMMessage, SVMStaticMessage},
    solana_transaction::{TransactionVerificationMode, versioned::VersionedTransaction},
    solana_transaction_context::MAX_INSTRUCTION_TRACE_LENGTH,
    std::{
        env, fmt, fs,
        ops::Range,
        path::PathBuf,
        sync::{Arc, Once, RwLock},
    },
};

pub const MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES: usize =
    execution_budget::MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES.get() as usize;

pub const MAX_PERMITTED_DATA_LENGTH: usize =
    solana_system_interface::MAX_PERMITTED_DATA_LENGTH as usize;

const FEE_PAYER_LAMPORTS: u64 = 10_000_000_000;

const LAMPORTS_PER_SIGNATURE: u64 = 5_000;

const COMPUTE_UNIT_PRICE_MICRO_LAMPORTS: u64 = 10_000;
const MICRO_LAMPORTS_PER_LAMPORT: u64 = 1_000_000;

const MINT_LAMPORTS: u64 = 1_000_000_000_000_000;

/// Batches run before verification so programs are JIT-compiled and accounts
/// are cached.
const PRIMING_RUNS: usize = 5;

const TIMING_RUNS: usize = 20;

const ABI_V1_PROGRAM: &str = "solana_sbf_rust_abi_bench_v1";
const ABI_V2_PROGRAM: &str = "solana_sbf_rust_abi_bench_v2";

/// Byte range of `e_flags` in a 64-bit ELF header.
const ELF_E_FLAGS: Range<usize> = 48..52;

/// ELF `e_flags` of SBPF v3 (ABIv1) and SBPF v4 (ABIv2) programs.
const SBPF_V3_E_FLAGS: u32 = 3;
const SBPF_V4_E_FLAGS: u32 = 4;

pub struct DeployedPrograms {
    token: [Pubkey; 2],
    swap: [Pubkey; 2],
    router: [Pubkey; 2],
    stress: [Pubkey; 2],
}

impl DeployedPrograms {
    pub fn token(&self, abi: Abi) -> Pubkey {
        self.token[abi as usize]
    }

    pub fn swap(&self, abi: Abi) -> Pubkey {
        self.swap[abi as usize]
    }

    pub fn router(&self, abi: Abi) -> Pubkey {
        self.router[abi as usize]
    }

    pub fn stress(&self, abi: Abi) -> Pubkey {
        self.stress[abi as usize]
    }
}

pub struct BenchBank {
    pub bank: Arc<Bank>,
    pub programs: DeployedPrograms,
    _bank_forks: Arc<RwLock<BankForks>>,
}

impl BenchBank {
    pub fn new() -> Self {
        let GenesisConfigInfo {
            mut genesis_config, ..
        } = create_genesis_config_with_default_rent(MINT_LAMPORTS);
        genesis_config.fee_rate_governor = FeeRateGovernor::new(LAMPORTS_PER_SIGNATURE, 0);

        let rent = genesis_config.rent.clone();
        let elfs = [
            load_program_elf(ABI_V1_PROGRAM, SBPF_V3_E_FLAGS),
            load_program_elf(ABI_V2_PROGRAM, SBPF_V4_E_FLAGS),
        ];
        let mut deploy = |abi: Abi| {
            let program_id = Pubkey::new_unique();
            let accounts = bpf_loader_upgradeable_program_accounts(
                &program_id,
                &elfs[abi as usize],
                &Pubkey::new_unique(),
                &rent,
            );
            for (address, account) in accounts {
                genesis_config.add_account(address, account.into());
            }
            program_id
        };
        let programs = DeployedPrograms {
            token: Abi::ALL.map(&mut deploy),
            swap: Abi::ALL.map(&mut deploy),
            router: Abi::ALL.map(&mut deploy),
            stress: Abi::ALL.map(&mut deploy),
        };

        // Programs deployed at genesis become effective in the next slot.
        let (genesis_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
        let leader = *genesis_bank.leader();
        let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, genesis_bank, leader, 1);

        // ABIv2 must be enabled, and ABIv1 gets its strongest configuration:
        // the ABIv1 programs read their accounts through the SIMD-0449 account
        // pointers passed in the SIMD-0683 registers.
        for feature in [
            program_runtime_abiv2::id(),
            direct_account_pointers_in_program_input::id(),
            pass_input_metadata_in_vm_r3_r5::id(),
        ] {
            assert!(bank.feature_set.is_active(&feature));
        }

        Self {
            bank,
            programs,
            _bank_forks: bank_forks,
        }
    }

    pub fn store_account(&self, address: &Pubkey, account: &AccountSharedData) {
        self.bank.store_account(address, account);
    }

    pub fn store_owned_account(&self, owner: &Pubkey, data: &[u8]) -> Pubkey {
        let address = Pubkey::new_unique();
        let mut account = AccountSharedData::new(self.rent_exempt_lamports(data.len()), 0, owner);
        account.set_data_from_slice(data);
        self.store_account(&address, &account);
        address
    }

    pub fn fee_payer(&self) -> Keypair {
        let keypair = Keypair::new();
        self.store_account(
            &keypair.pubkey(),
            &AccountSharedData::new(FEE_PAYER_LAMPORTS, 0, &solana_sdk_ids::system_program::id()),
        );
        keypair
    }

    pub fn rent_exempt_lamports(&self, data_len: usize) -> u64 {
        self.bank.get_minimum_balance_for_rent_exemption(data_len)
    }

    /// Unset v1 limits default to zero, so all of them are set.
    pub fn transaction(
        &self,
        payer: &Keypair,
        compute_unit_limit: u32,
        instructions: &[Instruction],
    ) -> VersionedTransaction {
        let config = TransactionConfig::empty()
            .with_compute_unit_limit(compute_unit_limit)
            .with_priority_fee(
                u64::from(compute_unit_limit) * COMPUTE_UNIT_PRICE_MICRO_LAMPORTS
                    / MICRO_LAMPORTS_PER_LAMPORT,
            )
            .with_loaded_accounts_data_size_limit(MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES as u32);
        let message = v1::Message::try_compile_with_config(
            &payer.pubkey(),
            instructions,
            self.bank.last_blockhash(),
            config,
        )
        .unwrap();
        VersionedTransaction::try_new(VersionedMessage::V1(message), &[payer]).unwrap()
    }
}

fn load_program_elf(name: &str, expected_e_flags: u32) -> Vec<u8> {
    let directory = env::var_os("SBF_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/deploy"));
    let path = directory.join(name).with_extension("so");
    let elf = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "failed to read {}: {err}; build it as described in abi_v2_throughput/main.rs",
            path.display()
        )
    });
    let e_flags = elf
        .get(ELF_E_FLAGS)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .unwrap_or_else(|| panic!("{} is not an ELF file", path.display()));
    if e_flags != expected_e_flags {
        panic!(
            "{} has ELF e_flags {e_flags}, expected {expected_e_flags}; rebuild it as described \
             in abi_v2_throughput/main.rs",
            path.display()
        );
    }
    elf
}

pub struct PostState(Vec<(Pubkey, AccountSharedData)>);

impl PostState {
    pub fn data(&self, address: &Pubkey) -> &[u8] {
        self.0
            .iter()
            .find_map(|(key, account)| (key == address).then_some(account.data()))
            .unwrap_or_else(|| panic!("account {address} was not loaded"))
    }
}

pub type Verifier = Box<dyn Fn(usize, &PostState)>;

pub struct Scenario {
    pub transactions: Vec<VersionedTransaction>,
    pub verify: Verifier,
}

type BenchTransaction = RuntimeTransaction<ResolvedTransactionView<Vec<u8>>>;

#[derive(Debug)]
pub struct ExecutionFailure {
    index: usize,
    logs: Vec<String>,
    message: String,
}

impl fmt::Display for ExecutionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "transaction {} {}", self.index, self.message)?;
        for line in &self.logs {
            write!(f, "\n{line}")?;
        }
        Ok(())
    }
}

struct TransactionDatapoints {
    compute_units: u64,
    loaded_accounts_data_size: u32,
}

pub struct Harness {
    bench_bank: BenchBank,
    transactions: Vec<BenchTransaction>,
}

impl Harness {
    pub fn new(
        group: &str,
        variant: &str,
        bench_bank: BenchBank,
        scenario: Scenario,
    ) -> Result<Self, ExecutionFailure> {
        let Scenario {
            transactions,
            verify,
        } = scenario;
        let transactions = transactions
            .iter()
            .map(|transaction| sanitize(&bench_bank.bank, transaction))
            .collect();
        let harness = Self {
            bench_bank,
            transactions,
        };

        for _ in 0..PRIMING_RUNS {
            harness.execute_batch();
        }

        let transactions = harness.verify(&verify)?;
        let timings = harness.accumulate_timings();
        Datapoints {
            group,
            variant,
            transactions,
            timings,
        }
        .print();

        Ok(harness)
    }

    /// The timed region. Results are not committed, so every iteration starts
    /// from the same state; callers drop the output outside the timed region.
    pub fn execute_batch(&self) -> LoadAndExecuteTransactionsOutput {
        self.execute_batch_with(
            &mut ExecuteTimings::default(),
            /* is_recording */ false,
        )
    }

    fn execute_batch_with(
        &self,
        timings: &mut ExecuteTimings,
        is_recording: bool,
    ) -> LoadAndExecuteTransactionsOutput {
        load_and_execute(
            &self.bench_bank.bank,
            &self.transactions,
            timings,
            is_recording,
        )
    }

    fn verify(&self, verify: &Verifier) -> Result<Vec<TransactionDatapoints>, ExecutionFailure> {
        let output =
            self.execute_batch_with(&mut ExecuteTimings::default(), /* is_recording */ true);
        assert_eq!(output.processing_results.len(), self.transactions.len());
        output
            .processing_results
            .iter()
            .enumerate()
            .map(|(index, result)| {
                let executed = match result {
                    Ok(ProcessedTransaction::Executed(executed)) => executed,
                    Ok(other) => {
                        return Err(ExecutionFailure {
                            index,
                            logs: Vec::new(),
                            message: format!("was not executed: {other:?}"),
                        });
                    }
                    Err(err) => {
                        return Err(ExecutionFailure {
                            index,
                            logs: Vec::new(),
                            message: format!("was not processed: {err}"),
                        });
                    }
                };
                let details = &executed.execution_details;
                let logs = details.log_messages.as_deref().unwrap_or_default();
                if let Err(err) = &details.status {
                    return Err(ExecutionFailure {
                        index,
                        logs: logs.to_vec(),
                        message: format!("failed: {err}"),
                    });
                }
                let loaded_transaction = &executed.loaded_transaction;
                assert!(
                    loaded_transaction.loaded_accounts_data_size as usize
                        <= MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES
                );
                verify(index, &PostState(loaded_transaction.accounts.clone()));
                Ok(TransactionDatapoints {
                    compute_units: details.executed_units,
                    loaded_accounts_data_size: loaded_transaction.loaded_accounts_data_size,
                })
            })
            .collect()
    }

    fn accumulate_timings(&self) -> ExecuteTimings {
        let mut timings = ExecuteTimings::default();
        for _ in 0..TIMING_RUNS {
            let output = self.execute_batch_with(&mut timings, /* is_recording */ false);
            self.assert_all_succeeded(&output);
        }
        timings
    }

    fn assert_all_succeeded(&self, output: &LoadAndExecuteTransactionsOutput) {
        assert_eq!(output.processing_results.len(), self.transactions.len());
        for result in &output.processing_results {
            let Ok(ProcessedTransaction::Executed(executed)) = result else {
                panic!("transaction was not executed: {result:?}");
            };
            assert!(executed.execution_details.status.is_ok());
        }
    }
}

fn load_and_execute(
    bank: &Bank,
    transactions: &[BenchTransaction],
    timings: &mut ExecuteTimings,
    is_recording: bool,
) -> LoadAndExecuteTransactionsOutput {
    let batch = bank.prepare_sanitized_batch(transactions);
    bank.load_and_execute_transactions(
        &batch,
        MAX_PROCESSING_AGE,
        timings,
        &mut TransactionErrorMetrics::default(),
        TransactionProcessingConfig {
            account_overrides: None,
            log_messages_bytes_limit: None,
            limit_to_load_programs: true,
            recording_config: ExecutionRecordingConfig::new_single_setting(is_recording),
            drop_on_failure: false,
            all_or_nothing: false,
            strict_nonce_size_check: true,
            drop_noop_transactions: true,
            drop_bail_out_transactions: true,
        },
    )
}

/// Signatures are not verified, since sigverify is ABI independent.
fn sanitize(bank: &Bank, transaction: &VersionedTransaction) -> BenchTransaction {
    let bytes = wincode::serialize(transaction).unwrap();
    assert!(bytes.len() <= v1::MAX_TRANSACTION_SIZE);
    let view = UnsanitizedTransactionView::try_new_unsanitized(bytes).unwrap();
    let sanitized = bank
        .verify_transaction(view, TransactionVerificationMode::HashOnly)
        .unwrap();

    let lock_limit = bank
        .get_transaction_account_lock_limits()
        .for_version(SVMStaticMessage::version(&sanitized))
        .unwrap();
    assert!(sanitized.account_keys().len() <= lock_limit);
    assert!(sanitized.num_instructions() <= MAX_INSTRUCTION_TRACE_LENGTH);
    sanitized
}

struct Datapoints<'a> {
    group: &'a str,
    variant: &'a str,
    transactions: Vec<TransactionDatapoints>,
    timings: ExecuteTimings,
}

impl Datapoints<'_> {
    fn print(&self) {
        print_header();

        let runs = (TIMING_RUNS * self.transactions.len()) as f64;
        let per_transaction = |micros: u64| format!("{:.3}", micros as f64 / runs);
        let metric = |timing: ExecuteTimingType| per_transaction(self.timings.metrics[timing].0);
        let details = &self.timings.details;
        let transactions = self.transactions.iter();
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            self.group,
            self.variant,
            self.transactions.len(),
            range(transactions.clone().map(|tx| tx.compute_units)),
            range(transactions.map(|tx| u64::from(tx.loaded_accounts_data_size) / 1024)),
            metric(ExecuteTimingType::CheckUs),
            metric(ExecuteTimingType::LoadUs),
            metric(ExecuteTimingType::ExecuteUs),
            per_transaction(details.serialize_us.0),
            per_transaction(details.create_vm_us.0),
            per_transaction(details.execute_us.0),
            per_transaction(details.deserialize_us.0),
        );
    }
}

fn print_header() {
    static HEADER: Once = Once::new();
    HEADER.call_once(|| {
        println!(
            "\n| group | variant | txs | CU/tx | loaded KiB/tx | check µs/tx | load µs/tx | \
             execute µs/tx | serialize µs/tx | create_vm µs/tx | vm µs/tx | deserialize µs/tx |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    });
}

fn range(values: impl Iterator<Item = u64> + Clone) -> String {
    let min = values.clone().min().unwrap_or_default();
    let max = values.max().unwrap_or_default();
    if min == max {
        min.to_string()
    } else {
        format!("{min}-{max}")
    }
}
