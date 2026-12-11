# RFC: `Security Component`

This RFC defines a Patina security component that provides native Rust security services. The platform configures
handler factories on the component so each factory can use dependency injection to obtain the services and other
dependencies its handler needs to execute successfully. The component converts these factories into constituents
that the core dispatches when their dependencies are available. Each factory constructs a handler that retains the
dependencies it needs for subsequent requests. The security execution service becomes ready only when every
configured factory has successfully produced and installed its handler. An opt-in DXE Core bootstrap gate permits
images actually read from firmware volumes (FVs) while the handlers are not ready and denies other images. Once ready,
the core uses a native security execution service. Platforms using an existing architectural protocol provider retain
the protocol path. The gate and End-of-DXE image deferral are separate mechanisms.

## Change Log

- 2026-12-08: Initial RFC created.

## Motivation

Platforms using Patina still rely on EDK II for security handler dispatch supporting policies such as Secure Boot
verification and image measurement. This leaves security-critical functionality in C as the rest of the firmware
moves to Rust.

This RFC establishes a first-class Rust security component so platforms can migrate that functionality into Patina.
It defines the common infrastructure for platform security policies, not the policy implementations themselves,
while preserving the existing EDK II security path for platforms that have not migrated.

## Technology Background

### Architectural protocols and source provenance

UEFI image loading calls the Security2 architectural protocol with the image bytes, an optional device path, and the
boot policy. The Security architectural protocol receives firmware-volume authentication state. The Security2 ABI
does not identify whether the core actually read the supplied image bytes from an FV. In particular, a caller may
supply both its own buffer and a device path; the path alone does not establish where those bytes came from.

Patina's loader already distinguishes an image obtained from an FV from a caller-supplied buffer. This RFC uses that
loader-produced provenance for the bootstrap exception and passes it to handlers through a native Rust service.
`from_fv` means **the core read the bytes from an FV**, not that the FV was cryptographically authenticated. The
bootstrap policy assumes the platform trusts those FVs; establishing a chain of trust for them is out of scope.

### Image deferral

