# RFC: `Security Component`

This RFC proposes replacing the Security and Security2 architectural protocols in the Patina DXE Core with three
native Rust services. The core would require all three and call them directly to evaluate image loads, authorize
device connections, and decide whether a firmware file may be used given its authentication state.

Patina's proposed implementation would provide these services with a patina maintained implementation via two
components. The **security policy coordinator** would publish the services and enable deferral of non-FV images
before the first C driver loads. The **security policy installer** would provide a Rust implementation of
UEFI V2.12 PQC Secure Boot image verification and TPM 2.0 measured boot. Once its dependencies are available, it
would add the individual policies through a private service and finalize the set. At that point, proper security
policy enforcement is ready; however non-FV images will continue to be deferred until after End of DXE.

An optional third component, the **security protocol publisher**, would consume the same public services and
publish Security and Security2 for drivers that still use those protocols. The core would call the services
directly whether or not the platform includes the publisher.

## Change Log

- 2026-12-08: Initial RFC created.
- 2026-12-11: Remove the dynamic component design in favor of two static components for first-round deferral
  and private per-policy registration with one-time activation. Define the required core services, the optional
  Security and Security2 protocol publisher, and the installer's fixed Secure Boot and measured boot policies.
  Document the DXE Core protocol calls these services would replace.

## Motivation

### Service interfaces

Security2 uses the same function to check an image or authorize a device connection, depending on the arguments
supplied. This obscures which policy the caller is requesting and what the provider must validate.

A separate Rust service for each decision makes its purpose and required inputs explicit in the type signature.
The contract defines what the caller supplies and what the result means. The service implementation decides
whether the requested operation is allowed.

Native service interfaces can carry additional context for more reliable image validation. For example, the core
can report whether it read the image bytes from a firmware volume (FV), so policies need not infer their source
from a device path.

### Service availability is not policy readiness

**DXE Core requirement.** All three services must be registered and callable before the core attempts to dispatch
its first C driver. The core must submit every image load, including FV loads, to the image-load service and
honor its decision. Otherwise a driver could load without platform policy ever being consulted.

**Patina owned service implementation.** Some checks in Patina's fixed policy depend on services that initialize
later in DXE.
Its coordinator would therefore defer all non-FV images until End of DXE, exempting only images the core actually
reads from a trusted FV during bootstrap. After End of DXE, the coordinator would evaluate each new or retried
load against its complete policy, or reject the load if that policy were still unavailable.

## Technology Background

### Architectural protocols and source provenance

In the PI protocol model, image loading calls Security2 with the image bytes, an optional device path, and the
boot policy. The Security architectural protocol receives firmware-volume authentication state. The Security2 ABI
does not identify whether the core actually read the supplied image bytes from an FV. In particular, a caller may
supply both its own buffer and a device path; the path alone does not establish where those bytes came from.

Patina's loader already distinguishes an image obtained from an FV from a caller-supplied buffer. The proposed
image-load service would receive that observation: `from_fv` means **the core read the bytes from an FV**, not
that the FV was authenticated or that the image may execute. Patina's coordinator would use this information for
its bootstrap policy, which assumes the platform trusts those FVs.

### Image deferral

EDK II's [SecurityStubDxe][stub] runs its [third-party deferral check][deferral] before image policy. It defers
image loads with non-FV device paths before End of DXE. **It exempts FV paths and paths that are absent.**
After End of DXE this particular deferral stops, but configured security handlers still run. The platform is expected
to install DXE SMM Ready-to-Lock immediately after End of DXE, before loading third-party images.

The Deferred Image Load protocol allows a boot manager or other agent to enumerate deferred images and decide whether
to retry them. Neither End of DXE nor this RFC automatically retries an image, and these events occur before
ExitBootServices.

## Goals

1. **Service APIs:** Give the core and other components a typed interface for each security decision: image
   loading, device connection, and firmware-file authentication state.
2. **DXE Core:** Require all three services to be available by the first image load and use them in place of
   Security and Security2 so that platform policy governs even the first driver the core attempts to dispatch.
3. **Patina owned service implementation:** Keep non-FV images from executing during bootstrap while dependencies
   initialize. Provide standard UEFI Secure Boot image verification and TPM 2.0 measured boot.
4. **Patina protocol compatibility:** Let existing Security and Security2 consumers use the same policy without
   making the core depend on either protocol.

