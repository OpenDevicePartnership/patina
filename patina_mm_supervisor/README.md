# Patina MM Supervisor Core

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

A Rust implementation of the MM (Management Mode) Supervisor Core for standalone MM on x64. It expects:

- Page tables already set up by the pre-MM phase
- All images loaded and ready to execute
- The BSP (Bootstrap Processor) to serve incoming requests
- The APs (Application Processors) to wait in a holding pen, checking a mailbox for work

## Documentation

The Patina book describes how the supervisor and the user core work, starting at
[Theory and Operation](https://opendevicepartnership.github.io/patina/mm/operation.html). The
[MM Supervisor Requirements](https://opendevicepartnership.github.io/patina/integrate/patina_mm_supervisor_requirements.html)
list what a platform must provide.

## Memory Model

The supervisor does not use heap allocation. `MmSupervisorCore` is built by a `const fn`, so the whole supervisor can be
instantiated as a `static`.

The per-core arrays (CPU slots and AP mailboxes) are sized from the core count the MP Information HOB reports. The BSP
allocates them from supervisor-only MMRAM pages during initialization, so one supervisor binary supports any core count.

## Building a PE/COFF Binary

### Prerequisites

1. Install the Rust UEFI target:

   ```bash
   rustup target add x86_64-unknown-uefi
   ```

### Build

This crate is a library. A platform supervisor binary crate links it in, supplies the entry point,
and is built for `x86_64-unknown-uefi` to produce the PE/COFF image. Enable this crate's
`save_state_amd` feature from that binary crate when the platform uses the AMD64 save state layout (see
[Selecting the Save State Layout](#selecting-the-save-state-layout)).

### Entry Point

The image entry point is `efi_main`, a shim in `src/entry_point.asm` that jumps to `rust_main`. The platform
binary provides `rust_main`, which forwards to the supervisor core:

```rust
#[unsafe(export_name = "rust_main")]
pub extern "efiapi" fn mm_supervisor_main(cpu_index: usize, hob_list: *const c_void) {
    // SAFETY: invoked once per core by the MM environment with a valid HOB list.
    unsafe { SUPERVISOR.entry_point(cpu_index, hob_list) };
}
```

The MM IPL (Initial Program Loader) calls this entry point on every processor after:

1. Loading the supervisor image into MMRAM
2. Setting up page tables
3. Constructing the HOB list with MMRAM ranges

## Architecture

### Entry Point Model

Every core runs the entry point on each MMI.

On the first entry:

1. BSP (Bootstrap Processor):
   - Identified by the BSP flag in the `IA32_APIC_BASE` MSR
   - Validates the HOB list and performs one-time initialization
   - Starts the user core in Ring 3
   - Runs its own per-core initialization and returns

2. APs (Application Processors):
   - All other CPUs
   - Wait for BSP initialization to complete, then run per-core initialization and return

On later entries the BSP serves the pending request while the APs wait in the holding pen and poll their mailboxes for
commands. Each core returns once the BSP releases the APs.

During initialization the BSP validates the MM Init image allocation from the HOB list (inside MMRAM, page-aligned, and
not overlapping the Core) and records it. On the first SMI after initialization, before serving the request, it checks
again that the image lies inside MMRAM and frees its pages. The HOB list is not read again after initialization.

### Mailbox System

- Each CPU index, the BSP's included, has a cache-line aligned mailbox
- The BSP posts commands to an AP's mailbox, and the AP posts its response to the same mailbox
- At the end of each MMI the BSP releases the APs through per-CPU semaphores and waits for each to acknowledge

## Usage

### Basic Platform Implementation

```rust
#![no_std]
#![no_main]

use core::{ffi::c_void, panic::PanicInfo};
use patina_mm_supervisor::MmSupervisorCore;

// Static instance - no heap allocation required.
static SUPERVISOR: MmSupervisorCore = MmSupervisorCore::new();

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    // This function is called in two scenarios:
    //   - When panic!() is called in Rust code, including in Rust core libs
    //   - From the supervisor exception handlers for fatal / unexpected exceptions
    //
    // This is the final point a platform can intersect a panic path and should
    // do any platform specific operations here before resetting the system
    // or hanging. Typically, a platform would reset on panic for production builds
    // and hang for debug builds (or connect to the debugger) to allow for debugging.
    // Any code called from this function should be extremely limited and isolated.
    // It cannot use any core services and must expect the system is in a bad state.
    loop { core::hint::spin_loop(); }
}

#[unsafe(export_name = "rust_main")]
pub extern "efiapi" fn mm_supervisor_main(cpu_index: usize, hob_list: *const c_void) {
    // SAFETY: invoked once per core by the MM environment with a valid HOB list.
    unsafe { SUPERVISOR.entry_point(cpu_index, hob_list) };
}
```

### Registering Request Handlers

To add supervisor MMI handlers, call `set_plat_mmi_handlers` on the supervisor before `entry_point`. Only the first
registration takes effect. The core searches its built-in handlers first, then the platform handlers, and runs the
first one whose GUID matches.

```rust
use patina_mm_supervisor::*;
use patina::standard::efi;

fn my_handler(comm_buffer: *mut u8, comm_buffer_size: &mut usize) -> efi::Status {
    // Handle the request
    efi::Status::SUCCESS
}

static MY_HANDLERS: &[SupervisorMmiHandler] = &[SupervisorMmiHandler {
    name: "MyHandler",
    handler_guid: patina::BinaryGuid::from_string("12345678-1234-5678-1234-567800000000"),
    handle: my_handler,
}];

fn register_handlers(supervisor: &MmSupervisorCore) {
    supervisor.set_plat_mmi_handlers(MY_HANDLERS);
}
```

### Running the memory audit (test firmware only)

The [memory audit handler](src/handlers/test_handler/mem_audit.rs) lets a UEFI shell application inspect the supervisor's
page tables, loaded MM images, stacks, and communication buffers. It is not a built-in handler. **Do not register it in
production firmware:** its responses expose physical addresses and page permissions outside MM.

In the platform's supervisor binary crate, declare `mm_paging_audit = []` under `[features]` and leave it out of
`default`. Add the following entry to the platform's handler list. The GUID is the one the shell application sends.

```rust
use patina_mm_supervisor::SupervisorMmiHandler;

static PLATFORM_HANDLERS: &[SupervisorMmiHandler] = &[
    // Keep any other platform handlers in this same list.
    #[cfg(feature = "mm_paging_audit")]
    SupervisorMmiHandler {
        name: "MM paging audit",
        handler_guid: patina::BinaryGuid::from_string("0059B149-1117-47DC-80BB-1125E98B418C"),
        handle: patina_mm_supervisor::handlers::test_handler::mem_audit::mem_audit_handler,
    },
];
```

1. Boot the test image to the UEFI shell and run `MmPagingAuditApp.efi` from Project Mu's
   [MM paging audit tools](https://github.com/microsoft/mu_feature_mm_supv/tree/main/MmSupervisorPkg/Test/MmPagingAuditTest).
   The app uses the supervisor communication protocol and writes its capture to `.dat` files on a writable volume.
2. Copy the `.dat` files from that run into a single directory on the host. From the tools' `Windows` directory, run
   `python PagingReportGenerator.py -i <capture-directory> -o report.html`, then open `report.html` to inspect the mappings.

### Selecting the Save State Layout

Intel and AMD lay out the SMRAM save state differently, and `EFI_MM_CPU_PROTOCOL.ReadSaveState()` has to read the
right one. The layout is chosen at build time, and only the chosen one is compiled into the binary:

- By default the supervisor reads the Intel x64 layout (`SMRAM_SAVE_STATE_MAP64`).
- With the `save_state_amd` Cargo feature it reads the AMD64 layout (`AMD_SMRAM_SAVE_STATE_MAP64`).

Pick the layout the platform's save state actually uses, which is not always the CPUID vendor. For example, an
emulator may always present an AMD64-style save state. Enable the feature from the platform binary crate:

```toml
[dependencies]
patina_mm_supervisor = { version = "*", features = ["save_state_amd"] }
```

### V1 Resource Descriptor HOBs

By default the supervisor checks only V2 resource descriptor HOBs for overlaps and ignores V1 ones, matching
`patina_dxe_core`. A platform that still describes memory with V1 descriptors can enable the
`v1_resource_descriptor_support` Cargo feature to check V1 descriptors instead. This feature is temporary.

### Integration with MM IPL

The MM IPL loads this binary and calls the entry point. The HOB list it passes contains:

- The MMRAM reserve HOB - MMRAM ranges
- The MM Communication Buffer HOB - user communication buffer
- The MM Common Region HOB - supervisor communication buffer
- The MP Information HOB - processor count and APIC IDs
- The MM Supervisor `PassDown` HOB - Ring 3 stacks, SMBASE array, firmware policy, and per-core state
- Memory allocation module HOBs for the MM Supervisor Core, User, and Init images and the MM drivers
- Resource descriptor HOBs, and optionally the CPU, MSEG SMRAM, unblock region and protected region HOBs
- FV HOBs for MM driver firmware volumes

## License

Copyright (c) Microsoft Corporation.

SPDX-License-Identifier: Apache-2.0