EDK II's [SecurityStubDxe](https://github.com/tianocore/edk2/blob/master/MdeModulePkg/Universal/SecurityStubDxe/SecurityStub.c)
publishes Security and Security2 and calls registered handlers. Its
[third-party deferral implementation](https://github.com/tianocore/edk2/blob/master/MdeModulePkg/Universal/SecurityStubDxe/Defer3rdPartyImageLoad.c)
defers image loads with non-FV device paths before End of DXE. It exempts FV paths and paths that are absent.
After End of DXE this particular deferral stops, but configured security handlers still run. The platform is expected
to install DXE SMM Ready-to-Lock immediately after End of DXE, before loading third-party images.

The Deferred Image Load protocol allows a boot manager or other agent to enumerate deferred images and decide whether
to retry them. Neither End of DXE nor this RFC automatically retries an image, and these events occur before
ExitBootServices.

### Component composition

The [component-composition RFC discussion](https://github.com/OpenDevicePartnership/patina/pull/2045#discussion_r4814443155)
proposes selecting static and runtime-selected constituents during initialization, before constituent dispatch begins.
Each constituent declares its own dependencies and is scheduled independently. This RFC depends on that capability or
an equivalent mechanism.

## Goals

1. Provide first-class, opt-in Rust security services and handler dispatch.
2. Let platforms select handler factories on one component and initialize each through dependency injection.
3. Defer image evaluation until all expected handlers are registered, except for the FV bootstrap path.
4. Prevent non-FV images from bypassing required policy while handlers are missing, while allowing FV bootstrap.
5. Preserve the core's support for existing Security and Security2 protocol providers and provide built-in deferral.
6. Make the actual source of core-loaded images available to Rust handlers without trusting a caller-supplied path or
   changing the standard protocol ABI.

## Requirements

1. Each configured factory must successfully produce a handler that its generated constituent installs before
   image evaluation; a failed or blocked factory must prevent activation. An intentionally
   empty handler set is valid only when explicitly selected by the platform.
2. Configuration and expected registration identities must be finalized before handler constituents dispatch. No
   registration may be added after activation in the initial design.
3. When a platform selects Patina security, the core must enforce that choice from the first image load. Before the
   security execution service is available, only FV images may load for bootstrap before End of DXE. A missing or
   failed service must not allow other images to load without security checks.
4. Before End of DXE, non-FV images are deferred regardless of handler initialization, including caller-provided buffers
   and requests without a path. Incomplete handlers permit only core-loaded FV images for bootstrap.
5. An End-of-DXE event callback must log a clear error identifying pending or failed handlers. After End of DXE,
   evaluation with incomplete handlers must report an error to the core and must not authorize an image, including an
   FV image.
6. Once ready, an image must pass configured policies before it can execute.
7. Preserve UEFI results: `AccessDenied` prevents loading, while `SecurityViolation` may permit loading but prevents
   execution. Bootstrap-denied loads must not produce an executable image.
8. Legacy platforms that use EDK II `SecurityStubDxe` or another architectural protocol provider must retain their
   existing behavior unless they opt in.
9. This component does not publish Security or Security2. The core selects the native service when configured and
   otherwise uses the existing protocol path; a single core operation must not invoke both.
10. Publish `EFI_DEFERRED_IMAGE_LOAD_PROTOCOL` so existing boot managers can discover and retry deferred images.

## Unresolved Questions

- How should the platform configure the core gate and associate it with the one security provider? The association
  must be available before image loads, not established by untrusted protocol installation or an arbitrary caller.
- What are the PI conformance and platform interoperability implications of the core invoking the native service
  without publishing the architectural protocols? How should platform prerequisites that expect them be handled?
- How should the platform account for FV images executed before measurement handlers are ready? The FV exception
  allows bootstrap execution, but does not measure those images or replay earlier events. Measured-boot completeness
  needs an explicit early measurement or replay design.

## Prior Art (Existing PI C Implementation)

EDK II's stub calls `Defer3rdPartyImageLoad` before its Security2 handlers when an image buffer is present. If deferral
does not reject the request, `ExecuteSecurity2Handlers` invokes matching registrations in registration order. Libraries
such as [DxeImageVerificationLib](https://github.com/tianocore/edk2/blob/master/SecurityPkg/Library/DxeImageVerificationLib/DxeImageVerificationLib.inf)
register through constructors in the driver that links them. A separate driver does not thereby register into the
stub's library instance. The C library returns success when no handlers are registered.

This RFC configures handler factories on the component and initializes them through dependency-injected constituents,
gates non-FV images until all selected handlers are installed, and uses a native core interface instead of Security
and Security2. End-of-DXE deferral remains separate from handler initialization, but uses the core's `from_fv` value
rather than inferring FV origin from a path. Deferred-image discovery retains the standard protocol.

## Alternatives

1. **Construct every handler eagerly during platform configuration:** gives a complete static list but prevents
   independent dependency injection and makes the platform wire handler dependencies itself.
2. **Register dynamically without tracking completion:** easy to compose, but images can be approved after validation
   against an empty or incomplete set of handlers.
3. **Wait to install Security2 until all handlers register:** insufficient alone because the current core treats an
   absent architectural protocol as success.
4. **Infer completed initialization from End of DXE or an idle dispatcher:** neither proves that every
   required constituent succeeded.
5. **Use an FV-looking path as proof of bootstrap origin:** matches the C path-based exemption more closely, but a
   caller-provided buffer and path do not establish that the buffer came from the FV. The core already knows when it
   read the bytes from an FV.
6. **Require a separate authenticated-FV service before bootstrap:** stronger provenance could be valuable on some
   platforms, but it is not required for the chosen compatibility-oriented bootstrap policy.
7. **Always call the architectural protocols from the core:** preserves the conventional PI call path, but Security2
   cannot convey the loader's FV provenance to handlers. The native interface provides that context directly.

## Rust Code Design

The following APIs specify the responsibilities and data flow.

This design provides two guarantees:

1. The component tracks the exact handlers selected by the platform and prevents image evaluation against an
   incomplete handler set. Until all expected handlers are available, only the explicit FV bootstrap exception applies.
2. The registration service is internal to the component and its generated constituents. Other components cannot use
   a public registration API to install unexpected handlers.

### Platform configuration and handler factories

The platform selects handler factories through operation-specific methods on `SecurityComponent`:

```rust,ignore
add.component(
    SecurityComponent::new()
        .with_image_verifier(initialize_secure_boot)
        .with_image_measurement(initialize_measurement)
        .with_connection_policy(initialize_connection_policy)
        .with_authentication_policy(initialize_authentication_policy),
);
```

Each factory is a dependency-injectable function whose parameters implement `Param`. The security component transforms
each selected factory into a dynamic constituent that the core dispatches when the factory's parameters and the
internal registration service are available. When dispatched, the constituent invokes the factory to create a fully
instantiated handler and registers it internally.

Each component method expects a factory producing the handler type below. That handler receives the indicated data
each time its operation is evaluated:

| Component method | Required factory result | Handler receives | Purpose |
| --- | --- | --- | --- |
| `with_image_verifier` | `Result<ImageHandler>` | `&ImageRequest<'_>`: image bytes, optional device path, boot policy, and `from_fv` | Determine whether platform policy permits the image |
| `with_image_measurement` | `Result<ImageHandler>` | `&ImageRequest<'_>`: image bytes, optional device path, boot policy, and `from_fv` | Measure the image and report success or failure |
| `with_connection_policy` | `Result<ConnectHandler>` | `&ConnectRequest<'_>`: device path | Determine whether the device path may be connected |
| `with_authentication_policy` | `Result<AuthenticationStateHandler>` | `&AuthenticationStateRequest<'_>`: device path and section-extraction authentication status | Determine whether the file may be used given its authentication status |

All callbacks return `Result<()>`. The following examples define the three request structures and their corresponding
handler wrappers, followed by example factories. The user supplies neither a token nor a registration service.
Each wrapper's `new` method accepts a generic callback and boxes it internally.

#### Image verification and measurement

```rust,ignore
pub struct ImageRequest<'a> {
    pub image: &'a [u8],
    pub device_path: Option<&'a DevicePath>,
    pub boot_policy: bool,
    pub from_fv: bool,
}

pub struct ImageHandler(Box<dyn for<'a> Fn(&ImageRequest<'a>) -> Result<()> + Send + Sync>);

impl ImageHandler {
    pub fn new(
        callback: impl for<'a> Fn(&ImageRequest<'a>) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(callback))
    }
}

fn initialize_secure_boot(
    crypto: Service<dyn CryptoServices>,
    variables: Service<dyn VariableServices>,
) -> Result<ImageHandler> {
    let verifier = SecureBootVerifier::new(crypto, variables)?;
    Ok(ImageHandler::new(move |request| verifier.verify(request)))
}

fn initialize_measurement(
    tpm: Service<dyn TpmServices>,
) -> Result<ImageHandler> {
    let measurement = ImageMeasurement::new(tpm)?;
    Ok(ImageHandler::new(move |request| measurement.measure(request)))
}
```

Verification and measurement share `ImageRequest`, but each registered handler performs only its selected operation.
For core loads, `from_fv` is `true` when the core read the bytes from an FV and `false` otherwise, including
caller-provided buffers. This field is a handler view, not an authorization mechanism for callers; the trusted
boundary is described below.

#### Connection policy

```rust,ignore
pub struct ConnectRequest<'a> {
    pub device_path: &'a DevicePath,
}

pub struct ConnectHandler(Box<dyn for<'a> Fn(&ConnectRequest<'a>) -> Result<()> + Send + Sync>);

impl ConnectHandler {
    pub fn new(
        callback: impl for<'a> Fn(&ConnectRequest<'a>) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(callback))
    }
}

fn initialize_connection_policy(
    policy: Service<dyn ConnectionPolicy>,
) -> Result<ConnectHandler> {
    Ok(ConnectHandler::new(move |request| policy.check(request.device_path)))
}
```

#### Authentication-state policy

```rust,ignore
pub struct AuthenticationStateRequest<'a> {
    pub device_path: &'a DevicePath,
    pub authentication_status: u32,
}

pub struct AuthenticationStateHandler(
    Box<dyn for<'a> Fn(&AuthenticationStateRequest<'a>) -> Result<()> + Send + Sync>,
);

impl AuthenticationStateHandler {
    pub fn new(
        callback: impl for<'a> Fn(&AuthenticationStateRequest<'a>) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(callback))
    }
}

fn initialize_authentication_policy(
    policy: Service<dyn AuthenticationPolicy>,
) -> Result<AuthenticationStateHandler> {
    Ok(AuthenticationStateHandler::new(move |request| {
        policy.check(request.device_path, request.authentication_status)
    }))
}
```

Connection and authentication-state callbacks receive only the fields applicable to their respective calls. The
provider must not hold its registry lock while invoking handlers.

### Component design

`SecurityComponent` tracks the registered handler factories and produces two services: the private registration
service and the core-facing execution service. The services know which handlers must be installed and prevent image
evaluation until all of them are installed, except for the FV bootstrap path described below.

The component has a single static constituent that produces both services. Its `init()` function registers one dynamic
constituent per handler factory. Each dynamic constituent runs when its dependencies are available, constructs its
handler, and installs it through the private registration service.

#### Component construction and service publication

Only one instance of the component is supported and registering a second provider must fail.

```rust,ignore
#[derive(Component)]
#[dispatch(publish_services)]
#[init(init)]
pub struct SecurityComponent {
    expected: Vec<ExpectedHandler>,
    factories: Vec<Box<dyn HandlerDescriptor>>,
}

impl SecurityComponent {
    fn publish_services(
        self,
        tpl: Service<dyn TplServices>,
        mut commands: Commands,
    ) -> Result<()> {
        let provider = SecurityProvider::new(self.expected, tpl)?;
        commands.add_service(provider);
        Ok(())
    }

    fn init(&mut self, add: &mut Registration<Self>) -> bool {
        for descriptor in self.factories.drain(..) {
            add.add_constituent(descriptor.into_constituent());
        }
        true
    }

    fn with_factory<F, M, H>(
        mut self,
        factory: F,
        operation: Operation,
        into_handler: fn(H) -> SecurityHandler,
    ) -> Self
    where
        F: ParamFunction<M, In = (), Out = Result<H>>,
        M: 'static,
        H: 'static,
    {
        let token = RegistrationToken(self.expected.len());
        self.expected.push(ExpectedHandler { token, operation });
        self.factories.push(Box::new(FactoryDescriptor::<F, M, H> {
            factory,
            token,
            into_handler,
            marker: PhantomData,
        }));
        self
    }

    pub fn new() -> Self {
        Self {
            expected: Vec::new(),
            factories: Vec::new(),
        }
    }

    pub fn with_image_verifier<F, M>(self, factory: F) -> Self
    where
        F: ParamFunction<M, In = (), Out = Result<ImageHandler>>,
        M: 'static,
    {
        self.with_factory(factory, Operation::VerifyImage, SecurityHandler::VerifyImage)
    }

    pub fn with_image_measurement<F, M>(self, factory: F) -> Self
    where
        F: ParamFunction<M, In = (), Out = Result<ImageHandler>>,
        M: 'static,
    {
        self.with_factory(factory, Operation::MeasureImage, SecurityHandler::MeasureImage)
    }

    pub fn with_connection_policy<F, M>(self, factory: F) -> Self
    where
        F: ParamFunction<M, In = (), Out = Result<ConnectHandler>>,
        M: 'static,
    {
        self.with_factory(factory, Operation::Connect, SecurityHandler::Connect)
    }

    pub fn with_authentication_policy<F, M>(self, factory: F) -> Self
    where
        F: ParamFunction<M, In = (), Out = Result<AuthenticationStateHandler>>,
        M: 'static,
    {
        self.with_factory(factory, Operation::AuthenticationState, SecurityHandler::AuthenticationState)
    }
}
```

`init()` drains only `factories`, leaving `expected` for the static publisher. With one static receiver constituent,
the composition machinery can move the remaining component into `publish_services` after initialization instead of
cloning it. This requires supporting a consuming receiver for that static constituent; the factories themselves are
never cloned. The publisher moves the complete expected list into the provider.

`SecurityProvider` implements both service traits and exposes both views through `IntoService`:

```rust,ignore
#[derive(IntoService)]
#[service(dyn SecurityRegistration)]
#[service(dyn SecurityExecution)]
struct SecurityProvider {
    // Shared expected entries, registered handlers, and deferral state.
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RegistrationToken(usize);

#[derive(Clone)]
struct ExpectedHandler {
    token: RegistrationToken,
    operation: Operation,
}
```

The provider receives the full expected set before its services become available. An empty set requires explicit
platform policy. Tokens are private and are never supplied by factory authors.

The composition initializer registers the dynamic constituents but does not execute them. Each waits for the private
service published by the static publisher, in addition to its factory's dependencies. A failure to publish services
therefore cannot cause the factories to bypass tracking.

#### Factory descriptors and dynamic constituent dispatch

The component stores the handler factories and, during initialization, converts them into dynamic constituents for
dispatch by the core. Each constituent tracks the factory's parameters together with the private handler registration
service as its dependencies.

When those dependencies are available, the core dispatches the constituent. It calls the factory to construct the
handler, then registers the returned handler with the private service using the associated token. This lets the
service track which expected handlers have been installed.

A private descriptor interface lets the component store factories with different parameter and handler types while
retaining the information needed to construct each constituent:

```rust,ignore
trait HandlerDescriptor: Send + Sync {
    fn into_constituent(self: Box<Self>) -> Box<dyn Component>;
}

struct FactoryDescriptor<F, M, H> {
    factory: F,
    token: RegistrationToken,
    into_handler: fn(H) -> SecurityHandler,
    marker: PhantomData<fn() -> M>,
}

impl<F, M, H> HandlerDescriptor for FactoryDescriptor<F, M, H>
where
    F: ParamFunction<M, In = (), Out = Result<H>>,
    M: 'static,
    H: 'static,
{
    fn into_constituent(self: Box<Self>) -> Box<dyn Component> {
        let Self { factory, token, into_handler, .. } = *self;
        let adapter = RegisterHandler::<F, M, H> {
            factory,
            token,
            into_handler,
            marker: PhantomData,
        };
        Box::new(StructComponent::new(adapter, ()))
    }
}
```

The consuming conversion transfers each factory and its token into exactly one constituent. Neither the factory
descriptors nor their tokens require shared ownership.

The dynamic constituent's adapter implements `ParamFunction` with the factory's dependency tuple and the private
registration service. Its token remains a stored field, not a `Param`:

```rust,ignore
struct RegisterMarker<M, H>(PhantomData<fn() -> (M, H)>);

struct RegisterHandler<F, M, H> {
    factory: F,
    token: RegistrationToken,
    into_handler: fn(H) -> SecurityHandler,
    marker: PhantomData<fn() -> M>,
}

impl<F, M, H> ParamFunction<RegisterMarker<M, H>> for RegisterHandler<F, M, H>
where
    F: ParamFunction<M, In = (), Out = Result<H>>,
    M: 'static,
    H: 'static,
{
    type Param = (F::Param, Service<dyn SecurityRegistration>);
    type In = ();
    type Out = Result<()>;

    fn run(&mut self, input: &mut Option<()>, params: ParamItem<Self::Param>) -> Result<()> {
        let (factory_params, registration) = params;
        match self.factory.run(input, factory_params) {
            Ok(handler) => registration.register(&self.token, (self.into_handler)(handler)),
            Err(error) => {
                registration.fail(&self.token, &error);
                Err(error)
            }
        }
    }
}
```

For the Secure Boot factory, the injected tuple is
`((Service<dyn CryptoServices>, Service<dyn VariableServices>), Service<dyn SecurityRegistration>)`.
The adapter passes only the inner tuple to the factory, then registers its returned `ImageHandler` with the stored
token. The private service marks that specific expected entry complete. Once every expected handler has been
constructed and registered, execution becomes ready.

The composition registrar needs an `add_constituent` path accepting these already-constructed `Component` objects,
so it preserves the adapter's parameter metadata rather than treating the object as another injectable function.

### Internal handler registration

The private registration service and the public core-facing execution service use the same registry. Handler
factories cannot access the private registration API or tokens:

```rust,ignore
enum SecurityHandler {
    VerifyImage(ImageHandler),
    MeasureImage(ImageHandler),
    Connect(ConnectHandler),
    AuthenticationState(AuthenticationStateHandler),
}

trait SecurityRegistration {
    fn register(&self, token: &RegistrationToken, handler: SecurityHandler) -> Result<()>;
    fn fail(&self, token: &RegistrationToken, error: &EfiError);
}
```

The private registration service uses the token to find the expected entry, checks that it is still pending, and
stores the handler there. An invalid token or an entry that is no longer pending indicates an internal error and is
reported as such.

The security service is not ready until every required entry is filled. Before End of DXE, non-FV images are deferred
without evaluating handlers. After End of DXE, incomplete registration is an initialization error.

### Core-facing execution service

The component produces the following public interface for the core. Its contract belongs in an SDK module or a
core-owned abstraction, so the core does not depend on the component crate. This service executes the handlers stored
through private registration; tokens and factory initialization are not part of the core-facing API.

```rust,ignore
pub trait SecurityExecution {
    /// Applies built-in deferral and dispatches image verification and measurement handlers.
    fn authenticate_image(&self, request: &ImageRequest<'_>) -> Result<()>;

    /// Dispatches handlers evaluating section-extraction authentication status for a file.
    fn authenticate_state(&self, request: &AuthenticationStateRequest<'_>) -> Result<()>;

    /// Dispatches handlers deciding whether a device path may be connected.
    fn connect(&self, request: &ConnectRequest<'_>) -> Result<()>;
}
```

`authenticate_image` applies pre-End-of-DXE deferral before checking handler initialization. FV loads may bootstrap
while handlers initialize before End of DXE. After End of DXE, missing handlers are reported to the core as an
initialization error, not a retryable initialization result. No operation executes a partial handler set. Connection
checks with incomplete handlers return `NotReady` before End of DXE and an initialization error afterward. No separate
initialization query is required.

The core uses this service for native security execution and retains the architectural protocol path for platforms
using an existing provider. This component does not publish Security or Security2 architectural protocols.

### Core-to-provider provenance and protocol calls

The platform selects native Patina security or the existing architectural protocol path before any image loads.
Native mode never falls back to legacy behavior if its provider is missing or fails.

In native mode:

1. **Before the service is available**, the core permits FV bootstrap loads only before End of DXE and returns
   `AccessDenied` for other sources. After End of DXE, an absent provider is an initialization error and blocks all
   image loads.
2. **Once the service is available**, the core calls `authenticate_image`. Before End of DXE, non-FV images are
   deferred first; FV images may bootstrap if handlers are incomplete. Otherwise, a complete handler set is required
   for evaluation. Successful FV image authentication is followed by `authenticate_state` with the section
   authentication status, preserving the Security2-then-Security ordering.
3. **Connection checks** use `connect` and never run a partial handler set. Missing or malformed paths must return
   an error.
4. **FV discovery**, separate from image loading, may proceed during bootstrap before End of DXE under the same FV
   trust assumption. Otherwise, it requires the complete handler set and uses `authenticate_state`.

The loader sets `from_fv` from the actual byte source: an FV read is `true`; a caller buffer or another source is
`false`, regardless of its device path. Neither FV origin nor section authentication status alone proves cryptographic
verification. The bootstrap exception must be restricted to core-owned calls; a public boolean alone cannot enforce
that boundary. The cross-crate enforcement mechanism remains open.

Actual FV loads are always exempt from deferral. Before End of DXE, while handlers initialize, they may proceed under
the platform's FV trust assumption. Once all handlers are installed, FV images are passed to them with `from_fv: true`;
FV origin does not bypass the complete handler set. Handlers determine which verification and measurement policies
apply, and section authentication state is evaluated through `authenticate_state`.

Legacy mode retains existing Security/Security2 lookup and fallback behavior. A core request uses either the native
service or the protocol path, never both. This component publishes neither protocol, so external protocol consumers
cannot access its handlers; any other protocol provider has independent policy. PI conformance and compatibility
with consumers requiring these protocols remain open questions.

Rejection before the provider is available cannot enqueue a deferred image; the platform or caller must retry.
Once the service is available, pre-End-of-DXE non-FV deferral uses its deferred-image queue regardless of handler
initialization. Completing handler initialization does not trigger automatic retries.

### End-of-DXE deferral and failure

Handler initialization and End-of-DXE deferral are independent. The provider first defers images with `from_fv: false`
before End of DXE, regardless of handler initialization. It uses the core's byte-source classification, not the device
path, so an FV-looking path cannot exempt a caller-supplied buffer. Requests without paths are also deferred. After
End of DXE, deferral stops, and every image requires the complete handler set before evaluation.

The component preserves EDK II's deferred-image workflow: it records deferred images and boot-policy information
and exposes them through `EFI_DEFERRED_IMAGE_LOAD_PROTOCOL`. Pathless entries require owned image buffers so they can
also be enumerated and retried. The boot manager or platform retries these
images through the normal image-loading path after End of DXE, applying the configured security handlers again.
Signaling End of DXE does not itself retry or approve an image. Returning an error from a handler does not itself
enqueue an image.

The component registers an End-of-DXE event callback that records the phase transition and logs a clear error if
handlers remain pending or failed. This notification cannot prevent the event from being signaled. Subsequent
evaluation reports missing handlers to the core and rejects the request without running a partial handler set.
The core must also track End of DXE so an absent provider cannot leave the FV bootstrap exception enabled.
End-of-DXE and DXE SMM Ready-to-Lock tracking remain separate, including error reporting if third-party images are
loaded in the prohibited interval.

## Guide-Level Explanation

A platform selects handler factories through the builder methods on `SecurityComponent`. It does
not separately calculate a handler count or arrange the order in which dependencies become available. Each factory
receives its injected dependencies and returns a handler. The custom constituent holds the token and privately
registers the returned handler, completing only the corresponding expected entry.

Before End of DXE, non-FV images are deferred and FV images may bootstrap while handlers initialize. After End of
DXE, missing handlers are an initialization error for any image. Once the provider has activated the complete handler
set, the core invokes the native service with the image bytes, boot policy, optional device path, and loader-derived
`from_fv` value. An image with
`from_fv: false` is still deferred until End of DXE by the separate deferral rule. The component publishes
`EFI_DEFERRED_IMAGE_LOAD_PROTOCOL` for deferred-image discovery, but not Security or Security2. Platforms without the
Patina provider retain the existing protocol path.

The FV bootstrap exception is a platform trust decision, not an assertion that the FV was authenticated or that
images executed before handler initialization were measured. The End-of-DXE callback diagnoses incomplete
initialization; evaluation after that boundary fails if handlers are missing. Platforms must provide equivalent
verification and measurement handlers
before replacing any EDK II libraries on which they rely.