## Requirements

### Security service contracts

1. All three [service APIs](#service-apis) must be registered and callable before the first image load. Callers
   must be able to request each service independently.
2. Image-load policy must accept the image bytes, optional device path, boot policy, and loader-provided FV
   provenance. Connection policy must authorize a device path without connecting it. File authentication-state
   policy must evaluate the supplied path and section-extraction authentication status.
3. Service results must preserve the distinction between `AccessDenied` and `SecurityViolation`. Success applies
   only to the requested check.

### DXE Core integration

1. Core startup must not begin loading images, including the first C driver, until all three services are
   available. A missing service is a startup error, not permission to proceed or fall back to a protocol.
2. The core must call the image-load service for every `LoadImage` request, including FV loads. It must pass the
   actual bytes and derive FV origin from their source, not a caller-supplied path. The core must call the file
   authentication-state service after a successful core-read FV image check and during nested FV discovery. It
   must call the connection service before connecting a device.
3. The core must honor each result. For an image, `AccessDenied` prevents loading; `SecurityViolation` may
   leave it loaded but must prevent execution. A later successful check must not override a failure.
4. The core must use the services directly in place of Security and Security2. Its default architectural
   dependency expression must not wait for the Security protocol GUID. A Rust service alone does not satisfy
   a driver's explicit protocol dependency.

### Patina owned component / service implementation

#### First-round deferral

1. The **coordinator** component must run in the first component dispatch round using only facilities
   available at core startup. It must publish all three services without waiting for full policy dependencies.
2. Before the first image load, the **coordinator** component must initialize its deferral queue and use the
   core-provided event and protocol services to register phase notifications and publish
   `EFI_DEFERRED_IMAGE_LOAD_PROTOCOL`. Setup failures must be reported.
3. The **coordinator** component must provide a private service through which the **installer** component can
   add individual policies and finalize the set. Public service consumers must not have access to registration.
4. Until End of DXE, the **coordinator** component must defer non-FV images even if full policy is ready. This
   includes caller-supplied bytes with an FV-looking path or no path. Only a trusted, core-established FV read may
   qualify for bootstrap while full policy is unavailable.
5. On MM platforms, the coordinator must record any third-party load attempt between End of DXE and the first
   DXE MM Ready-to-Lock notification, before evaluating the image. At that notification it must mark
   Ready-to-Lock and use a debug assertion to check that no such attempt occurred. The notification must not
   run policy, release deferred images, or mark the installed policy ready.

#### Complete policy installation

1. The **installer** component must construct and register each member of the [fixed policy set](#policy-coverage)
   through the coordinator's private service. These are internal calls, not options for a platform to add, remove,
   replace, or toggle checks. The set includes UEFI Secure Boot verification, enforced when Secure Boot is enabled.
2. Registration is individual; activation must be all-or-nothing and one-time. The installer must call `finalize()`
   only after all adds succeed. The coordinator must reject duplicate registrations and incomplete finalization,
   and must not expose staged policies to callers. Once finalized, the set cannot be changed.
3. Readiness means the complete fixed set has been finalized, not that every check applies to every
   image. For example, the current Secure Boot mode affects the verifier's decision; it does not remove the
   verifier. A missing dependency must not silently disable a check. If the set is not finalized by End of DXE,
   the coordinator must report the error and reject image loads until finalization succeeds.

#### Optional protocol publication

1. If selected, the publisher must expose the standard Security2 and Security interfaces using the three public
   services. Protocol callers must receive the same policy decisions, deferral behavior, and error statuses as
   native callers with equivalent inputs.
2. Neither required component may depend on the publisher. Omitting it must not change core startup, service
   availability, or policy enforcement.

## Unresolved Questions

- Should the three mandatory operations be three single-method services or three methods on one service?
- Should the security services return Patina's `EfiError` directly, or define their own error types and translate
  them to EFI status codes at UEFI boundaries?

## Prior Art

### EDK II

The EDK II DXE Core calls Security2 when [loading an image][edk2-load] or [connecting a controller][edk2-connect].
It uses Security to check file authentication state for FV image loads and [nested FV discovery][edk2-fv].

The [reference driver][stub] includes third-party deferral. It uses [SecurityManagementLib][management] to run
matching image verification, load deferral, and measurement operations, or connection policy for a request without
image bytes. For file authentication it dispatches the section-extraction status check and, on success, any
older file-state checks. The library uses registration order, stops on error, and can return success
when no handler is registered. Patina's coordinator must not interpret a missing policy installation that way.

Patina would reimplement the standard Secure Boot image verification ([`DxeImageVerificationLib`][verification])
and TPM 2.0 measured boot ([`DxeTpm2MeasureBootLib`][measured-boot]) policies in Rust. Both would be part of the
installer's fixed policy set.

### Current Patina DXE Core

- **[Image loading][core-image].** `LoadImage` calls `Security2.FileAuthentication` with the optional device path,
  image bytes and size, and boot policy. If it succeeds and the core read the bytes from an FV, the core also
  calls `Security.FileAuthenticationState` with the authentication status and path. This second call assumes
  Security was installed alongside Security2 and panics if it was not. With Security alone, the core checks
  file authentication state for every image. With neither protocol, the authentication check succeeds.
  `EFI_ACCESS_DENIED` stops the load without returning a handle. `EFI_SECURITY_VIOLATION` can return a loaded
  image handle, but the [dispatcher does not start that driver][core-dispatch].
- **[Controller connection][core-connect].** Before binding drivers, `ConnectController` calls the same Security2
  function with the target device path, a null image buffer, size `0`, and boot policy `false`. A policy error
  stops the connection. Without Security2 or a usable device path, the core skips this check.
- **[Nested FV discovery][core-fv].** Before processing a nested FV, the dispatcher calls only
  `Security.FileAuthenticationState`, passing the FV image file's device path and `0` for the authentication
  status because section extraction does not yet supply it. An error prevents the dispatcher from processing
  that FV. If Security is absent, discovery proceeds without the check.

Drivers without an explicit dependency expression also wait for the [architectural protocols][core-depex],
which include Security but not Security2. The [proposed core integration](#dxe-core-integration) would remove
that implicit dependency on Security and require all three Rust services before the first image load.

## Alternatives

These alternatives concern Patina's proposed implementation.

1. **Publish the public services only after all dependencies arrive.** This leaves no service to defer the first
   image and can prevent the firmware from loading what is needed to initialize full policy.
2. **Activate each policy as it is added.** An image could be authorized before its required measurement is
   available. Staging the additions until the installer calls `finalize()` avoids exposing a partial set.
3. **Use a policy controller with dynamically dispatched initializers.** A platform could register its policy
   initializers with a controller component at build time. The core would dispatch each initializer when its
   dependencies became available. The controller would install each policy and verify at End of DXE that every
   registered policy was ready. All current target platforms are expected to use the same policy. Dynamic policy
   configuration would therefore add per-policy dispatch and readiness tracking without addressing a current need.
4. **Use a device path to infer FV origin.** A caller may supply both bytes and a path. Only the loader knows
   whether it actually read those bytes from an FV.

## Rust Code Design

### Service APIs

The proposed SDK interfaces define one service for each decision. The DXE Core would require all three; another
component could request just the one it needs, such as `Service<dyn DeviceConnectionPolicy>`. The signatures below
use `patina::error::Result<()>` for illustration; the [service error type remains open](#unresolved-questions).
Success permits that operation to proceed, subject to other applicable checks.

#### Image-load policy

`ImageLoadPolicy` applies the platform's image-load policy, including verification and measurement when required.
It receives the image bytes, an optional device path, and the boot-policy flag from `LoadImage`. For core loads,
`from_fv` reports whether the loader actually read those bytes from an FV. This is an input to the policy
decision, not an instruction to allow or defer the image.

```rust,ignore
pub struct ImageRequest<'a> {
    pub image: &'a [u8],
    pub device_path: Option<&'a DevicePath>,
    pub boot_policy: bool,
    pub from_fv: bool,
}

pub trait ImageLoadPolicy {
    fn authenticate_image(&self, request: &ImageRequest<'_>) -> Result<()>;
}
```

For an image load, `AccessDenied` prevents loading. `SecurityViolation` may allow the image to be loaded but
prevents it from executing.

#### Device connection policy

`DeviceConnectionPolicy` decides whether a device path may be connected. Its request requires only the device path.
The service authorizes the connection; it does not perform it.

```rust,ignore
pub struct ConnectRequest<'a> {
    pub device_path: &'a DevicePath,
}

pub trait DeviceConnectionPolicy {
    fn authorize_connection(&self, request: &ConnectRequest<'_>) -> Result<()>;
}
```

#### Firmware file authentication state

`FileAuthenticationPolicy` decides whether a firmware file may be used given the authentication status reported
by section extraction. It evaluates that status for the specified file rather than verifying the image bytes.

```rust,ignore
pub struct AuthenticationStateRequest<'a> {
    pub device_path: &'a DevicePath,
    pub authentication_status: u32,
}

pub trait FileAuthenticationPolicy {
    fn authenticate_state(&self, request: &AuthenticationStateRequest<'_>) -> Result<()>;
}
```

### Proposed Patina implementation

In Patina's proposed implementation, the coordinator would own bootstrap deferral and the installer would
initialize, register, and finalize the fixed policy set.

#### `SecurityPolicyCoordinator`

The coordinator would own the three public service implementations and the deferral queue. The core registers
`EventServices` and `ProtocolServices` before component dispatch begins, so the coordinator could inject both.
It would subscribe to the End-of-DXE event group and ask to be notified if DXE MM Ready-to-Lock is installed.
It need not wait for Ready-to-Lock itself or for the policy installer.

In the same entry point, the coordinator would install `EFI_DEFERRED_IMAGE_LOAD_PROTOCOL` on a new handle,
passing a boxed protocol interface backed by the initially empty queue. Each deferred entry owns the image bytes,
optional device path, and boot-policy flag needed for a retry. Once setup succeeds, the coordinator would queue
publication of its three public services and **private policy installation service**. Core startup must apply
that registration before loading images.

The callbacks, protocol, and public services all need the same state for the lifetime of DXE. A single `Box::leak`
gives them that shared reference. The state starts before End of DXE with an empty queue and no installed policy.
The core also provides `TplServices` at startup so the coordinator can initialize its `TplMutex`.

```rust,ignore
use alloc::boxed::Box;
use patina::component::service::uefi_services::{
    event::{EventServices, EventServicesExt, Tpl},
    protocol::{ProtocolServices, ProtocolServicesExt},
    tpl::TplServices,
};
use patina::uefi::{boot_services::tpl::Tpl as BootTpl, tpl_mutex::TplMutex};
use patina::{management_mode::guid::MM_DXE_READY_TO_LOCK_PROTOCOL_GUID, pi::event::END_OF_DXE_EVENT_GROUP_GUID};

#[derive(IntoService)]
#[service(dyn ImageLoadPolicy, dyn DeviceConnectionPolicy, dyn FileAuthenticationPolicy)]
struct CoordinatorServices {
    state: TplMutex<CoordinatorState, Service<dyn TplServices>>,
}

#[derive(IntoService)]
#[service(InstallSecurityPolicy)]
pub(crate) struct InstallSecurityPolicy(&'static CoordinatorServices);

#[component]
impl SecurityPolicyCoordinator {
    fn entry_point(
        self,
        events: Service<dyn EventServices>,
        protocols: Service<dyn ProtocolServices>,
        tpl: Service<dyn TplServices>,
        mut commands: Commands,
    ) -> Result<()> {
        let services: &'static CoordinatorServices = Box::leak(Box::new(CoordinatorServices {
            state: TplMutex::new(tpl, BootTpl::NOTIFY, CoordinatorState::default()),
        }));

        let closing_events = events.clone();
        events.on_event_group_self_managed(END_OF_DXE_EVENT_GROUP_GUID, Tpl::Callback, move |event| {
            services.stop_deferring();
            if let Err(err) = closing_events.close_event(event) {
                log::error!("Failed to close End of DXE event: {err:?}");
            }
        })?;

        protocols.register_install_notify(
            MM_DXE_READY_TO_LOCK_PROTOCOL_GUID,
            Tpl::Callback,
            Box::new(move |_| {
                if services.mark_ready_to_lock() {
                    debug_assert!(
                        !services.third_party_attempted_before_lock(),
                        "Third-party image load attempted between End of DXE and Ready-to-Lock"
                    );
                }
            }),
        )?;

        let deferred = Box::new(DeferredImageLoadProtocol::new(services));
        protocols.install_protocol::<DeferredImageLoadProtocol>(None, deferred)?;
        commands.add_service(services);
        commands.add_service(InstallSecurityPolicy(services));
        Ok(())
    }
}
```

The two notifications serve different purposes:

- **End of DXE stops early deferral.** On the next non-FV load or retry, the coordinator would apply the
  installed policy or reject the load if policy is not ready. It would not retry queued images automatically.
- **Ready-to-Lock checks boot order.** On MM platforms, the [boot manager][ovmf-dispatch] waits for this
  protocol before retrying deferred images. If a third-party load was attempted between End of DXE and
  Ready-to-Lock, Patina would flag it with `debug_assert!`. The [C stub][deferral] halts on that mistake.

If setup fails, the core must not start loading images. Returning an error does not undo earlier registrations.

Patina's coordinator would allow an image to bypass full policy evaluation only if the core read its bytes from
a trusted FV. This exception ends when the full policy is installed or at End of DXE, whichever comes first.
The coordinator copies deferred images for retry and releases its state lock before running policy.

#### `SecurityPolicyInstaller`

`SecurityPolicyInstaller` would construct the same [built-in policies](#policy-coverage) for every platform that
uses it. Each policy is an owned value implementing one of the private traits below. These methods take
`&mut self` so a policy can update its own state, such as the set of authorities it has measured. The request
remains read-only. The [public services](#service-apis) still take `&self`: callers share them through `Service`.

```rust,ignore
pub(crate) trait ImagePolicy: Send + 'static {
    fn verify(&mut self, _request: &ImageRequest<'_>) -> Option<Result<()>> { None }
    fn post_verify(&mut self, _request: &ImageRequest<'_>) -> Option<Result<()>> { None }
}

pub(crate) trait ConnectionPolicy: Send + 'static {
    fn authorize_connection(&mut self, request: &ConnectRequest<'_>) -> Result<()>;
}

pub(crate) trait AuthenticationPolicy: Send + 'static {
    fn authenticate_state(&mut self, request: &AuthenticationStateRequest<'_>) -> Result<()>;
}
```

An image policy can verify, perform post-verification work such as measurement, or do both. `None` skips that
hook; it does not approve an image. Verification precedes post-verification work.

The installer receives `policy_installer: Service<InstallSecurityPolicy>`. This private service is concrete so
its inherent methods can take `impl Trait` arguments. Their signatures, with bodies omitted, are:

```rust,ignore
impl InstallSecurityPolicy {
    pub(crate) fn add_image_policy(&self, policy: impl ImagePolicy) -> Result<()>;
    pub(crate) fn add_connection_policy(&self, policy: impl ConnectionPolicy) -> Result<()>;
    pub(crate) fn add_file_authentication_policy(&self, policy: impl AuthenticationPolicy) -> Result<()>;
    pub(crate) fn finalize(&self) -> Result<()>;
}
```

In its single entry point, the installer would use its injected dependencies to construct and add each policy,
then explicitly finalize:

```rust,ignore
policy_installer.add_image_policy(SecureBoot::new(crypto, variables, authority_log))?;
policy_installer.add_image_policy(MeasuredBoot::new(tpm, measured_fvs, block_io))?;
policy_installer.add_connection_policy(ConnectionAuthorization::new())?;
policy_installer.add_file_authentication_policy(FileAuthentication::new())?;
policy_installer.finalize()
```

An `add_*` call stages a policy without changing public behavior. The private service tracks the fixed built-in
implementations, not just a count: adding `SecureBoot` twice is an error, not a substitute for `MeasuredBoot`.
`finalize()` checks for both image policies and the connection and file authentication policies, then makes the
complete set ready in one state change. Construction or registration errors propagate without finalization; an
incomplete `finalize()` returns an error and leaves the coordinator unready. After success, further additions or
finalization attempts fail without changing the active policies, boot phase, or deferred-image queue.

The coordinator must enforce exclusive access rather than assume that image loads cannot re-enter. For example,
it could take ownership of the policies needed for one request under its `TplMutex` and mark them in use. It
would then release the lock before calling policy code, so verification and measurement do not run at the
lock's elevated TPL. A scope guard would restore the policies on both success and error. A nested request that
needs an in-use policy must return an error, not wait or skip the check. An in-use policy is still installed;
it does not qualify the nested request for the pre-End-of-DXE exception.

#### Optional component: `SecurityProtocolPublisher`

Platforms with existing PI protocol consumers could statically register `SecurityProtocolPublisher`. Its entry
point would request `Service<dyn ImageLoadPolicy>`, `Service<dyn DeviceConnectionPolicy>`, and
`Service<dyn FileAuthenticationPolicy>`. Once those services are available, it would publish Security2 before
Security on the same handle, using their standard GUIDs and ABIs. It would not wait for the installer: a protocol
call made before full policy is ready would reach the coordinator's existing deferral and readiness checks.

Each protocol invocation would call exactly one service:

- `Security2.FileAuthentication` with an image buffer would pass the bytes, optional device path, and boot policy
  to `ImageLoadPolicy::authenticate_image`. The bytes are caller-supplied (`from_fv: false`); an FV-looking path
  cannot grant the core-only bootstrap exception.
- `Security2.FileAuthentication` without an image buffer would require a valid device path and call
  `DeviceConnectionPolicy::authorize_connection`.
- `Security.FileAuthenticationState` would pass the required device path and the supplied authentication status
  to `FileAuthenticationPolicy::authenticate_state`.

The entry points would reject invalid arguments with `EFI_INVALID_PARAMETER` and otherwise return the EFI status
corresponding to the service result. The publisher would neither install a second policy nor maintain a separate
deferred-image queue.

#### Policy coverage

Deferral belongs to the coordinator. The installer supplies image authorization, measured-boot
behavior, device connection decisions, and firmware-file authentication-state decisions as individual policies
that become active together.

1. **Third-party image deferral (coordinator).** Before End of DXE, queue non-FV images and return `AccessDenied`
   for that load. Preserve deferred-image enumeration, boot policy, and retry through normal `LoadImage`. As in
   the [reference deferral code][deferral], distinguish End of DXE from DXE SMM Ready-to-Lock. On platforms
   using Ready-to-Lock, Patina's coordinator would debug-assert on a third-party load attempt in the gap. Patina's
   stricter treatment of caller buffers and missing paths is intentional.
2. **Image admission and Secure Boot (installed policy).** A UEFI specification 2.12 PQC secure boot implementation
   will be written in rust and installed as an image policy.
3. **Measured boot (installed policy).** A TPM 2.0 measured boot implementation will be written in rust and installed
   as an image policy.
4. **Device connection authorization (installed policy).** With policy ready, permit a valid device-path request.
   Invalid paths and unavailable services are errors; authorizing a connection does not authorize an image.
5. **Firmware-file authentication state (installed policy).** For a valid file path with no applicable
   authentication-state check, return success for that operation. This does not establish authenticity. The core
   must still convey the actual section-extraction status rather than treating a placeholder zero as proof.

#### Request handling across the handoff

Patina's coordinator tracks policy readiness and End of DXE independently. While awaiting policy, it returns
`NotReady` for connection and file-state checks that require it. Its only bootstrap exception is for trusted
core FV operations.

- **Before End of DXE:** `authenticate_image` first applies deferral, including when the complete policy has
  already been installed. While still `Deferring`, only trusted core-owned FV bootstrap loads and discovery may
  proceed.
- **Ready and eligible for evaluation:** Run the built-in admission and verification checks, then the
  applicable image measurement. Preserve errors and their side effects; never turn a rejection into success
  because another check passed. After a successful FV image decision, the core calls `authenticate_state` with
  the section-extraction status. `authorize_connection` remains a separate decision before device connection.
- **End of DXE before finalization:** Report incomplete policy and end the FV bootstrap exception. Reject new
  loads and retries until the complete policy is ready rather than deferring them again. Neither End of DXE nor
  finalization automatically retries or approves queued images.

## Guide-Level Explanation

A platform would register both Patina components at startup. Their dependencies determine when each can run:

- The [`SecurityPolicyCoordinator`](#securitypolicycoordinator) uses only services the core already provides,
  so it can run as soon as component dispatch begins. The core must let it publish the security services and
  set up the deferral queue before loading the first C driver. This lets Patina defer every non-FV image until
  End of DXE, even if the full policy is not ready.
- The [`SecurityPolicyInstaller`](#securitypolicyinstaller) stays pending until the coordinator's private
  installation service and all dependencies for Secure Boot and measured boot are available. The dispatcher
  then runs the installer, which constructs the fixed policies, adds them through the private service, and calls
  `finalize()`. Only then can the coordinator evaluate an image against the complete set.

For example, a platform would instantiate and add both components in its `ComponentInfo::components` callback:

```rust,ignore
use patina_dxe_core::{Add, Component, ComponentInfo};

impl ComponentInfo for ExamplePlatform {
    fn components(mut add: Add<'_, Component>) {
        add.component(SecurityPolicyCoordinator::new());
        add.component(SecurityPolicyInstaller::new());
    }
}
```

The platform need not pass policy dependencies to either constructor. It would add the optional protocol publisher
only if other drivers need Security or Security2.

### Acceptance checks

For core integration, verify that the core cannot begin loading images if a required service is missing, and that
it requests and honors a decision for both FV and non-FV loads. For Patina's implementation, also check the following:

1. Withhold a required installer dependency. No reduced policy may be installed, but the first load must still
   be deferrable and available for enumeration. A caller-supplied FV-looking path does not change the result.
2. With only Secure Boot added, verify that `finalize()` rejects the incomplete set and a duplicate Secure Boot
   registration does not fill the measurement slot. Add the remaining policies: none may run before successful
   finalization. Afterward, both a further add and a second `finalize()` must fail without changing the policy
   or queue. Non-FV loads must still defer before End of DXE and must be rejected afterward if policy is unready.
3. For approved, revoked, and untrusted images, verify the expected Secure Boot decision and verification records
   for the current Secure Boot mode and enrolled databases. For measured boot, check PCR extensions and event-log
   entries. Load multiple images authorized by the same `db` entry and from the same GPT disk to check for duplicates.
4. Check device connection and file authentication-state results independently of image loading. Include invalid
   paths and signed files with failed or untested extraction status.
5. With the optional publisher omitted, verify that the core still enforces policy without either protocol.
   With it enabled, exercise all three protocol-to-service mappings before and after policy installation and
   compare the EFI results with equivalent native requests.
6. With full policy installed on an MM platform, signal End of DXE, install Ready-to-Lock, then retry a deferred
   image: the notification should return normally and the retry should reach policy evaluation. If the attempt
   comes before Ready-to-Lock installation instead, the debug assertion must fire in builds with debug assertions
   enabled, even if the image was denied. With debug assertions disabled, the notification still closes the window.
7. Re-enter an in-use policy from one of its dependencies. The nested request must fail without approval or a
   wait. Verify that a subsequent request can use the policy after the outer call returns either success or error.

[edk2-load]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Core/Dxe/Image/Image.c#L1282-L1330
[edk2-connect]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Core/Dxe/Hand/DriverSupport.c#L81-L112
[edk2-fv]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Core/Dxe/Dispatcher/Dispatcher.c#L1067-L1082
[core-image]: https://github.com/OpenDevicePartnership/patina/blob/f202cc303902b1fcdbdbc05ad36873e9b5f21438/patina_dxe_core/src/pi_dispatcher/image.rs#L1734-L1791
[core-dispatch]: https://github.com/OpenDevicePartnership/patina/blob/f202cc303902b1fcdbdbc05ad36873e9b5f21438/patina_dxe_core/src/pi_dispatcher.rs#L369-L414
[core-connect]: https://github.com/OpenDevicePartnership/patina/blob/f202cc303902b1fcdbdbc05ad36873e9b5f21438/patina_dxe_core/src/driver_services.rs#L187-L233
[core-fv]: https://github.com/OpenDevicePartnership/patina/blob/f202cc303902b1fcdbdbc05ad36873e9b5f21438/patina_dxe_core/src/pi_dispatcher.rs#L684-L711
[core-depex]: https://github.com/OpenDevicePartnership/patina/blob/f202cc303902b1fcdbdbc05ad36873e9b5f21438/patina_dxe_core/src/pi_dispatcher.rs#L61-L84
[stub]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Universal/SecurityStubDxe/SecurityStub.c
[deferral]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Universal/SecurityStubDxe/Defer3rdPartyImageLoad.c
[management]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/MdeModulePkg/Library/DxeSecurityManagementLib/DxeSecurityManagementLib.c
[ovmf-dispatch]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/OvmfPkg/Library/PlatformBootManagerLib/BdsPlatform.c#L248-L292
[verification]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/SecurityPkg/Library/DxeImageVerificationLib/DxeImageVerificationLib.c
[measured-boot]: https://github.com/tianocore/edk2/blob/353f57c363631b6c7a2abd717188b993040e401b/SecurityPkg/Library/DxeTpm2MeasureBootLib/DxeTpm2MeasureBootLib.c
