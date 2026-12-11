//! `FETCH_POLICY` request handler.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use core::num::NonZeroUsize;
use patina::standard::efi;

use patina::{
    UEFI_PAGE_SIZE, align_up, management_mode::protocol::mm_supervisor_request::MmSupervisorRequestHeader,
    uefi_size_to_pages,
};

use crate::{
    error::{MmSupervisorError, MmSupervisorResult},
    handlers::UnblockedMemoryTracker,
    intrinsics::read_cr3,
    memory::mmram::is_range_inside_mmram,
    policy::{MemDescriptorV1_0, PolicyGate, PolicyGateError},
    state::security_state,
};

/// The state a `FETCH_POLICY` request reads and the effects it has.
trait FetchPolicyContext {
    /// The policy gate type.
    type Gate;

    /// Returns the policy gate, or `None` if none was installed.
    fn policy_gate(&self) -> Option<&Self::Gate>;
    /// Returns whether the gate is locked, which selects verify over snapshot.
    fn is_locked(&self, gate: &Self::Gate) -> bool;
    /// Records the memory policy baseline on the first fetch, before the gate locks.
    fn take_snapshot(&self, gate: &Self::Gate) -> MmSupervisorResult<()>;
    /// Refuses any further unblock requests.
    fn lock_unblocked_memory(&self);
    /// Re-walks the page table and compares it against the recorded baseline.
    fn verify_snapshot(&self, gate: &Self::Gate) -> Result<(), efi::Status>;
    /// Writes the merged firmware and memory policy into `destination`, returning the byte count.
    fn fetch_policy(&self, gate: &Self::Gate, destination: &mut [u8]) -> MmSupervisorResult<usize>;
}

/// The [`FetchPolicyContext`] backed by the supervisor's global state.
struct SupervisorFetchPolicyContext<'a> {
    /// The installed policy gate, if initialization installed one.
    gate: Option<&'a PolicyGate>,
    /// Tracker that stops accepting unblock requests once the gate locks.
    unblocked_tracker: &'a UnblockedMemoryTracker,
}

impl FetchPolicyContext for SupervisorFetchPolicyContext<'_> {
    type Gate = PolicyGate;

    fn policy_gate(&self) -> Option<&Self::Gate> {
        self.gate
    }

    fn is_locked(&self, gate: &Self::Gate) -> bool {
        gate.is_locked()
    }

    fn take_snapshot(&self, gate: &Self::Gate) -> MmSupervisorResult<()> {
        // SAFETY: CR3 points to the active page table in MM, and initialization configured the
        // memory policy buffer.
        unsafe { gate.take_snapshot(read_cr3(), is_range_inside_mmram) }.map(|_| ())
    }

    fn lock_unblocked_memory(&self) {
        self.unblocked_tracker.set_core_init_complete();
    }

    fn verify_snapshot(&self, gate: &Self::Gate) -> Result<(), efi::Status> {
        verify_policy_snapshot(&SupervisorSnapshotVerificationContext { gate, cr3: read_cr3() })
    }

    fn fetch_policy(&self, gate: &Self::Gate, destination: &mut [u8]) -> MmSupervisorResult<usize> {
        // SAFETY: `destination` is a mutable slice, so it is writable for its full length.
        unsafe { gate.fetch_and_update_policy(destination.as_mut_ptr(), destination.len()) }
    }
}

/// The scratch allocation and comparison a snapshot verification needs.
trait SnapshotVerificationContext {
    /// Returns the number of descriptors in the recorded baseline, or `None` if there is none.
    fn snapshot_count(&self) -> Option<usize>;
    /// Allocates `pages` of scratch for a fresh page table walk.
    fn allocate_scratch(&self, pages: NonZeroUsize) -> Result<u64, ()>;
    /// Walks the page table into `scratch` and compares it against the baseline.
    fn verify_snapshot(&self, scratch: *mut MemDescriptorV1_0, max_count: usize) -> MmSupervisorResult<()>;
    /// Frees the scratch pages. Runs whether or not the comparison passed.
    fn free_scratch(&self, base: u64, pages: NonZeroUsize) -> Result<(), ()>;
}

/// The [`SnapshotVerificationContext`] backed by the supervisor's page allocator.
struct SupervisorSnapshotVerificationContext<'a> {
    /// The gate holding the baseline to compare against.
    gate: &'a PolicyGate,
    /// The active page table root for this MM invocation.
    cr3: u64,
}

