//! Transaction throughput of ABIv1 vs ABIv2 programs.
//!
//! From `programs/sbf`:
//!
//! ```sh
//! cargo build-sbf --arch v3 --manifest-path rust/abi_bench_v1/Cargo.toml
//! cargo build-sbf --arch v3 --abi-v2 --manifest-path rust/abi_bench_v2/Cargo.toml
//! SBF_OUT_DIR=target/deploy cargo bench --features abi-v2 --bench abi_v2_throughput
//! ```

#![allow(clippy::arithmetic_side_effects)]

mod harness;
mod pool;
mod router;
mod stress;
mod swap;
mod token;

use {
    crate::{
        harness::{BenchBank, Harness, Scenario},
        router::{ROUTER_BATCH_SIZE, RouterVariant},
        stress::{HUGE_TRANSACTION_BATCH_SIZE, LARGE_ACCOUNT_BATCH_SIZE},
        swap::{SWAP_BATCH_SIZE, SwapVariant},
        token::TOKEN_BATCH_SIZE,
    },
    criterion::{
        BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main,
        measurement::WallTime,
    },
    solana_sbf_rust_abi_bench_dep::stress::TouchMode,
    std::time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Abi {
    V1,
    V2,
}

impl Abi {
    const ALL: [Abi; 2] = [Abi::V1, Abi::V2];

    fn label(self) -> &'static str {
        match self {
            Abi::V1 => "abiv1",
            Abi::V2 => "abiv2",
        }
    }
}

fn bench_variant(
    group: &mut BenchmarkGroup<'_, WallTime>,
    group_name: &str,
    variant: &str,
    build: impl FnOnce(&BenchBank) -> Scenario,
) {
    let mut build = Some(build);
    let mut harness = None;
    group.bench_function(variant, |bencher| {
        let harness = harness.get_or_insert_with(|| {
            let bench_bank = BenchBank::new();
            let build = build.take().unwrap();
            let scenario = build(&bench_bank);
            Harness::new(group_name, variant, bench_bank, scenario)
                .unwrap_or_else(|failure| panic!("{group_name}/{variant}: {failure}"))
        });
        bencher.iter_with_large_drop(|| harness.execute_batch());
    });
}

fn bench_token(criterion: &mut Criterion) {
    let group_name = "token_transfer_checked";
    let mut group = criterion.benchmark_group(group_name);
    group.throughput(Throughput::Elements(TOKEN_BATCH_SIZE as u64));
    for abi in Abi::ALL {
        bench_variant(&mut group, group_name, abi.label(), |bench_bank| {
            token::transfer_checked_scenario(bench_bank, abi)
        });
    }
    group.finish();
}

fn bench_swap(criterion: &mut Criterion) {
    let group_name = "swap";
    let mut group = criterion.benchmark_group(group_name);
    group.throughput(Throughput::Elements(SWAP_BATCH_SIZE as u64));
    for variant in SwapVariant::ALL {
        bench_variant(&mut group, group_name, variant.label(), |bench_bank| {
            swap::swap_scenario(bench_bank, variant)
        });
    }
    group.finish();
}

fn bench_router(criterion: &mut Criterion) {
    let group_name = "router";
    let mut group = criterion.benchmark_group(group_name);
    group.throughput(Throughput::Elements(ROUTER_BATCH_SIZE as u64));
    for variant in RouterVariant::ALL {
        bench_variant(&mut group, group_name, variant.label(), |bench_bank| {
            router::router_scenario(bench_bank, variant)
        });
    }
    group.finish();
}

fn bench_large_accounts(criterion: &mut Criterion) {
    for mode in [
        TouchMode::Read,
        TouchMode::ReadWritable,
        TouchMode::Write,
        TouchMode::Grow,
    ] {
        let group_name = format!("large_accounts_{}", stress::touch_mode_label(mode));
        let mut group = criterion.benchmark_group(&group_name);
        group.throughput(Throughput::Elements(LARGE_ACCOUNT_BATCH_SIZE as u64));
        group.sample_size(10);
        group.measurement_time(Duration::from_secs(20));
        for abi in Abi::ALL {
            bench_variant(&mut group, &group_name, abi.label(), |bench_bank| {
                stress::large_accounts_scenario(bench_bank, abi, mode)
            });
        }
        group.finish();
    }
}

fn bench_huge_transactions(criterion: &mut Criterion) {
    type BuildScenario = fn(&BenchBank, Abi) -> Scenario;
    let scenarios: [(&str, BuildScenario); 3] = [
        ("max_accounts", stress::max_accounts_scenario),
        ("max_instructions", stress::max_instructions_scenario),
        (
            "max_instruction_data",
            stress::max_instruction_data_scenario,
        ),
    ];
    for (group_name, build) in scenarios {
        let mut group = criterion.benchmark_group(group_name);
        group.throughput(Throughput::Elements(HUGE_TRANSACTION_BATCH_SIZE as u64));
        for abi in Abi::ALL {
            bench_variant(&mut group, group_name, abi.label(), |bench_bank| {
                build(bench_bank, abi)
            });
        }
        group.finish();
    }
}

fn criterion_config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_secs(3))
        .measurement_time(Duration::from_secs(10))
}

criterion_group!(
    name = benches;
    config = criterion_config();
    targets = bench_token, bench_swap, bench_router, bench_large_accounts, bench_huge_transactions
);
criterion_main!(benches);
