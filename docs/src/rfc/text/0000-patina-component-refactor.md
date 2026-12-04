# RFC: Component Composition

This RFC proposes a refactor to the Patina component model for "component composition", which enables a single Patina
component to represent a set of functionality that is implemented by several independently dispatched parts. A component
that does this is called a _composite component_, and the parts it declares or registers are called its _constituents_.
A component that is not made of constituents is called a _simple component_. These definitions are formalized in the
[Terminology](#terminology) section.

As a separate and optional improvement, the RFC also proposes a way to group a growing list of entry point dependencies
under a single named parameter. This similarly improves component scalability but can be adopted independently of
component composition.

## Change Log

- 2026-11-29: Initial RFC created.

## Terminology

While these terms might seem complex at first, they are really just formalizing specific concepts related to component
composition to avoid ambiguity. In this RFC, a _component_ is a Rust type whose `impl` block is annotated with
`#[component]` and that is registered through `add.component(...)` or `commands.add_component(...)` (introduced in the
RFC). Each component has one or more _entry points_. An entry point is the unit that the dispatcher gates on its
parameter list and runs. Each entry point has a separate parameter list and `MetaData`. A component is either simple or
composite.

- A simple component has one entry point and does not register other components. All existing components today are
  simple components.
- A composite component is made of constituents.
  - A _static_ composite component declares several `#[entry_point]` methods in an `impl` block for a given Rust type.
  - A _dynamic_ composite component has an entry point that registers other components using `Commands::add_component`
    during its execution.
- A constituent is a part of a composite component that the dispatcher gates and runs independently of the composite
  component's other parts.
  - In static composition, a constituent is one of the entry points that the composite component declares.
  - In dynamic composition, a constituent is a component that the composite component registers. It can be a simple
    component or another composite component. The entry point that performs the registration is not one of the
    constituents.

Another way to think about these definitions is as a hierarchy.

- A simple component is a leaf. It has one entry point and registers no other components.
- A static composite component has several entry points in one Rust type. The component is not dispatched as a whole.
  Each entry point it declares is a constituent that is dispatched independently.
- A dynamic composite component has an entry point that is dispatched and registers other components. Each component it
  registers is a constituent, and a constituent can be a simple component or another composite component.

A consequence of these definitions is how components are passed to `add.component(...)`. A simple component, a static
composite component, and a dynamic composite component are all passed to `add.component(...)`, they are all considered
"components". A crate can therefore change a simple component into a composite component without any change to platform
code. Statically declared constituents are entry points in the same `impl` block, so they share a Rust type and cannot
be passed to `add.component(...)` individually. Constituents registered by a dynamic composite component are components,
so a platform can register them directly when their types are public.

The Motivation and Technology Background sections describe today's model, where every component has exactly one entry
point, so they use the word "component" without qualification and treat a component and its entry point as the same
unit. Later sections use the terms above.

## Motivation

A Patina component crate packages a set of functionality for a platform to consume (see
[Component Crate Requirements](../../component/requirements.md)). As more components have been written, some early
indicators of friction have surfaced. They largely stem from increasingly using the dependency injection model at a more
granular scale than the original design anticipated. It has become more apparent that features once thought to be
represented by a single component are composed of logical sets of functionality, each with a distinct set of
dependencies. In addition, even within each logical set of functionality, dependencies are specific to that
functionality, leading to longer and more complex entry point parameter lists.

These problems are numbered in the following sections (P1, P2, P3, etc.) so they can be referred to later in the RFC.

### P1: Dependencies are becoming more granular

A component's entry point is its "dependency expression". The dispatcher runs a component only after every parameter in
its entry point can be resolved from storage (see [Component Interface](../../component/interface.md)). Over time,
dependencies that were once a single parameter are being divided into smaller ones. UEFI Services are the first large
example. Patina moved away from the EDK II DXE Core's monolithic Boot Services and Runtime Services tables toward
granular, single purpose services so that a component declares only what it uses (see
[RFC 0017](0017-uefi-services-component.md)). More granular service interfaces make dependency tracking more precise,
interfaces easier to maintain and use (single responsibility) and allow for breaking interface changes to impact a much
smaller, more relevant API surface. UEFI Services are just one example of this trend that is expected to continue.

### P2: Entry point parameter lists are crowded

Entry points support a fixed number of injected parameters, so a component that needs more must nest parameters in a
tuple. For example, `FbptPublisher` in `patina_performance` nests four services in a tuple, and a comment in its source
states that this keeps the entry point within the parameter limit.

```rust
/// The UEFI services [`FbptPublisher`] needs, grouped into a tuple to stay within the entry point parameter limit.
type FbptServices = (
    Service<dyn EventServices>,
    Service<dyn ConfigurationTableServices>,
    Service<dyn MemoryManager>,
    Service<dyn ProtocolServices>,
);

// ...

fn entry_point(
    self,
    performance: Service<dyn PerformanceManager>,
    runtime_services: patina::uefi::runtime_services::StandardRuntimeServices,
    services: FbptServices,
) -> Result<(), EfiError> {
    Self::_entry_point(runtime_services, performance, services)
}
```

(See
[`components/patina_performance/src/component/fbpt.rs`](https://github.com/OpenDevicePartnership/patina/blob/patina-v24.6.0/components/patina_performance/src/component/fbpt.rs).)

Since a tuple does not have field names, the entry point body has to destructure it by position
(`let (events, config_table, memory, protocols) = services;`) and a comment has to explain why the tuple exists. This
makes the entry point less readable and increases the cognitive load on the integrator. It is likely to get worse as
more services are added and components are built out.

### P3: Functionality is split across several components

Because a component only runs when every parameter resolves, authors can gate a unit of work on the presence of a
service, a protocol, or a HOB. However, to best leverage this capability, component authors often need to work with the
dependency injection system at more than just a single entry point. This has led to functionality being implemented as
several independently gated components instead of one.

As an example, the `patina_performance` documentation states:

> Performance measurement is split into four independent, single-responsibility components, each dispatched only when
> the DXE Core's `PerformanceManager` service is available... A platform registers the components it needs.

(See
[`components/patina_performance/src/component.rs`](https://github.com/OpenDevicePartnership/patina/blob/patina-v24.6.0/components/patina_performance/src/component.rs).)

`patina_mm` divides MM communication between a `SwMmiManager` component, which installs the `SwMmiTrigger` service, and
an `MmCommunicator` component, which consumes it (see
[`components/patina_mm/src/component.rs`](https://github.com/OpenDevicePartnership/patina/blob/patina-v24.6.0/components/patina_mm/src/component.rs)).
`patina_smbios` provides a provider component and, when EDK II driver compatibility is needed, a separate protocol
publisher component (see
[`components/patina_smbios/src/component`](https://github.com/OpenDevicePartnership/patina/tree/patina-v24.6.0/components/patina_smbios/src/component)).

Each piece declares what it needs and runs when those needs are met. The next two problems are related to how the split
currently burdens a Patina binary integrator, due to lack of support for expressing these relationships.

### P4: Integrators must know how functionality is split

Every component that makes up a set of functionality must be public, documented, and understood well enough for an
integrator to find and register it. For example, the `patina_performance` documentation must explain which components
exist and when to use each one. Ideally, the type system could carry that information instead.

An omission is also not obvious. For example, compilation does not fail when a platform registers `SwMmiManager` and
forgets `MmCommunicator`. The platform simply does not get MM communication, which is discoverable later through
documentation or dispatch logs. In general, how a crate divides its functionality is an implementation detail, but right
now, every integrator has to know it and keep up with changes to it. This complicates integration and increases the
likelihood of integration overhead that could be avoided if the burden to account for each individual component were
reduced.

### P5: Some decisions belong to the component author

A parameter list can gate a component on whether a dependency is present, but it cannot gate on a decision. Today, which
components are included is decided solely by the Patina binary integrator in platform code outside the component crate.
The crate author may be better positioned to make that decision at execution time, based on other information.

### How this RFC addresses the problems

This RFC addresses P3, P4, and P5 by letting a component declare or register other components. In turn, that reduces the
impact of P1 and P2. However, it further proposes to reduce the effect of P1 and P2 through a separate, optional
proposal to change how component parameters are managed.

## Technology Background

This section summarizes the parts of the current component model that this RFC builds on. See
[Monolithically Compiled Components](../../dxe_core/component_model.md) and
[Component Interface](../../component/interface.md) for a full description.

- **`Storage`** holds every value a component can depend on, including configuration, services, parsed HOBs, and a few
  core-provided values such as the image handle. New kinds of data are added to `Storage` rather than to the `Component`
  trait, so adding a `Param` type is not a breaking change to existing components.
- **`Param`** is implemented by every type that can appear in an entry point's parameter list, such as `Config<T>`,
  `Service<T>`, `Hob<T>`, and tuples of other `Param`s. `Param::init_state` runs once when a component is registered and
  records what the parameter reads or writes in the component's `MetaData`. `Param::validate` and `Param::get_param` run
  on each dispatch attempt to check whether the parameter can currently be resolved and to retrieve it. Conflicting
  requests, such as `Config<T>` and `ConfigMut<T>` for the same `T`, are caught at registration as a backstop to the
  compile time checks the `#[component]` macro performs on parameter types written literally in the signature.
- **`Component`** is the trait implemented by each dispatchable unit of work, usually through the `#[component]`
  attribute macro. The macro turns one `entry_point` method into a `StructComponent`. `Component::initialize` runs once
  at registration. `Component::run` applies any deferred changes (see `Commands` below), then executes the entry point
  if every parameter resolves.
- **`ComponentInfo`** is implemented by a platform binary to register components, configuration, and services through
  the `Add<Component>`, `Add<Config>`, and `Add<Service>` builders (see
  [`patina_dxe_core/src/component_dispatcher.rs`](https://github.com/OpenDevicePartnership/patina/blob/patina-v24.6.0/patina_dxe_core/src/component_dispatcher.rs)).
  Every component a platform wants to include must be named individually in `components()`.

  An example implementation snippet of `ComponentInfo` for the `Q35` platform is shown below
  [[source](https://github.com/OpenDevicePartnership/patina-dxe-core-qemu/blob/97819433fe3843abd4a62d372ce0c1e90f0e4e71/bin/q35_dxe_core.rs)].

  ```rust
  impl ComponentInfo for Q35 {
    fn configs(mut add: Add<Config>) {
        add.config(patina_mm::config::MmCommunicationConfiguration {
            acpi_base: patina_mm::config::AcpiBase::Mmio(0x0), // Actual ACPI base address will be set during boot
            cmd_port: patina_mm::config::MmiPort::Smi(0xB2),
            data_port: patina_mm::config::MmiPort::Smi(0xB3),
            enable_comm_buffer_updates: false,
            updatable_buffer_id: None,
            comm_buffers: vec![],
        });
        //...
    }

    fn components(mut add: Add<Component>) {
        add.component(AdvancedLoggerComponent::<Uart16550>::new(&LOGGER));
        add.component(q35_services::mm_config_provider::MmConfigurationProvider);
        add.component(q35_services::mm_control::QemuQ35PlatformMmControl::new());
        add.component(patina_mm::component::sw_mmi_manager::SwMmiManager::new());
        add.component(patina_mm::component::communicator::MmCommunicator::new());
        add.component(q35_services::mm_test::QemuQ35MmTest::new());
        //...
    }
  }
  ```

- **The dispatch loop** attempts to run every registered component that has not yet run and removes each one that is
  dispatched, including one whose entry point returns an error. It repeats until a full pass makes no progress. It then
  locks all remaining configuration values, which unblocks components waiting on `Config<T>`, and runs the same loop
  again.
- **`Commands`** is the existing way for a component to change `Storage` (registering a service or a configuration
  value) without conflicting with its `Config<T>` or `ConfigMut<T>` parameters. The change is queued as a closure and
  applied the next time `Storage::apply_deferred` runs, which happens at the start of every `Component::run` call.

This RFC extends the component model in two ways.

- Extends component authoring so that one type can declare several independently dispatched entry points, which makes it
  a static composite component.
- Extends `Commands` and the dispatch loop so that a component can register further components in the same way it
  already registers services and configuration, which makes it a dynamic composite component.

## Goals

1. Let one composite component represent a set of functionality regardless of how many constituents implement it.
2. Allow a component author to decide at dispatch time, using configuration or other logic, which constituents may
   exist.
3. Keep the entry point parameter list as the only dependency expression while not introducing a second, parallel way to
   express dependencies.
4. Preserve the existing dispatch algorithm (iterate to a fixed point, lock configuration, iterate again) without
   requiring the dispatcher to know the final component count up front.
5. Keep composite components diagnosable, so a constituent that is not dispatched can be traced back to the composite
   component that declared or registered it.
6. As an independent, optional improvement, give component authors a way to group related parameters under one named
   type without lengthening the entry point's parameter list.

## Requirements

1. A component must be able to declare several entry points in a single `impl` block and a single public type, each
   dispatched independently as a constituent, for the case where the set of constituents is fixed at compile time.
   - Addresses P3 because splitting functionality does not require a separate public type for each constituent.
   - Addresses P4 because an integrator registers one composite component instead of each constituent.
2. A component must be able to register one or more additional components as a deferred change, through the `Commands`
   parameter already used to defer configuration and service registration.
   - Addresses P3 because functionality can remain split into independently dispatched constituents internally.
   - Addresses P4 because an integrator registers only the composite component.
   - Addresses P5 because the decision to register a constituent can use configuration and other information that is
     available only during dispatch.
3. A dynamically registered component must go through the same initialize, validate, and execute lifecycle as a
   component registered through `ComponentInfo::components`. There must be no second code path for components added
   later.
   - Supports P3 because each constituent is still gated by its parameter list.
   - Supports P5 because a decision made by the component author composes with parameter gating instead of replacing it.
4. The dispatcher's existing two phase loop (iterate, lock configuration, iterate again) must not require new phases or
   a redesigned termination condition. Newly registered components must fit into the existing check for whether anything
   changed during a pass.
   - Follows from the existing design rather than from a specific problem.
5. Component metadata must record which component registered a dynamically registered component, so diagnostics can
   report that component X, registered by component Y, never dispatched.
   - Supports P4 because an integrator registers only the composite component, so a constituent that never dispatches
     must be traceable back to it.
6. Grouping an entry point's parameters under one named type must not require dispatcher changes and must not change how
   the dispatcher validates, schedules, or diagnoses components. This requirement is independent of the other
   requirements.
   - Addresses P1 because growth in the number of granular dependencies is absorbed by a named type instead of the entry
     point signature.
   - Addresses P2 because named fields replace positional tuples.
7. A crate that provides a composite component must document its public constituents and whether registering each one
   directly is supported.
   - Addresses P4 because an integrator can tell what to register and when breaking a composite component apart is
     supported.

## Unresolved Questions

- The final public names for the new APIs, including `Commands::add_component`, the attribute that marks multiple entry
  points in one `impl` block, and whether `IntoComponent` and the `Component` trait are renamed. The `Component` trait
  is the dispatchable form of an entry point, and `IntoComponent` can now produce several of them.
- Whether multiple entry points that share `&self` or `&mut self` (rather than `self` by value) are worth supporting,
  given that each independently dispatched entry point would otherwise receive a copy of the originating struct.
- Whether the dispatcher should detect a component type that is registered more than once, for example when a platform
  registers both a composite component and one of its constituents. Matching on `MetaData::name()` is one option.
- How constituents declared by static composition are named in logs and diagnostics. `MetaData::name()` is derived from
  the type, so entry points declared by the same type would otherwise share a name. Including the entry point method
  name, such as `MmCommunicationSupport::communicator`, is one option.

## Prior Art (Existing PI C Implementation)

The EDK II DXE Core dispatches each driver image independently, based on a dependency expression computed during build
time and placed as a section alongside the PE/COFF image in the Firmware File System (FFS) file. Functionality
associated with a component entry point as defined in this RFC may map to either a DXE module entry point, a
notification/callback mechanism, or a conditional function call.

For example, a DXE module entry point might install a protocol. The same may be done in a Patina component entry point.
However, a DXE module entry point might set up a protocol notification to be triggered when a certain protocol is
installed. A Patina component could do the same, but it can also have another entry point with the protocol dependency
expressed as a parameter. Finally, a DXE module might conditionally invoke a flow based on the presence of a HOB. A
Patina component can achieve the same by having an entry point that takes the HOB as a parameter, making the dependency
explicit and removing the conditional logic from code paths where it is not relevant.

Patina's dependency injection model already replaced the dependency expression with a component's entry point parameter
list (see [Monolithically Compiled Components](../../dxe_core/component_model.md)). This RFC extends that replacement
further by allowing better leverage of Rust's type system and dependency injection to schedule work based on explicit
and more focused dependencies.

## Alternatives

### Keep the current model as-is

Every independently dispatchable piece of a set of functionality remains a separate public component type. Integrators
import and register each one they want. For example, a platform that uses `patina_performance` registers each of its
components.

```rust
fn components(mut add: Add<Component>) {
    add.component(PropertyPublisher::new());
    add.component(FbptPublisher::new());
    add.component(MeasurementProtocolPublisher::new());
    add.component(MmRecordCollector::new());
}
```

#### Keep the current model as-is: Pros

- Simplest mental model. The full set of components is known as soon as `ComponentInfo::components` returns, and nothing
  can be added later.
- The `Storage`, `ComponentDispatcher`, `Component`, and `IntoComponent` types do not change.

#### Keep the current model as-is: Cons

- Every piece must be public, documented, and discoverable by an integrator, which is the documentation burden described
  in P4.
- Forgetting a piece may result in a silent, runtime only gap with no build time warning/error (P4).
- Integrators must learn how a crate divides its functionality and keep up with changes to that division (P4).
- Cannot express a decision the crate author makes. For example, a parameter list gates on whether a dependency is
  present and not on an individual configuration value (P5).
- Each new granular service tends to justify another independently gated component, so the costs above grow as
  granularity increases (P1 and P3).

This is the least preferred alternative. It does not have an immediate implementation cost, but it does not resolve the
problems in the Motivation section.

### Static component bundles

A `ComponentBundle` trait, implemented separately from any component, would let an integrator register a named group in
one call.

```rust
trait ComponentBundle {
    fn bundle(add: Add<Component>);
}

struct PerformanceBundle;

impl ComponentBundle for PerformanceBundle {
    fn bundle(mut add: Add<Component>) {
        add.component(PropertyPublisher::new());
        add.component(FbptPublisher::new());
        add.component(MeasurementProtocolPublisher::new());
        add.component(MmRecordCollector::new());
    }
}
```

#### Static component bundles: Pros

- Minimal effort to implement. There are no macro changes, no `Storage` or dispatcher changes, and no change to
  `Component` or `Param`.
- Keeps the property that the full component list is known at registration time.

#### Static component bundles: Cons

- Moves the list of `add.component(...)` calls from the integrator's code into the bundle author's code without changing
  the components themselves. Every component in the bundle still exists, is still public, and is still registered
  unconditionally (P3 and P4).
- Cannot express decisions made by the component author (P5). `bundle` is not dependency injected and runs at
  registration time, before any component has run, so it cannot use configuration that components finalize during
  dispatch.
- Adds a second grouping concept alongside `Component` instead of extending `Commands`, which already defers structural
  changes for configuration and services.

Bundles are the simplest way to give integrators a single registration point. They address the repeated list of
`add.component` calls but not the limitation that the composition of a set of functionality is always public and always
static.

## Rust Code Design

Component composition now has two mechanisms. Static composition lets one type declare several entry points, each of
which is a constituent that is dispatched independently. Dynamic composition lets a component register further
components while it runs, and each registered component is a constituent. A component that uses either mechanism is a
composite component. Static composition covers the simpler case where the constituents do not vary. See
[Terminology](#terminology) for the definitions used in this section. The names used in the examples are illustrative.

An optional, independent improvement for grouping entry point parameters is described last and does not depend on either
mechanism.

### Static composition

Static composition applies when a composite component always has the same constituents and those are declared as static
entry points.

#### patina_mm static composition example

The split in `patina_mm` between `SwMmiManager` and `MmCommunicator` is used here to illustrate this mechanism.

The `#[component]` attribute accepts more than one method marked `#[entry_point]` in a single `impl` block. Each marked
method is a constituent that is dispatched independently, with a separate `MetaData` and `Param` validation, the same as
if the method were the entry point of a separate component.

```rust
#[derive(Default, Clone)]
pub struct MmCommunicationSupport;

#[component]
impl MmCommunicationSupport {
    #[entry_point]
    fn sw_mmi_trigger(
        self,
        config: Config<MmCommunicationConfiguration>,
        platform_mm_control: Option<Service<dyn PlatformMmControl>>,
        mut commands: Commands,
    ) -> Result<()> {
        // Same behavior as SwMmiManager::entry_point today.
    }

    #[entry_point]
    fn communicator(
        self,
        storage: &mut Storage,
        sw_mmi_trigger: Service<dyn SwMmiTrigger>,
        protocols: Service<dyn ProtocolServices>,
    ) -> Result<()> {
        // Same behavior as MmCommunicator::entry_point today.
    }
}
```

An integrator registers the one composite component.

```rust
// Today
add.component(SwMmiManager::new());
add.component(MmCommunicator::new());

// With static composition
add.component(MmCommunicationSupport);
```

The constituents of a static composite component are entry points and do not have separate Rust types, so an integrator
cannot register one of them without the other.

Something to consider in this case is whether the platform needs to supply a different implementation of the
`SwMmiTrigger` service than that provided by `SwMmiManager`. This could reasonably be a static composite component as
shown since `SwMmiManager` already takes a `MmCommunicationConfiguration` as a dependency that allows customization of
the software MMI trigger details. The configuration is shown below.

```rust
#[derive(Debug, Clone)]
pub struct MmCommunicationConfiguration {
    /// ACPI base address used to access the ACPI Fixed hardware register set.
    pub acpi_base: AcpiBase,
    /// MMI Port for sending commands to the MM handler.
    pub cmd_port: MmiPort,
    /// MMI Port for receiving data from the MM handler.
    pub data_port: MmiPort,
    /// List of Management Mode (MM) Communicate Buffers
    pub comm_buffers: Vec<CommunicateBuffer>,
    /// Enable runtime buffer updates (currently via the MM Communication Buffer Update Protocol).
    /// When enabled, the communicator will register a protocol notify to update
    /// the buffer specified by `updatable_buffer_id`.
    pub enable_comm_buffer_updates: bool,
    /// Buffer ID to update when MM Communication Buffer Update Protocol is installed.
    /// Only used when `enable_comm_buffer_updates` is true.
    /// If None when updates are enabled, no buffer will be updated.
    pub updatable_buffer_id: Option<u8>,
}
```

However, if the platform needs flexibility to supply different implementations of the `SwMmiTrigger` service, it cannot
rely solely on the static composite component. Due to the configuration being available to customize the trigger
details, this would realistically be a static composite component.

#### IntoComponent changes

To let one composite component produce several dispatchable `Component` values, one for each entry point,
`IntoComponent::into_component` returns a collection instead of a single `Box<dyn Component>`.

```rust
pub trait IntoComponent<Input> {
    fn into_component(self) -> Vec<Box<dyn Component>>;
}
```

The `#[component]` macro already generates this implementation for each component. Nothing significant changes for
simple components, since an `impl` block with a single `entry_point` method generates a one element `Vec`. An `impl`
block with multiple `#[entry_point]` methods generates one element per method. `Add<Component>::component` and
`Commands::add_component` (described below) both iterate the returned collection, so a registration call takes the same
path regardless of whether the component is simple or composite.

Each declared entry point receives a copy of `self`, so a type with more than one `#[entry_point]` method must implement
`Clone`. Entry points that take `&self` or `&mut self` and would need to share state across independently scheduled
entry points require an interior mutability design. Some general guidance on storing state in a component is provided in
[Storing State for Later Use](../../component/storing_state.md).

### Dynamic composition

Dynamic composition applies when a constituent's existence depends on information that is available only during
dispatch, such as a configuration value or the result of other runtime logic. It can also be used to break a larger
feature or set of functionality into smaller components. The crate decides whether those components stay private to the
composite component or are public so a platform can register them directly.

To support this, `Commands` gains a method that queues a new component for registration, similar to how `add_config` and
`add_service` already queue their changes.

```rust
impl Commands<'_> {
    /// Registers a new component with the dispatcher the next time deferred commands are applied.
    ///
    /// The new component goes through the same initialize, validate, and execute lifecycle as a component
    /// registered through `ComponentInfo::components`.
    pub fn add_component<I: 'static>(&mut self, component: impl IntoComponent<I> + 'static) {
        let producer = self.producer.clone();
        self.queue.add_command(move |storage| {
            for mut component in component.into_component() {
                component.metadata_mut().set_produced_by(producer.clone());
                storage.stage_component(component);
            }
        });
    }
}
```

`Storage` gains a place to hold components that have been queued but not yet given to the dispatcher.

```rust
pub struct Storage {
    // ...existing fields...
    staged_components: Vec<Box<dyn Component>>,
}

impl Storage {
    pub(crate) fn stage_component(&mut self, component: Box<dyn Component>) {
        self.staged_components.push(component);
    }

    pub fn take_staged_components(&mut self) -> Vec<Box<dyn Component>> {
        core::mem::take(&mut self.staged_components)
    }
}
```

Note: `take_staged_components` and `Storage::apply_deferred` (already exists) are called by `ComponentDispatcher`, which
is in the `patina_dxe_core` crate, so they are `pub` instead of `pub(crate)`. `stage_component` is only called by
`Commands`, so it is `pub(crate)`.

`MetaData` gets an optional field recording which component registered a given component, and the `Component` trait
gains a mutable accessor so the registration can set it. This satisfies Requirement 5.

```rust
impl MetaData {
    pub(crate) fn set_produced_by(&mut self, producer: Cow<'static, str>) {
        self.produced_by = Some(producer);
    }

    /// The name of the component that registered this component with `Commands::add_component`, if any.
    pub fn produced_by(&self) -> Option<Cow<'static, str>> {
        self.produced_by.clone()
    }
}

pub trait Component {
    // ...existing methods...
    fn metadata_mut(&mut self) -> &mut MetaData;
}
```

`Commands` already receives `&mut MetaData` during `Param::init_state`, so it can capture the name of the component it
belongs to once at registration. The name is stored in the parameter state and copied into a new `producer` field each
time `get_param` creates the `Commands` value.

```rust
pub struct Commands<'storage> {
    queue: &'storage mut Deferred,
    producer: Cow<'static, str>,
}

unsafe impl Param for Commands<'_> {
    type State = Cow<'static, str>;
    // ...
    fn init_state(_storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        if meta.access().has_deferred() {
            return Err(Cow::from("Commands conflicts with a previous Commands access."));
        }
        meta.access_mut().deferred();
        Ok(meta.name())
    }
}
```

#### How the dispatcher treats a registered component

The existing `ComponentDispatcher::dispatch` performs one pass over `self.components`. The loop body is simplified in
these examples. A component that returns `Ok(false)` could not be dispatched yet and is kept for a later pass.

```rust
pub(crate) fn dispatch(&mut self) -> bool {
    let len = self.components.len();
    self.components.retain_mut(|component| {
        matches!(component.run(&mut self.storage), Ok(false))
    });
    len != self.components.len()
}
```

`Component::run` calls `storage.apply_deferred()` before it runs a component's entry point. That call is what turns a
queued `Commands::add_component` into a staged component in `Storage`, but only when a later component's `run` is
called, because `apply_deferred` runs at the start of `run` and not at the end. If a component calls `add_component` as
the last thing that happens during a pass, the call would not be applied unless something flushes the queue afterward.
So, `dispatch` is updated to flush the queue and then drain what may have been staged.

```rust
pub(crate) fn dispatch(&mut self) -> bool {
    let len = self.components.len();
    self.components.retain_mut(|component| {
        matches!(component.run(&mut self.storage), Ok(false))
    });
    let existing_dispatched = len != self.components.len();

    // Flush any Commands::add_component() calls queued during this pass, including ones made by the last
    // component evaluated above, whose deferred queue would otherwise not be applied until some later
    // component's run() call.
    self.storage.apply_deferred();

    let staged = self.storage.take_staged_components();
    let staged_any = !staged.is_empty();
    for component in staged {
        // This is the function already used for components registered through ComponentInfo::components. It calls
        // Component::initialize, which registers the component's Param access requirements in a clean MetaData,
        // and places it in self.components or self.rejected depending on whether initialization succeeds.
        self.insert_component(self.components.len(), component);
    }

    existing_dispatched || staged_any
}
```

The following steps describe a pass in which a dynamic composite component `A` registers a constituent `B`. To keep the
steps simple, `A`, `B`, and the other components mentioned each have one entry point, so the dispatcher holds one
`Component` value for each.

1. The `retain_mut` loop evaluates `A`. `A.run(&mut self.storage)` first applies any deferred commands left over from
   earlier components in the same pass, then runs `A`'s entry point, which calls `commands.add_component(B)`. This only
   queues a closure, so nothing is staged yet.
2. If another component `C` runs later in the same pass, `C.run` applies deferred commands at its start, which is when
   `B` is pushed into `Storage::staged_components`. If `A` was the last component evaluated in the pass, this does not
   happen automatically, which is why `dispatch` calls `storage.apply_deferred()` immediately after the loop.
3. `dispatch` drains `staged_components` and calls `insert_component` for `B`, as if `B` had been passed to
   `ComponentInfo::components` before dispatch began. `B.initialize(&mut self.storage)` runs and registers the `Param`
   access requirements of `B`. `B` is then placed in `self.components` or `self.rejected`.
4. `dispatch` reports that something changed if an existing component was dispatched in step 1 or at least one component
   was staged in step 3. The outer loop (see "Technology Background") continues while something changed, so `B` is
   guaranteed at least one more pass before the dispatcher can stop.
5. From this point the dispatcher handles `B` like any component that was known from the start. It is validated and
   retried across passes, and it is eventually dispatched or reported by `display_not_dispatched`.
   `B.metadata().produced_by()` returns the name of `A`, so diagnostics can report that `B`, registered by `A`, was
   never dispatched instead of just stating that `B` was never dispatched.
6. If the entry point of `B` calls `commands.add_component` in turn, the same steps repeat for the component it
   registers. The proposal currently does not impose a recursion limit. Though, that could be added if necessary.
7. The existing two phase transition is not impacted. It locks configuration once a full pass makes no progress and then
   runs the loop again, and that decision is driven entirely by whether anything changed in the last full pass, which
   already accounts for newly staged components through step 4. A composite component that needs `ConfigMut<T>` to
   decide what to register does not run, and therefore does not register anything, until that requirement is satisfied
   under the existing `Config` and `ConfigMut` rules.

```mermaid
---
config:
  layout: elk
  look: handDrawn
displayMode: compact
---
graph LR
    A[retain_mut over existing components] --> B[storage.apply_deferred]
    B --> C[storage.take_staged_components]
    C --> D{Any staged?}
    D -- Yes --> E[insert_component for each<br/>initialize, then components or rejected]
    D -- No --> F[nothing staged]
    E --> G[return existing dispatched OR any staged]
    F --> G
```

#### patina_smbios example

`patina_smbios` provides `SmbiosProvider` and `SmbiosProtocolPublisher`, both of which are simple components. A dynamic
composite component can decide which of them to register based on how the platform configures it. This is just an
example of how this could be used, it is not necessarily suggesting that this code be refactored this way (that's a
separate topic).

```rust
#[derive(Default)]
pub struct SmbiosSupport {
    pub major: u8,
    pub minor: u8,
    pub edk2_protocol: bool,
}

#[component]
impl SmbiosSupport {
    fn entry_point(self, mut commands: Commands) -> Result<()> {
        commands.add_component(SmbiosProvider::new(self.major, self.minor));
        if self.edk2_protocol {
            commands.add_component(SmbiosProtocolPublisher::new());
        }
        Ok(())
    }
}
```

```rust
// The integrator registers the composite component regardless of how many constituents it currently has.
fn components(mut add: Add<Component>) {
    add.component(SmbiosSupport { major: 3, minor: 9, edk2_protocol: true });
}
```

Here `SmbiosSupport` is a dynamic composite component. Its entry point is dispatched and registers `SmbiosProvider` and,
when configured, `SmbiosProtocolPublisher`, which are its constituents. The decision input in this example is a field
set by the integrator. It could instead be a `Config<T>` or other injected dependency of the composite component.

### Using static and dynamic composition together

The two mechanisms are not mutually exclusive. A type with several `#[entry_point]` methods is a static composite
component, and one of those entry points can also call `commands.add_component`, which makes the type a dynamic
composite component as well. That entry point is then a constituent of the static composition and the registering entry
point of the dynamic composition. A component that is registered dynamically can itself declare several entry points.

The mechanisms differ in ways that matter when choosing between them.

- The constituents of a static composite component are known when the component is registered, so they appear in
  diagnostics even if none of them can be dispatched. Those of a dynamic composite component are registered when its
  entry point runs, so diagnostics report only the composite component if that entry point is not dispatched.
- A dynamic composite component can decide which constituents to register. Its constituents are also components, so the
  crate can make their types public and let a platform register them directly, if desired.

Static composition is all or nothing because its constituents are entry points that are included in the single
registration of the static composite component by the integrator. That does not mean each entry point will run, but each
entry point will be evaluated to run. Dynamic composition is useful when the composition depends on runtime conditions.
Also, simple components that have a single entry point and do not require dynamic registration are a straightforward way
to provide a basic component.

### Documenting composite components

An integrator registers a composite component without needing to know how it is built. However, the integrator does need
to know what it is made of and whether any constituent is supported for direct registration. A crate that provides a
composite component communicates this in at least the following three places.

1. The crate and module documentation names the composite component as the registration point. The documentation of the
   composite component lists each constituent with its purpose and dependencies. For a dynamic composite component, it
   also states whether registering each constituent directly is supported and when to do so.
2. Visibility in Rust matches the documentation. A constituent registered by a dynamic composite component is not `pub`
   when it is an implementation detail, and it is `pub` when direct registration is supported. Note that a constituent
   declared by static composition cannot be registered directly because it is an entry point and not a component.
3. Diagnostics show lineage. `MetaData::produced_by()` identifies the composite component that registered a dynamically
   registered constituent, so logs and `display_not_dispatched` output connect a constituent that is waiting on a
   dependency to the composite component the integrator registered.

An integrator can use the following approach to decide what to register.

1. Register the composite component. This is the default path and the one the crate supports most fully.
2. If the behavior must differ, use the configuration of the composite component first.
3. Break the composite component apart if its documentation supports registering the needed constituents directly. The
   integrator then registers those constituents instead of the composite component and takes over the decisions the
   composite component made, including which other constituents are needed. Constituents added in later versions of the
   crate are not included automatically. In most cases, it is preferable to simply provide a composite component with
   enough configuration that the integrator does not need to break it apart.

Authors should keep the components that a dynamic composite component registers private by default and offer behavior
choices as configuration on the composite component. Such a constituent should be made public only when a platform
plausibly needs to replace what the composite component does. For example, a platform might supply a different
`SwMmiTrigger` and only need `MmCommunicator`. Each public constituent should be documented and tested for direct
registration. The [Component Crate Requirements](../../component/requirements.md) will be updated with these
expectations when this RFC is accepted.

### Optional enhancement, grouped dependency parameters

The enhancement in this section is independent of component composition. It can be adopted, deferred, or rejected
without affecting what is described above, and it addresses P1 and P2 without the rest of this RFC.

The proposal is that a derive macro implements `Param` for a user named struct by creating the `Param` implementation of
each field. This is the same algorithm the existing tuple `Param` implementations use, but keyed by field name instead
of position.

```rust
#[derive(Params)]
struct FbptServices {
    events: Service<dyn EventServices>,
    config_table: Service<dyn ConfigurationTableServices>,
    memory: Service<dyn MemoryManager>,
    protocols: Service<dyn ProtocolServices>,
}
```

```rust
fn entry_point(
    self,
    performance: Service<dyn PerformanceManager>,
    runtime_services: StandardRuntimeServices,
    services: FbptServices,
) -> Result<()> {
    // Use services.events, services.config_table, services.memory, and services.protocols by name.
}
```

A group that contains `Config<T>` or `Hob<T>` takes a lifetime parameter in the same way those types do. Each field
keeps its name, so the entry point body does not have to unpack a tuple by position, and a group can nest other groups
without hitting the parameter count limit of the tuple `Param` implementations. A dispatcher change is not expected to
be necessary. Conflicts between grouped parameters, such as two groups that both request `ConfigMut<T>` for the same
`T`, will be caught by the `Access` check in `Param::init_state`. That check already covers tuples, since the compile
time checks in the `#[component]` macro only recognize parameter types written literally in the entry point signature.

## Guide-Level Explanation

Most components remain simple components and need no change. A simple component has one entry point, declares the
dependencies that entry point needs, and is dispatched when they are available.

Component composition adds a second kind of component. A composite component presents a set of functionality as a single
component and relies on constituents to do the work. An author chooses between two mechanisms depending on when the
composition is decided.

If the constituents are always the same, the component can declare several `#[entry_point]` methods in one `impl` block
instead of the author writing several separate types. This is a static composite component. Each method is a constituent
that is dispatched independently and declares only the dependencies it needs. An integrator registers the one type and
gets all of the functionality. Because the constituents are entry points and not separate types, an integrator cannot
register only part of the functionality through them.

If whether a constituent should exist depends on a runtime condition, such as a configuration value, the component can
instead register it from its entry point with `commands.add_component(...)`. This is a dynamic composite component. The
constituent is an ordinary component, and the crate decides whether to make its type public. Its parameter list still
decides when it runs, so a decision made by the composite component and the availability of dependencies work together.

For an integrator, registration looks the same as it does today. Any component, simple or composite, is added with
`add.component(SomeComponent)` inside `ComponentInfo::components`. How a crate divides its functionality can change
without any change to platform code, including turning a simple component into a composite component. The documentation
of a composite component says which constituents, if any, can be registered directly (see "Documenting composite
components"). The entry point parameter list is still the only dependency expression, whether an entry point belongs to
a simple component, a composite component, or a component that a composite component registers.

The grouped dependency parameters proposal overlaps with component composition in the problems it addresses, but it is a
separate, smaller change that can be adopted independently.