impl SnapshotVerificationContext for SupervisorSnapshotVerificationContext<'_> {
    fn snapshot_count(&self) -> Option<usize> {
        self.gate.snapshot_count()
    }

    fn allocate_scratch(&self, pages: NonZeroUsize) -> Result<u64, ()> {
        security_state().page_allocator().allocate_pages(pages).map_err(|err| {
            log::error!("verify_policy_snapshot: failed to allocate scratch buffer: {err:?}");
        })
    }

    fn verify_snapshot(&self, scratch: *mut MemDescriptorV1_0, max_count: usize) -> MmSupervisorResult<()> {
        // SAFETY: `scratch` was allocated by the page allocator for `max_count` descriptors, and
        // CR3 identifies the active, stable page table for this MM invocation.
        unsafe { self.gate.verify_snapshot(self.cr3, is_range_inside_mmram, scratch, max_count) }
    }

    fn free_scratch(&self, base: u64, pages: NonZeroUsize) -> Result<(), ()> {
        security_state()
            .page_allocator()
            .free_pages(patina::PageFrameNumber::from_base_address((base) as usize).map_err(|_| ())?, pages)
            .map_err(|err| {
                log::error!("verify_policy_snapshot: failed to free scratch buffer: {err:?}");
            })
    }
}

/// Handles a `FETCH_POLICY` request by returning the merged firmware and memory policy.
///
/// 1. Before lock, the call takes the memory policy snapshot and closes the unblock memory
///    channel. Whichever of `MmReadyToLock` and `FETCH_POLICY` comes first does this.
/// 2. After lock, the call walks the page table again and compares it with the snapshot. Any
///    difference is a security violation.
/// 3. The snapshot is merged with the firmware policy blob and written to `comm_buffer`:
///
/// ```text
/// |----------------------------------|
/// | MmSupervisorRequestHeader (24 B) |
/// |----------------------------------|
/// | SecurePolicyDataV1_0 + payload   |  <- firmware policy blob
/// |----------------------------------|
/// | MemDescriptorV1_0[0..N]          |  <- memory policy snapshot
/// |----------------------------------|
/// ```
///
/// ## Safety
///
/// `comm_buffer` must be null or point to `*comm_buffer_size` bytes that are readable and
/// writable for the duration of the call.
pub(super) unsafe fn handle_fetch_policy(comm_buffer: *mut u8, comm_buffer_size: &mut usize) -> efi::Status {
    if comm_buffer.is_null() {
        log::error!("FETCH_POLICY: communication buffer is null");
        *comm_buffer_size = MmSupervisorRequestHeader::SIZE;
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: `comm_buffer` is non-null, and the caller guarantees `*comm_buffer_size` readable
    // and writable bytes.
    let buffer = unsafe { core::slice::from_raw_parts_mut(comm_buffer, *comm_buffer_size) };
    let context = SupervisorFetchPolicyContext {
        gate: security_state().policy_gate(),
        unblocked_tracker: security_state().unblocked_tracker(),
    };
    let (status, response_size) = process_fetch_policy(buffer, &context);
    *comm_buffer_size = response_size;
    status
}

/// Serves a `FETCH_POLICY` request into `comm_buffer`, returning the status and the number of
/// bytes the response occupies.
fn process_fetch_policy<C: FetchPolicyContext>(comm_buffer: &mut [u8], context: &C) -> (efi::Status, usize) {
    let Some(payload) = comm_buffer.get_mut(MmSupervisorRequestHeader::SIZE..) else {
        log::error!("FETCH_POLICY: communication buffer is too small for the request header");
        return (efi::Status::BUFFER_TOO_SMALL, MmSupervisorRequestHeader::SIZE);
    };

    let Some(gate) = context.policy_gate() else {
        log::error!("FETCH_POLICY: policy gate not initialized");
        return (efi::Status::NOT_READY, MmSupervisorRequestHeader::SIZE);
    };

    // Steps 1 and 2: after lock, verify against the snapshot; before lock, take it and lock.
    if context.is_locked(gate) {
        if let Err(status) = context.verify_snapshot(gate) {
            return (status, MmSupervisorRequestHeader::SIZE);
        }
    } else {
        log::info!("FETCH_POLICY: not yet locked - taking snapshot and locking now");
        if let Err(err) = context.take_snapshot(gate) {
            log::error!("FETCH_POLICY: take_snapshot failed: {err:?}");
            return (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE);
        }
        context.lock_unblocked_memory();
    }

    // Step 3: write the merged policy after the header.
    let payload_written = match context.fetch_policy(gate, payload) {
        Ok(written) => written,
        Err(MmSupervisorError::PolicyGate(PolicyGateError::BufferTooSmall)) => {
            log::error!("FETCH_POLICY: communication buffer is too small for the policy");
            return (efi::Status::BUFFER_TOO_SMALL, MmSupervisorRequestHeader::SIZE);
        }
        Err(err) => {
            log::error!("FETCH_POLICY: fetch_and_update_policy unexpected error: {err:?}");
            return (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE);
        }
    };

    if payload_written > payload.len() {
        log::error!(
            "FETCH_POLICY: policy writer reported {payload_written} bytes for a {}-byte destination",
            payload.len()
        );
        return (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE);
    }

    let total_response = MmSupervisorRequestHeader::SIZE + payload_written;
    log::debug!(
        "FETCH_POLICY: response {} bytes (header={}, payload={})",
        total_response,
        MmSupervisorRequestHeader::SIZE,
        payload_written
    );

    (efi::Status::SUCCESS, total_response)
}

/// Walks the page table into a scratch buffer and compares it with the gate's snapshot.
///
/// Checks:
/// - A snapshot has been taken.
/// - The scratch buffer size does not overflow, and the buffer can be allocated.
/// - The fresh walk matches the snapshot.
/// - The scratch buffer is freed.
///
/// ## Errors
///
/// Returns `SECURITY_VIOLATION` if there is no snapshot or the tables differ,
/// `OUT_OF_RESOURCES` if the scratch buffer cannot be allocated, and `DEVICE_ERROR` if a size
/// overflows or the scratch buffer cannot be freed.
fn verify_policy_snapshot<C: SnapshotVerificationContext>(context: &C) -> Result<(), efi::Status> {
    let Some(saved_count) = context.snapshot_count() else {
        // A locked gate with no snapshot cannot pass verification.
        log::error!("verify_policy_snapshot: no snapshot to verify against");
        return Err(efi::Status::SECURITY_VIOLATION);
    };

    let desc_size = core::mem::size_of::<MemDescriptorV1_0>();
    let needed_bytes = saved_count.checked_mul(desc_size).ok_or_else(|| {
        log::error!("verify_policy_snapshot: descriptor count overflow");
        efi::Status::DEVICE_ERROR
    })?;
    let aligned_bytes = align_up(needed_bytes, UEFI_PAGE_SIZE).map_err(|err| {
        log::error!("verify_policy_snapshot: failed to align scratch buffer size: {err:?}");
        efi::Status::DEVICE_ERROR
    })?;
    let needed_pages = NonZeroUsize::new(uefi_size_to_pages!(aligned_bytes)).ok_or_else(|| {
        log::error!("verify_policy_snapshot: cannot allocate empty scratch storage");
        efi::Status::OUT_OF_RESOURCES
    })?;

    let scratch_base = context.allocate_scratch(needed_pages).map_err(|()| efi::Status::OUT_OF_RESOURCES)?;

    let scratch_ptr = scratch_base as *mut MemDescriptorV1_0;
    let scratch_max_count = aligned_bytes / desc_size;

    let result = context.verify_snapshot(scratch_ptr, scratch_max_count);

    let free_result = context.free_scratch(scratch_base, needed_pages);

    if let Err(err) = result {
        log::error!("verify_policy_snapshot: snapshot verification failed: {err:?}");
        return Err(efi::Status::SECURITY_VIOLATION);
    }
    if free_result.is_err() {
        return Err(efi::Status::DEVICE_ERROR);
    }

    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::cell::Cell;

    use super::*;
    use crate::policy::SecurePolicyDataV1_0;

    struct TestGate {
        locked: bool,
    }

    struct TestFetchPolicyContext {
        gate: Option<TestGate>,
        snapshot_result: MmSupervisorResult<()>,
        verification_result: Result<(), efi::Status>,
        fetch_result: MmSupervisorResult<usize>,
        payload: &'static [u8],
        gate_lookups: Cell<usize>,
        snapshot_calls: Cell<usize>,
        lock_unblocked_memory_calls: Cell<usize>,
        verification_calls: Cell<usize>,
        fetch_calls: Cell<usize>,
    }

    struct TestSnapshotVerificationContext {
        snapshot_count: Option<usize>,
        allocation_result: Result<u64, ()>,
        verification_result: MmSupervisorResult<()>,
        free_result: Result<(), ()>,
        allocated_pages: Cell<Option<usize>>,
        scratch: Cell<Option<(*mut MemDescriptorV1_0, usize)>>,
        freed: Cell<Option<(u64, usize)>>,
    }

    impl TestSnapshotVerificationContext {
        fn new(snapshot_count: Option<usize>) -> Self {
            Self {
                snapshot_count,
                allocation_result: Ok(0x1000),
                verification_result: Ok(()),
                free_result: Ok(()),
                allocated_pages: Cell::new(None),
                scratch: Cell::new(None),
                freed: Cell::new(None),
            }
        }
    }

    impl SnapshotVerificationContext for TestSnapshotVerificationContext {
        fn snapshot_count(&self) -> Option<usize> {
            self.snapshot_count
        }

        fn allocate_scratch(&self, pages: NonZeroUsize) -> Result<u64, ()> {
            self.allocated_pages.set(Some(pages.get()));
            self.allocation_result
        }

        fn verify_snapshot(&self, scratch: *mut MemDescriptorV1_0, max_count: usize) -> MmSupervisorResult<()> {
            self.scratch.set(Some((scratch, max_count)));
            self.verification_result
        }

        fn free_scratch(&self, base: u64, pages: NonZeroUsize) -> Result<(), ()> {
            self.freed.set(Some((base, pages.get())));
            self.free_result
        }
    }

    impl TestFetchPolicyContext {
        fn unlocked() -> Self {
            Self {
                gate: Some(TestGate { locked: false }),
                snapshot_result: Ok(()),
                verification_result: Ok(()),
                fetch_result: Ok(0),
                payload: &[],
                gate_lookups: Cell::new(0),
                snapshot_calls: Cell::new(0),
                lock_unblocked_memory_calls: Cell::new(0),
                verification_calls: Cell::new(0),
                fetch_calls: Cell::new(0),
            }
        }
    }

    impl FetchPolicyContext for TestFetchPolicyContext {
        type Gate = TestGate;

        fn policy_gate(&self) -> Option<&Self::Gate> {
            self.gate_lookups.set(self.gate_lookups.get() + 1);
            self.gate.as_ref()
        }

        fn is_locked(&self, gate: &Self::Gate) -> bool {
            gate.locked
        }

        fn take_snapshot(&self, _gate: &Self::Gate) -> MmSupervisorResult<()> {
            self.snapshot_calls.set(self.snapshot_calls.get() + 1);
            self.snapshot_result
        }

        fn lock_unblocked_memory(&self) {
            self.lock_unblocked_memory_calls.set(self.lock_unblocked_memory_calls.get() + 1);
        }

        fn verify_snapshot(&self, _gate: &Self::Gate) -> Result<(), efi::Status> {
            self.verification_calls.set(self.verification_calls.get() + 1);
            self.verification_result
        }

        fn fetch_policy(&self, _gate: &Self::Gate, destination: &mut [u8]) -> MmSupervisorResult<usize> {
            self.fetch_calls.set(self.fetch_calls.get() + 1);
            if let Ok(written) = self.fetch_result {
                let Some(source) = self.payload.get(..written) else {
                    return self.fetch_result;
                };
                let Some(target) = destination.get_mut(..written) else {
                    return self.fetch_result;
                };
                target.copy_from_slice(source);
            }
            self.fetch_result
        }
    }

    fn unlocked_policy_gate() -> PolicyGate {
        let policy = Box::leak(Box::new(SecurePolicyDataV1_0 {
            version_major: 1,
            size: core::mem::size_of::<SecurePolicyDataV1_0>() as u32,
            ..Default::default()
        }));
        // SAFETY: `policy` is a valid V1.0 policy header and is leaked for the duration of the
        // process, so it outlives the returned gate.
        unsafe { PolicyGate::new(core::ptr::from_ref(policy).cast(), core::mem::size_of::<SecurePolicyDataV1_0>()) }
            .expect("test policy must be valid")
    }

    #[test]
    fn handler_rejects_a_null_buffer() {
        let mut size = MmSupervisorRequestHeader::SIZE;

        // SAFETY: the buffer is null or a live local array of `size` bytes.
        let status = unsafe { handle_fetch_policy(core::ptr::null_mut(), &mut size) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
        assert_eq!(size, MmSupervisorRequestHeader::SIZE);
    }

    #[test]
    fn handler_rejects_a_short_non_null_buffer() {
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE - 1];
        let mut size = buffer.len();

        // SAFETY: the buffer is null or a live local array of `size` bytes.
        let status = unsafe { handle_fetch_policy(buffer.as_mut_ptr(), &mut size) };
        assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
        assert_eq!(size, MmSupervisorRequestHeader::SIZE);
    }

    #[test]
    fn supervisor_fetch_policy_context_delegates_to_its_real_state() {
        let gate = unlocked_policy_gate();
        let tracker = UnblockedMemoryTracker::new();
        let context = SupervisorFetchPolicyContext { gate: Some(&gate), unblocked_tracker: &tracker };
        let context_gate = context.policy_gate().expect("test context must expose its policy gate");
        let mut destination = [0u8; 40];

        assert!(!context.is_locked(context_gate));
        assert_eq!(context.take_snapshot(context_gate), Err(PolicyGateError::InternalError.into()));
        assert_eq!(context.verify_snapshot(context_gate), Err(efi::Status::SECURITY_VIOLATION));
        assert_eq!(context.fetch_policy(context_gate, &mut destination), Err(PolicyGateError::InternalError.into()));
        assert!(!tracker.is_core_init_complete());
        context.lock_unblocked_memory();
        assert!(tracker.is_core_init_complete());

        let verification_context = SupervisorSnapshotVerificationContext { gate: context_gate, cr3: 0 };
        assert_eq!(verification_context.snapshot_count(), None);
        assert_eq!(verification_context.allocate_scratch(NonZeroUsize::MIN), Err(()));
        assert_eq!(
            verification_context.verify_snapshot(core::ptr::null_mut(), 0),
            Err(PolicyGateError::InternalError.into())
        );
        assert_eq!(verification_context.free_scratch(1, NonZeroUsize::MIN), Err(()));
    }

    #[test]
    fn snapshot_verification_fails_closed_without_a_saved_snapshot() {
        let context = TestSnapshotVerificationContext::new(None);

        // A gate that reports itself locked with no snapshot behind it is a broken invariant,
        // not a clean bill of health for the page table.
        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::SECURITY_VIOLATION));
        assert_eq!(context.allocated_pages.get(), None);
        assert_eq!(context.scratch.get(), None);
        assert_eq!(context.freed.get(), None);
    }

    #[test]
    fn snapshot_verification_rejects_descriptor_size_overflow() {
        let context = TestSnapshotVerificationContext::new(Some(usize::MAX));

        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::DEVICE_ERROR));
        assert_eq!(context.allocated_pages.get(), None);
    }

    #[test]
    fn snapshot_verification_rejects_scratch_alignment_overflow() {
        let descriptor_size = core::mem::size_of::<MemDescriptorV1_0>();
        let context = TestSnapshotVerificationContext::new(Some(usize::MAX / descriptor_size));

        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::DEVICE_ERROR));
        assert_eq!(context.allocated_pages.get(), None);
    }

    #[test]
    fn snapshot_verification_reports_allocation_failure() {
        let mut context = TestSnapshotVerificationContext::new(Some(1));
        context.allocation_result = Err(());

        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::OUT_OF_RESOURCES));
        assert_eq!(context.allocated_pages.get(), Some(1));
        assert_eq!(context.scratch.get(), None);
        assert_eq!(context.freed.get(), None);
    }

    #[test]
    fn snapshot_verification_frees_scratch_after_success() {
        let context = TestSnapshotVerificationContext::new(Some(1));

        assert_eq!(verify_policy_snapshot(&context), Ok(()));
        assert_eq!(context.allocated_pages.get(), Some(1));
        assert_eq!(context.scratch.get(), Some((0x1000 as *mut MemDescriptorV1_0, 170)));
        assert_eq!(context.freed.get(), Some((0x1000, 1)));
    }

    #[test]
    fn snapshot_verification_prioritizes_a_policy_mismatch_over_cleanup_failure() {
        let mut context = TestSnapshotVerificationContext::new(Some(1));
        context.verification_result = Err(PolicyGateError::AccessDenied.into());
        context.free_result = Err(());

        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::SECURITY_VIOLATION));
        assert_eq!(context.freed.get(), Some((0x1000, 1)));
    }

    #[test]
    fn snapshot_verification_reports_cleanup_failure_after_a_successful_comparison() {
        let mut context = TestSnapshotVerificationContext::new(Some(1));
        context.free_result = Err(());

        assert_eq!(verify_policy_snapshot(&context), Err(efi::Status::DEVICE_ERROR));
        assert_eq!(context.freed.get(), Some((0x1000, 1)));
    }

    #[test]
    fn rejects_a_buffer_smaller_than_the_header_before_reading_policy_state() {
        let context = TestFetchPolicyContext::unlocked();
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE - 1];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::BUFFER_TOO_SMALL, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.gate_lookups.get(), 0);
    }

    #[test]
    fn reports_not_ready_without_a_policy_gate() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.gate = None;
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::NOT_READY, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.snapshot_calls.get(), 0);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 0);
        assert_eq!(context.verification_calls.get(), 0);
        assert_eq!(context.fetch_calls.get(), 0);
    }

    #[test]
    fn reports_snapshot_failures_without_writing_a_policy() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.snapshot_result = Err(PolicyGateError::InternalError.into());
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.snapshot_calls.get(), 1);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 0);
        assert_eq!(context.verification_calls.get(), 0);
        assert_eq!(context.fetch_calls.get(), 0);
    }

    #[test]
    fn returns_snapshot_verification_errors_without_writing_a_policy() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.gate = Some(TestGate { locked: true });
        context.verification_result = Err(efi::Status::SECURITY_VIOLATION);
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::SECURITY_VIOLATION, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.snapshot_calls.get(), 0);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 0);
        assert_eq!(context.verification_calls.get(), 1);
        assert_eq!(context.fetch_calls.get(), 0);
    }

    #[test]
    fn maps_a_small_policy_destination_to_buffer_too_small() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.fetch_result = Err(PolicyGateError::BufferTooSmall.into());
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::BUFFER_TOO_SMALL, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.snapshot_calls.get(), 1);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 1);
        assert_eq!(context.fetch_calls.get(), 1);
    }

    #[test]
    fn maps_internal_policy_copy_errors_to_device_error() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.fetch_result = Err(PolicyGateError::InternalError.into());
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.fetch_calls.get(), 1);
    }

    #[test]
    fn maps_unexpected_policy_copy_errors_to_device_error() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.fetch_result = Err(PolicyGateError::PolicyRootNotFound.into());
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE)
        );
        assert_eq!(context.fetch_calls.get(), 1);
    }

    #[test]
    fn rejects_a_policy_writer_that_overreports_the_destination_size() {
        // The rejection reports the destination size through log::error!, whose arguments are
        // skipped when no logger is installed. The silent test logger makes them run.
        crate::test_support::init_test_logger();

        let mut context = TestFetchPolicyContext::unlocked();
        context.fetch_result = Ok(2);
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE + 1];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::DEVICE_ERROR, MmSupervisorRequestHeader::SIZE)
        );
    }

    #[test]
    fn snapshots_and_returns_policy_data_when_the_gate_is_unlocked() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.fetch_result = Ok(4);
        context.payload = b"test";
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE + 4];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::SUCCESS, MmSupervisorRequestHeader::SIZE + 4)
        );
        assert_eq!(context.snapshot_calls.get(), 1);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 1);
        assert_eq!(context.verification_calls.get(), 0);
        assert_eq!(context.fetch_calls.get(), 1);
        assert_eq!(
            buffer.get(MmSupervisorRequestHeader::SIZE..).expect("response must contain a policy payload"),
            b"test"
        );
    }

    #[test]
    fn verifies_and_returns_policy_data_when_the_gate_is_locked() {
        let mut context = TestFetchPolicyContext::unlocked();
        context.gate = Some(TestGate { locked: true });
        context.fetch_result = Ok(1);
        context.payload = b"x";
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE + 1];

        assert_eq!(
            process_fetch_policy(&mut buffer, &context),
            (efi::Status::SUCCESS, MmSupervisorRequestHeader::SIZE + 1)
        );
        assert_eq!(context.snapshot_calls.get(), 0);
        assert_eq!(context.lock_unblocked_memory_calls.get(), 0);
        assert_eq!(context.verification_calls.get(), 1);
        assert_eq!(context.fetch_calls.get(), 1);
    }
}
