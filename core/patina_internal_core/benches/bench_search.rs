//! Benchmarks for the search operations in various data structures.
//!
//! This benchmark tests the performance performing random search operations on the supported data structures in this
//! crate, including Red-Black Trees (RBT) and Binary Search Trees (BST).
//!
//! ## Benchmark execution
//!
//! Running this exact benchmark can be done with the following command:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_search`
//!
//! If you wish to run a subset of benchmarks in this file, you can filter them by name:
//!
//! `> cargo make bench -p patina_internal_core --bench bench_search -- <filter>`
//!
//! ## Examples
//!
//! ```bash
//! > cargo make bench -p patina_internal_core --bench bench_search -- rbt
//! > cargo make bench -p patina_internal_core --bench bench_search -- 32bit
//! > cargo make bench -p patina_internal_core --bench bench_search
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

const MAX_SIZE: usize = 200;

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

fn benchmark_search_function(c: &mut Criterion) {
    let mut group = c.benchmark_group("search");
    let nums = random_numbers::<u32>(0, 100_000);

    // RBT 32bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<u32>() - 1];
    let (mut rbt, _): (Rbt<u32>, usize) = Rbt::with_capacity(&mut mem);
    for i in &nums {
        rbt.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("rbt", "32bit"), &rbt, |b, rbt| {
        b.iter(|| {
            for i in &nums {
                rbt.get(i).unwrap();
            }
        });
    });

    // BST 32bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<u32>() - 1];
    let (mut bst, _): (Bst<u32>, usize) = Bst::with_capacity(&mut mem);
    for i in &nums {
        bst.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("bst", "32bit"), &bst, |b, bst| {
        b.iter(|| {
            for i in &nums {
                bst.get(i).unwrap();
            }
        });
    });

    // 128bit nums
    let nums = random_numbers::<i128>(0, 100_000);

    // RBT 128bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<i128>() - 1];
    let (mut rbt, _): (Rbt<i128>, usize) = Rbt::with_capacity(&mut mem);
    for i in &nums {
        rbt.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("rbt", "128bit"), &rbt, |b, rbt| {
        b.iter(|| {
            for i in &nums {
                rbt.get(i).unwrap();
            }
        });
    });

    // BST 128bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<i128>() - 1];
    let (mut bst, _): (Bst<i128>, usize) = Bst::with_capacity(&mut mem);
    for i in &nums {
        bst.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("bst", "128bit"), &bst, |b, bst| {
        b.iter(|| {
            for i in &nums {
                bst.get(i).unwrap();
            }
        });
    });

    // u64 nums (converted into 384bit)
    let nums = random_numbers::<u32>(0, 100_000);
    let nums = nums.into_iter().map(|x| Uint::from(x)).collect::<Vec<U384>>();

    // RBT 384bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<U384>() - 1];
    let (mut rbt, _): (Rbt<U384>, usize) = Rbt::with_capacity(&mut mem);

    for i in &nums {
        rbt.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("rbt", "384bit"), &rbt, |b, rbt| {
        b.iter(|| {
            for i in &nums {
                rbt.get(i).unwrap();
            }
        });
    });

    // BST 384bit
    let mut mem = [0; (MAX_SIZE + 1) * node_size::<U384>() - 1];
    let (mut bst, _): (Bst<U384>, usize) = Bst::with_capacity(&mut mem);
    for i in &nums {
        bst.add(*i).unwrap();
    }
    group.bench_with_input(BenchmarkId::new("bst", "384bit"), &bst, |b, bst| {
        b.iter(|| {
            for i in &nums {
                bst.get(i).unwrap();
            }
        });
    });

    group.finish();
}

criterion_group!(benches, benchmark_search_function);
criterion_main!(benches);
