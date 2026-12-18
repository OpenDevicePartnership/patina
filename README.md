# Patina

[![release]][_release]
[![commit]][_commit]
[![docs]][_docs]
[![ci]][_ci]
[![cov]][_cov]

This repository hosts the Patina project - a Rust implementation of UEFI firmware.

The goal of this project is to serve as a replacement for core UEFI firmware components so they are written in Pure
Rust as opposed to Rust wrappers around core implementation still written in C.

We host a **Patina Community Call**. The agenda for each meeting is created and maintained in the GitHub discussion
thread. We welcome participation from anyone interested in learning more about Patina and contributing to its
development.

Meetings are scheduled for Asian and European/US time zones.

- [Patina Community Calendar](https://opendevicepartnership.github.io/patina/calendar.html)
- [Patina Community Call Discussion Thread](https://github.com/OpenDevicePartnership/patina/discussions/1270)

---

<div align="center">

Unsafe Code<br />

[![overall_unsafe_code]][_overall_unsafe_code] [![fn_unsafe_code]][_fn_unsafe_code]
[![expr_unsafe_code]][_expr_unsafe_code]

[![impl_unsafe_code]][_impl_unsafe_code] [![traits_unsafe_code]][_traits_unsafe_code]
[![methods_unsafe_code]][_methods_unsafe_code]

</div>

---

<div>
Patina is deployed in production environments and runs on both virtual machines and physical hardware, ranging from
laptops to servers. Every Patina pull request is validated by booting to the EFI Shell on both AArch64 and x64 QEMU
emulators, running the EFI test apps, and booting Ubuntu and the Windows Validation OS before it can be merged. In
addition, automated daily testing verifies successful booting of a selected set
of operating systems. The latest operating system boot results are shown below.
</div>

---

<div align="center">
<b>Latest OS Boot Results</b><br />

<small>Versions Tested</small>

[![patina_sdk_version]][_patina_sdk_version] [![patina_dxe_core_qemu_version]][_patina_dxe_core_qemu_version]
[![patina_qemu_commit]][_patina_qemu_commit] [![last_run]][_last_run]

<small>Boot Results</small>

| Platform                                                                                                    | OS                                                                                                                         | Bootloader                         | DEBUG                                                                                  | RELEASE                                                                                    |
| ----------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- | ---------------------------------- | -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| [Q35](https://github.com/OpenDevicePartnership/patina-dxe-core-qemu/blob/main/bin/q35_dxe_core.rs)          | [Ubuntu](https://cloud-images.ubuntu.com/) ![ubuntu_x64_image_os_version] (x64)                                            | ![ubuntu_x64_image_bootloader]     | [![q35_debug_ssd_ubuntu_x64_image]][_q35_debug_ssd_ubuntu_x64_image]                   | [![q35_release_ssd_ubuntu_x64_image]][_q35_release_ssd_ubuntu_x64_image]                   |
| [Q35](https://github.com/OpenDevicePartnership/patina-dxe-core-qemu/blob/main/bin/q35_dxe_core.rs)          | [Windows Validation OS](https://learn.microsoft.com/windows-hardware/manufacture/desktop/validation-os-overview) (x64)     | —                                  | [![q35_debug_ssd_windows_x64_image]][_q35_debug_ssd_windows_x64_image]                 | [![q35_release_ssd_windows_x64_image]][_q35_release_ssd_windows_x64_image]                 |
| [ArmVirt](https://github.com/OpenDevicePartnership/patina-dxe-core-qemu/blob/main/bin/arm_virt_dxe_core.rs) | [Ubuntu](https://cloud-images.ubuntu.com/) ![ubuntu_aarch64_image_os_version] (aarch64)                                    | ![ubuntu_aarch64_image_bootloader] | [![armvirt_debug_ssd_ubuntu_aarch64_image]][_armvirt_debug_ssd_ubuntu_aarch64_image]   | [![armvirt_release_ssd_ubuntu_aarch64_image]][_armvirt_release_ssd_ubuntu_aarch64_image]   |
| [ArmVirt](https://github.com/OpenDevicePartnership/patina-dxe-core-qemu/blob/main/bin/arm_virt_dxe_core.rs) | [Windows Validation OS](https://learn.microsoft.com/windows-hardware/manufacture/desktop/validation-os-overview) (aarch64) | —                                  | [![armvirt_debug_ssd_windows_aarch64_image]][_armvirt_debug_ssd_windows_aarch64_image] | [![armvirt_release_ssd_windows_aarch64_image]][_armvirt_release_ssd_windows_aarch64_image] |

To request a new operating system to be included in Patina's daily OS boot testing, please open a feature request
(GitHub issue) in the
[patina-qemu GitHub repository](https://github.com/OpenDevicePartnership/patina-qemu/issues/new?template=feature_request.yml).

</div>

## Background

There have been various [instances of advocacy](https://www.microsoft.com/en-us/msrc/blog/2019/11/using-rust-in-windows)
for building system level software in [Rust](https://www.rust-lang.org/).

This repository contains a Rust [UEFI](https://uefi.org/) firmware implementation called Patina. We plan to enable an
incremental migration of today's firmware components largely written in C to Rust starting with the core. The primary
objective for this effort is to improve the security and stability of system firmware by leveraging the memory safety
offered by Rust while retaining similar boot performance.

**Patina is not a simple port of C UEFI code to Rust**.

Patina is a pure‑Rust UEFI firmware implementation that removes legacy complexity and introduces a modern architecture,
while preserving compatibility with current PI Specifications and enabling a clear path toward writing more firmware
components in pure Rust over time.

**Simply writing individual C UEFI drivers in Rust is not equivalent to Patina**.

To better understand the types of memory safety problems that
Patina helps mitigate, see [Memory Safety Strategy](https://opendevicepartnership.github.io/patina/background/memory_safety_strategy.html).

Otherwise, read the docs to learn about concepts like [Patina DXE Core Requirements](https://opendevicepartnership.github.io/patina/integrate/patina_dxe_core_requirements.html)
and the [Patina Component Model](https://opendevicepartnership.github.io/patina/component/getting_started.html) to
better understand how Patina is structured and how to integrate it into a platform.

## Docs

- **[Getting Started](https://opendevicepartnership.github.io/patina/):** Patina's official getting started guide,
containing information regarding the project itself, integrating the Patina DXE Core into a platform, developing a
Patina component for your platform, and developing Patina itself.
- **[Patina DXE Core API docs](https://docs.rs/patina_dxe_core/latest/)** Patina DXE Core API documentation. Includes
information for creating a Patina DXE Core EFI binary with platform customizations such as additional Patina
components.
- **[Patina SDK API docs](https://docs.rs/patina/latest/patina/)** Patina SDK API documentation that describes how to
write a Patina component.
- **[Patina Components](https://github.com/OpenDevicePartnership/patina-components)** Independently versioned Patina
components maintained in a dedicated repository, with companion documentation at
[Patina Components Docs](https://opendevicepartnership.github.io/patina-components/).

## Important Notes

Content in the main branch of the patina repository is expected to be functionally stable.

- Optional pieces of functionality called "Patina components" are maintained and released independently in the
  [patina-components](https://github.com/OpenDevicePartnership/patina-components) repository. When evaluating a
  component, consumers should verify that the component does not have special disclaimers or limitations noted in its
  documentation.

Also, be aware that Patina has other branches that may host work that is not yet ready for the main branch. To learn
more about these branches and the overall Patina release process, read the
[Patina Release Process](https://github.com/OpenDevicePartnership/patina/blob/main/docs/src/rfc/text/0015-patina-release-process.md)
RFC.

Platform testing and integration feedback is very welcome.

### AI Policy

Patina does not accept contributions directly from AI tools (e.g. GitHub Copilot) and has an AI Policy defined in
[CONTRIBUTING.md](CONTRIBUTING.md#ai-policy) that must be followed for any contributions that are AI-assisted.

## Performing a Release

Below is the information required to perform a release that publishes to crates.io:

1. Review the current draft release on the github repo: [Releases](https://github.com/OpenDevicePartnership/patina/releases)
   1. If something is incorrect, update it in the draft release
   2. If you need to manually change the version, make sure you update the associated git tag value in the draft release
2. Run the [Create Crate Version Update PR](https://github.com/OpenDevicePartnership/patina/actions/workflows/crate-version-update.yml)
   workflow to generate a pull request that updates the repository crate version to the current release draft version.
3. Review, approve, and merge the pull request. Should others request additional pull requests be merged before the
   release is finalized, simply complete their pull requests first. Any changes to the release draft and pull request
   created in step 2 will be automatically updated.
4. Upon completion of the pull request created in step 2, the [Publish Release](https://github.com/OpenDevicePartnership/patina/actions/workflows/publish-release.yml)
   workflow will automatically publish the github release and all crates in the repository to crates.io.

## First-Time Tool Setup Instructions

1. Follow the steps outlined by [Getting Started - Rust Programming Language (rust-lang.org)](https://www.rust-lang.org/learn/get-started)
to install, update (if needed), and test cargo/rust.

2. The `[toolchain]` section of the [rust-toolchain.toml](https://github.com/OpenDevicePartnership/patina/blob/HEAD/rust-toolchain.toml)
file contains the tools necessary to compile and can be installed through rustup.

   ```shell
   rustup toolchain install
   ```

3. The `[tools]` section of the [rust-toolchain.toml](https://github.com/OpenDevicePartnership/patina/blob/HEAD/rust-toolchain.toml)
file contains tools to support commands such as `cargo make coverage` and must be installed manually.  A local build
does not need them all, but at a minimum, cargo-make and cargo-llvm-cov should be installed.

   ```shell
   cargo install cargo-make
   cargo install cargo-llvm-cov
   ```

4. Another optional tool that has proven useful for speeding up the build process is 'cargo-binstall', located on
[GitHub](https://github.com/cargo-bins/cargo-binstall).  See the readme.md file in that repository for installation and
usage instructions.

## Build

All of the Patina crates can be compiled in one of 3 supported targets; aarch64, x64, or native.

```shell
cargo make build-aarch64
   - or -
cargo make build-x64
   - or -
cargo make build
```

By default, the make compiles a developer build, but development or release can be indicated by using the "-p" flag
*before* the task name. Note that `-p` before the task name selects the `cargo-make` profile, while `-p` after the task
name is passed through to `cargo` as the usual package selector.

```shell
cargo make -p development build-aarch64
   - or -
cargo make -p release build-aarch64
```

Any arguments after the task name are forwarded to the underlying `cargo` command unchanged, so the normal cargo flags
work:

```shell
cargo make build-x64 -p patina_dxe_core
cargo make check -p patina --features foo
```

## Test

- Run all unit tests in the workspace:

```shell
cargo make test
```

- Run tests in an individual package:

```shell
cargo make test -p patina
```

- Build on-platform tests in the workspace:

```shell
cargo make patina-test
```

- Build on-platform tests in an individual package:

```shell
cargo make patina-test -p patina_dxe_core
```

## Rust Version Updates

Patina has a defined process that must be followed when updating the Rust or toolchain version used in the project. This
sets clear expectations for developers and consumers. The update process can be found in the [Rust Version Update Process](https://opendevicepartnership.github.io/patina/dev/rust_version_update_process.html)
page in the mdbook. If you are updating the toolchain version, you must follow that process.

## Coverage

The coverage command will generate test coverage data for all crates in the project.  To target a single crate, pass
`-p <crate>` just as you would to `cargo`.

```shell
cargo make coverage
   - or -
cargo make coverage -p patina_dxe_core
```

## Benchmarks

Various crates have benchmarks setup that can be executed using the `cargo make bench` command. Any arguments provided
will be passed along to the bench command:

```cmd
cargo make bench -p patina
cargo make bench -p patina --bench bench_component
cargo make bench -p patina --bench bench_component -- with_component
```

Benchmarks utilize the [criterion](https://crates.io/crates/criterion) benchmarking library, so if new benchmarks are
to be added, they should follow that documentation. Benchmarks can be added to any crate to test performance by
following the same layout as existing benchmarks, and adding the benchmark to the appropriate crate's Cargo.toml file.

## High-Level Patina Roadmap

Patina's upcoming work falls into three main categories:

1. **Stabilization** - Bug fixes, performance improvements, and feature completion for existing functionality. This
   work is focused on ensuring that everything in Patina's main branch is stable and ready for production use. This is
   the primary focus for the next several months.
2. **Expansion** - Expansion of Patina's capabilities and this falls into two sub-categories:
   1. **Component Growth** - Adding new components in
      [patina-components](https://github.com/OpenDevicePartnership/patina-components) to replace equivalent C-based UEFI
      components. As new components are made available, it is expected that platforms adopting Patina will incrementally
      remove their C-based UEFI components as the equivalent Rust-based functionality becomes available in their Patina
      build.
   2. **MM Core Support** - Similar to the DXE Core support in Patina today, adding a Patina Standalone MM Core such
      that the Management Mode (MM) core environment is written in Rust and a larger portion of MM drivers can be
      ported to Patina MM components.
3. **Ecosystem Integration** - This is broken down into two sub-categories:
    1. **Firmware Ecosystem** - Patina adopters working together to ensure Patina works in their platforms and use
        cases. This includes things like platform bring-up, integration with existing firmware components, and
        validation against various hardware configurations.
    2. **Rust Ecosystem** - Engaging with the broader Rust community to ensure Patina aligns with Rust's best
        practices and leverages the latest Rust features. This includes things like contributing to Rust libraries,
        participating in Rust forums, and collaborating with other Rust projects.

### Status

1. **Stabilization** - In Progress
2. **Expansion**
    1. **Component Growth** - In Progress
    2. **MM Core Support** - Planned
3. **Ecosystem Integration**
    1. **Firmware Ecosystem** - In Progress
    2. **Rust Ecosystem** - In Progress

Patina welcomes and encourages community contributions to help accelerate progress in these focus areas. We also value
your ideas and feedback on additional priorities that matter to the community.

## Contributing

- Review Rust Documentation in the [/docs](https://github.com/OpenDevicePartnership/patina/blob/HEAD/docs/src/introduction.md)
directory.
- Run unit tests and ensure all pass.

[release]: https://img.shields.io/crates/v/patina
[_release]: https://github.com/OpenDevicePartnership/patina/releases/latest
[commit]: https://img.shields.io/github/commits-since/OpenDevicePartnership/patina/latest/main?include_prereleases
[_commit]: https://github.com/OpenDevicePartnership/patina/commits/main/
[ci]: https://github.com/OpenDevicePartnership/patina/actions/workflows/ci-workflow.yml/badge.svg?branch=main&event=push
[_ci]: https://github.com/OpenDevicePartnership/patina/actions/workflows/ci-workflow.yml
[cov]: https://codecov.io/gh/OpenDevicePartnership/patina/graph/badge.svg?token=CWHWOUUGY6
[_cov]: https://codecov.io/gh/OpenDevicePartnership/patina
[docs]: https://img.shields.io/github/actions/workflow/status/OpenDevicePartnership/patina/publish-mdbook.yml?branch=main&label=docs
[_docs]: https://opendevicepartnership.github.io/patina/

[overall_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_overall.json
[_overall_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_overall.json
[fn_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_functions.json
[_fn_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_functions.json
[expr_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_exprs.json
[_expr_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_exprs.json
[impl_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_item_impls.json
[_impl_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_item_impls.json
[traits_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_item_traits.json
[_traits_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_item_traits.json
[methods_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_methods.json
[_methods_unsafe_code]: https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina/refs/heads/unsafe-code-badges/x86_64-unknown-uefi/badge_methods.json
[patina_sdk_version]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/env/patina-sdk.json
[_patina_sdk_version]: https://github.com/OpenDevicePartnership/patina
[patina_dxe_core_qemu_version]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/env/patina-dxe-core-qemu.json
[_patina_dxe_core_qemu_version]: https://github.com/OpenDevicePartnership/patina-dxe-core-qemu
[patina_qemu_commit]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/env/patina-qemu-commit.json
[_patina_qemu_commit]: https://github.com/OpenDevicePartnership/patina-qemu/commits/main
[last_run]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/env/last-run.json
[_last_run]: .github/workflows/nightly-os-boot.yml
[ubuntu_x64_image_os_version]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/images/ubuntu-x64-image-os-version.json
[ubuntu_x64_image_bootloader]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/images/ubuntu-x64-image-bootloader.json
[q35_debug_ssd_ubuntu_x64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/q35-debug-ssd-ubuntu-x64-image.json
[_q35_debug_ssd_ubuntu_x64_image]: .github/workflows/nightly-os-boot.yml
[q35_release_ssd_ubuntu_x64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/q35-release-ssd-ubuntu-x64-image.json
[_q35_release_ssd_ubuntu_x64_image]: .github/workflows/nightly-os-boot.yml
[q35_debug_ssd_windows_x64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/q35-debug-ssd-windows-x64-image.json
[_q35_debug_ssd_windows_x64_image]: .github/workflows/nightly-os-boot.yml
[q35_release_ssd_windows_x64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/q35-release-ssd-windows-x64-image.json
[_q35_release_ssd_windows_x64_image]: .github/workflows/nightly-os-boot.yml
[ubuntu_aarch64_image_os_version]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/images/ubuntu-aarch64-image-os-version.json
[ubuntu_aarch64_image_bootloader]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/images/ubuntu-aarch64-image-bootloader.json
[armvirt_debug_ssd_ubuntu_aarch64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/armvirt-debug-ssd-ubuntu-aarch64-image.json
[_armvirt_debug_ssd_ubuntu_aarch64_image]: .github/workflows/nightly-os-boot.yml
[armvirt_release_ssd_ubuntu_aarch64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/armvirt-release-ssd-ubuntu-aarch64-image.json
[_armvirt_release_ssd_ubuntu_aarch64_image]: .github/workflows/nightly-os-boot.yml
[armvirt_debug_ssd_windows_aarch64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/armvirt-debug-ssd-windows-aarch64-image.json
[_armvirt_debug_ssd_windows_aarch64_image]: .github/workflows/nightly-os-boot.yml
[armvirt_release_ssd_windows_aarch64_image]:
  https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/OpenDevicePartnership/patina-qemu/badges/badges/result/armvirt-release-ssd-windows-aarch64-image.json
[_armvirt_release_ssd_windows_aarch64_image]: .github/workflows/nightly-os-boot.yml
