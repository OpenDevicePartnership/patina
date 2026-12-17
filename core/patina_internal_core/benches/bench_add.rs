//! Benchmarks for the add operations in various data structures.
//!
//! This benchmark tests the performance performing random add operations on the supported data structures in this
//! crate, including Red-Black Trees (RBT) and Binary Search Trees (BST).
//!
//! ## Benchmark execution
//!
//! Running this exact benchmark can be done with the following command:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_add`
//!
//! If you wish to run a subset of benchmarks in this file, you can filter them by name:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_add -- <filter>`
//!
//! ## Examples
//!
//! ```bash
//! > cargo make bench -p patina_internal_core --bench bench_add -- rbt
//! > cargo make bench -p patina_internal_core --bench bench_add -- 32bit
//! > cargo make bench -p patina_internal_core --bench bench_add
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use patina_internal_core::collections::{Bst, Rbt, node_size};
use rand::RngExt;
use ruint::Uint;
use std::{collections::HashSet, hash::Hash};

const MAX_SIZE: usize = 4096;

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

pub fn benchmark_add_function(c: &mut Criterion) {
    let mut group = c.benchmark_group("add");
    let nums = random_numbers::<u32>(0, 100_000);
    group.bench_with_input(BenchmarkId::new("rbt", "32bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<u32>() - 1];
            let (mut rbt, _): (Rbt<u32>, usize) = Rbt::with_capacity(&mut mem);

            for i in nums {
                rbt.add(*i).unwrap();
            }
        });
    });

    group.bench_with_input(BenchmarkId::new("bst", "32bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<u32>() - 1];
            let (mut bst, _): (Bst<u32>, usize) = Bst::with_capacity(&mut mem);

            for i in nums {
                bst.add(*i).unwrap();
            }
        });
    });

    let nums = random_numbers::<i128>(0, 100_000);

    group.bench_with_input(BenchmarkId::new("rbt", "128bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<i128>() - 1];
            let (mut rbt, _): (Rbt<i128>, usize) = Rbt::with_capacity(&mut mem);

            for i in nums {
                rbt.add(*i).unwrap();
            }
        });
    });

    group.bench_with_input(BenchmarkId::new("bst", "128bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<i128>() - 1];
            let (mut bst, _): (Bst<i128>, usize) = Bst::with_capacity(&mut mem);

            for i in nums {
                bst.add(*i).unwrap();
            }
        });
    });

    let nums = random_numbers::<u32>(0, 100_000);

    group.bench_with_input(BenchmarkId::new("rbt", "384bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<U384>() - 1];
            let (mut rbt, _): (Rbt<U384>, usize) = Rbt::with_capacity(&mut mem);

            for i in nums {
                rbt.add(Uint::from(*i)).unwrap();
            }
        });
    });

    group.bench_with_input(BenchmarkId::new("bst", "384bit"), &nums, |b, nums| {
        b.iter(|| {
            let mut mem = [0; (MAX_SIZE + 1) * node_size::<U384>() - 1];
            let (mut bst, _): (Bst<U384>, usize) = Bst::with_capacity(&mut mem);

            for i in nums {
                bst.add(Uint::from(*i)).unwrap();
            }
        });
    });

    group.finish();
}

criterion_group!(benches, benchmark_add_function);
criterion_main!(benches);
