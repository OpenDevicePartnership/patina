//! Macros for interacting with allocators.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

/// Macro to iterate over all static allocators and execute an expression for each.
/// Returns `true` if any allocator returns `true` from the expression.
/// The variable `$alloc` is available in the expression and represents each allocator.
#[cfg(test)]
macro_rules! for_each_static_allocator {
    ($alloc:ident => $action:expr) => {{
        $crate::allocator::STATIC_ALLOCATORS.iter().any(|(alloc_ref, _)| {
            let $alloc = *alloc_ref;
            $action
        })
    }};
}

/// Macro to match a memory type and execute an action on the corresponding static allocator.
/// Falls back to a default expression if the memory type doesn't match any static allocator.
///
/// # Example
/// ```ignore
/// match_static_allocator!(memory_type, alloc => alloc.get_memory_ranges().collect(), {
///     // Fallback for non-static allocators
///     Vec::new()
/// })
/// ```
macro_rules! match_static_allocator {
    ($memory_type:expr, $alloc:ident => $action:expr, $fallback:expr) => {{
        let mut result = None;
        for (alloc_ref, mem_type) in $crate::allocator::STATIC_ALLOCATORS.iter() {
            if *mem_type == $memory_type {
                let $alloc = *alloc_ref;
                result = Some($action);
                break;
            }
        }
        match result {
            Some(value) => value,
            None => $fallback,
        }
    }};
}
