//! Benchmarks for the delete operations in various data structures.
//!
//! This benchmark tests the performance performing random delete operations on the supported data structures in this
//! crate, including Red-Black Trees (RBT) and Binary Search Trees (BST).
//!
//! ## Benchmark execution
//!
//! Running this exact benchmark can be done with the following command:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_delete`
//!
//! If you wish to run a subset of benchmarks in this file, you can filter them by name:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_delete -- <filter>`
//!
//! ## Examples
//!
//! ```bash
//! > cargo make bench -p patina_internal_core --bench bench_delete -- rbt
//! > cargo make bench -p patina_internal_core --bench bench_delete -- 32bit
//! > cargo make bench -p patina_internal_core --bench bench_delete
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use patina_internal_core::collections::{Bst, Rbt, SliceKey, node_size};
use rand::{RngExt, seq::SliceRandom};
use ruint::Uint;
use std::{collections::HashSet, hash::Hash};

const MAX_SIZE: usize = 4096;
fn tree_memory<T: SliceKey>() -> &'static mut [u8] {
    Box::leak(vec![0; (MAX_SIZE + 1) * node_size::<T>() - 1].into_boxed_slice())
}

// The size of MemorySpaceDescriptor
type U384 = Uint<384, 6>;

fn random_numbers<D>(min: D, max: D) -> Vec<D>
where
    D: Copy + Eq + std::cmp::PartialOrd + Hash + rand::distr::uniform::SampleUniform,
{
    let mut rng = rand::rng();
    let mut nums: HashSet<D> = HashSet::new();
    while nums.len() < MAX_SIZE {
        let num: D = rng.random_range(min..=max);
        nums.insert(num);
    }
    nums.into_iter().collect()
}

fn benchmark_delete_function(c: &mut Criterion) {
    let mut group = c.benchmark_group("delete");
    let nums = random_numbers::<u32>(0, 100_000);
    let mut nums_shuffled = nums.clone();
    nums_shuffled.shuffle(&mut rand::rng());
    // RBT 32bit
    group.bench_function(BenchmarkId::new("rbt", "32bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut rbt, _): (Rbt<u32>, usize) = Rbt::with_capacity(tree_memory::<u32>());
                for i in &nums {
                    rbt.add(*i).unwrap();
                }
                rbt
            },
            |rbt| {
                for i in &nums {
                    rbt.delete(i.key()).unwrap();
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    // BST 32bit
    group.bench_function(BenchmarkId::new("bst", "32bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut bst, _): (Bst<u32>, usize) = Bst::with_capacity(tree_memory::<u32>());
                for i in &nums {
                    bst.add(*i).unwrap();
                }
                bst
            },
            |bst| {
                for i in &nums_shuffled {
                    if bst.delete(i.key()).is_err() {
                        std::println!("{}", nums.len());
                        std::println!("{nums:?}");
                        std::println!("{}", nums_shuffled.len());
                        std::println!("{nums_shuffled:?}");
                        panic!("Failed to delete {i}");
                    }
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    let nums = random_numbers::<u128>(0, 100_000);
    let mut nums_shuffled = nums.clone();
    nums_shuffled.shuffle(&mut rand::rng());
    // RBT 128bit
    group.bench_function(BenchmarkId::new("rbt", "128bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut rbt, _): (Rbt<u128>, usize) = Rbt::with_capacity(tree_memory::<u128>());
                for i in &nums {
                    rbt.add(*i).unwrap();
                }
                rbt
            },
            |rbt| {
                for i in &nums {
                    rbt.delete(i.key()).unwrap();
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    // BST u128bit
    group.bench_function(BenchmarkId::new("bst", "128bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut bst, _): (Bst<u128>, usize) = Bst::with_capacity(tree_memory::<u128>());
                for i in &nums {
                    bst.add(*i).unwrap();
                }
                bst
            },
            |bst| {
                for i in &nums_shuffled {
                    bst.delete(i.key()).unwrap();
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    let nums = random_numbers::<u32>(0, 100_000);
    let nums = nums.into_iter().map(|x| Uint::from(x)).collect::<Vec<U384>>();
    let mut nums_shuffled = nums.clone();
    nums_shuffled.shuffle(&mut rand::rng());

    // RBT 384bit
    group.bench_function(BenchmarkId::new("rbt", "384bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut rbt, _): (Rbt<U384>, usize) = Rbt::with_capacity(tree_memory::<U384>());
                for i in &nums {
                    rbt.add(*i).unwrap();
                }
                rbt
            },
            |rbt| {
                for i in &nums {
                    rbt.delete(i.key()).unwrap();
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    // // BST 384bit
    group.bench_function(BenchmarkId::new("bst", "384bit"), |b| {
        b.iter_batched_ref(
            || {
                let (mut bst, _): (Bst<U384>, usize) = Bst::with_capacity(tree_memory::<U384>());
                for i in &nums {
                    bst.add(*i).unwrap();
                }
                bst
            },
            |bst| {
                for i in &nums_shuffled {
                    bst.delete(i.key()).unwrap();
                }
            },
            criterion::BatchSize::PerIteration,
        );
    });

    group.finish();
}

criterion_group!(benches, benchmark_delete_function);
criterion_main!(benches);
