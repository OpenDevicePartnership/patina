# RFC: Component Composition

This RFC proposes a refactor to the Patina component model for "component composition", which enables a single Patina
component to represent a set of functionality that is implemented by several independently dispatched parts. A component
that does this is called a _composite component_, and the parts it declares or registers are called its _constituents_.
A component that is not made of constituents is called a _simple component_. These definitions are formalized in the
[Terminology](#terminology) section.

Composition has two forms. In _static composition_, one Rust type declares several independently dispatched methods
called _dispatch points_ that share a single instance of the type. In _dynamic composition_, a dispatch point registers
other components while the dispatcher is running. This RFC separates the parameter types that any component may request
(`Param`) from the subset that a dynamically registered component may request (`DynamicParam`).

As a separate and optional improvement, the RFC also proposes a way to group a growing list of dependencies under a
single named parameter. This similarly improves component scalability but can be adopted independently of component
composition.

## Change Log

- 2026-11-29: Initial RFC created.
- 2026-12-14: Revised based on review feedback and further considerations.
  - Removed the `entry_point` method convention in favor of `#[dispatch_point]`, an attribute on each dispatchable
    method. Every component must use the attribute.
  - Removed `&Storage` and `&mut Storage` as component parameters so that all access goes through explicit parameter
    types.
  - Added `DynamicParam` to define which parameters a component registered during dispatch (dynamic) may request.
  - Added support for late parsing of `Hob<T>` so that dynamically registered components can request HOBs.
  - Replaced a copy of `self` per entry point with one shared instance (`&self`) for components that have several
    dispatch points. Components with one dispatch point keep today's receivers (`self`, `&self`, or `&mut self`) to
    retain compatibility and provide flexibility for simple components.
  - Expanded the alternatives section with the approaches discussed since the initial draft.

## Terminology

While these terms might seem complex at first, they are really just formalizing specific concepts related to component
composition to avoid ambiguity. In this RFC, a _component_ is a Rust type whose `impl` block is annotated with
`#[component]` and that is registered through `add.component(...)` or `commands.add_component(...)` (introduced in this
RFC). Each component has one or more _dispatch points_. A dispatch point is a method marked `#[dispatch_point]`. It is
the unit that the dispatcher gates on its parameter list and runs. Each dispatch point has a separate parameter list and
`MetaData`. Today, every component has exactly one entry point, the `entry_point` method. This RFC removes that
convention. The method of a simple component becomes its single dispatch point, marked with the attribute.

The term "dispatch point" is used instead of "entry point" because a component can now have several of them, and an
entry point suggests the single start of a binary. Each dispatch point has its own set of parameters and metadata that
are evaluated independently of other dispatch points.

A component is either simple or composite.

- A simple component has one dispatch point and does not register other components. All existing components today are
  simple components.
- A composite component is made of constituents.
  - A _static_ composite component declares several `#[dispatch_point]` methods in an `impl` block for a given Rust
    type.
  - A _dynamic_ composite component has a dispatch point that registers other components using `Commands::add_component`
    during its execution.
- A constituent is a part of a composite component that the dispatcher gates and runs independently of the composite
  component's other parts.
  - In static composition, a constituent is one of the dispatch points that the composite component declares.
  - In dynamic composition, a constituent is a component that the composite component registers. It can be a simple
    component or another composite component. The dispatch point that performs the registration is not one of the
    constituents.

Another way to think about these definitions is as a hierarchy.

- A simple component is a leaf. It has one dispatch point and registers no other components.
- A static composite component has several dispatch points in one Rust type. The component is not dispatched as a whole.
  Each dispatch point it declares is a constituent that is dispatched independently.
- A dynamic composite component has a dispatch point that is dispatched and registers other components. Each component
  it registers is a constituent, and a constituent can be a simple component or another composite component.

A consequence of these definitions is how components are passed to `add.component(...)`. A simple component, a static
composite component, and a dynamic composite component are all passed to `add.component(...)`, they are all considered
"components". A crate can therefore change a simple component into a composite component without any change to platform
code. Statically declared constituents are dispatch points in the same `impl` block, so they share a Rust type and
cannot be passed to `add.component(...)` individually. Constituents registered by a dynamic composite component are
components, so a platform can register them directly when their types are public.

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
  `Service<T>`, `Hob<T>`, and tuples of other `Param`s. Two parts of the trait matter for this RFC.
  - `Param::init_state` runs once when a component is registered and records what the parameter reads or writes in the
    component's `MetaData`. It can also change `Storage`. For example, `ConfigMut<T>` unlocks its configuration value
    and `Hob<T>` registers the parser for `T`.
  - `Param::validate` and `Param::get_param` run on each dispatch attempt to check whether the parameter can currently
    be resolved and to retrieve it.

  Conflicting requests, such as `Config<T>` and `ConfigMut<T>` for the same `T`, are caught at registration as a
  backstop to the compile time checks the `#[component]` macro performs on parameter types written literally in the
  signature.

- **`Component`** is the trait implemented by each dispatchable unit of work, usually through the `#[component]`
  attribute macro. The macro turns one `entry_point` method into a `StructComponent`. The method's first parameter can
  be `self`, `mut self`, `&self`, or `&mut self`. `Component::initialize` runs once at registration. `Component::run`
  applies any deferred changes (see `Commands` below), then executes the entry point if every parameter resolves.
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
- **Configuration locking** is what orders `ConfigMut<T>` and `Config<T>` consumers. Every configuration value starts
  locked. Registering a component with a `ConfigMut<T>` parameter unlocks `T`, `ConfigMut<T>` consumers only run while
  `T` is unlocked, and `Config<T>` consumers only run once it is locked. A value is locked by a component calling
  `lock()` or by the core between the two dispatch loops. Nothing unlocks it afterward except registering another
  component with a `ConfigMut<T>` parameter, because `ConfigMut<T>::init_state` unlocks the value. That is why
  registration is expected to finish before dispatch starts.
- **HOB parsing** happens once, before the first dispatch pass. The core walks the HOB list and, for each guided HOB,
  runs the parsers that components registered through `Hob<T>::init_state`. A guided HOB with no registered parser is
  logged and not stored.
- **`Commands`** is the existing way for a component to change `Storage` (registering a service or a configuration
  value) without conflicting with its `Config<T>` or `ConfigMut<T>` parameters. The change is queued as a closure and
  applied the next time `Storage::apply_deferred` runs, which happens at the start of every `Component::run` call.

This RFC extends the component model in four ways.

- Extends component authoring so that one type can declare several independently dispatched dispatch points that share
  one instance, which makes it a static composite component.
- Extends `Commands` and the dispatch loop so that a component can register further components in the same way it
  already registers services and configuration, which makes it a dynamic composite component.
- Adds a `DynamicParam` marker trait so that the parameters whose `init_state` assumes registration before dispatch
  cannot be requested by a component that is registered during dispatch.
- Extends HOB handling so that a `Hob<T>` requested by a dynamically registered component can still be satisfied.

## Goals

1. Let one composite component represent a set of functionality regardless of how many constituents implement it.
2. Allow a component author to decide at dispatch time, using configuration or other logic, which constituents may
   exist.
3. Keep the dispatch point's parameter list as the only dependency expression while not introducing a second, parallel
   way to express dependencies.
4. Preserve the existing dispatch algorithm (iterate to a fixed point, lock configuration, iterate again) without
   requiring the dispatcher to know the final component count up front.
5. Keep composite components diagnosable, so a constituent that is not dispatched can be traced back to the composite
   component that declared or registered it.
6. Make the restrictions on dynamic registration explicit in the type system so that an unsupported dependency is a
   compile time error, not a component that silently does not dispatch.
7. Let the dispatch points of a static composite component share state intentionally, without each one holding its own
   copy of the component.
8. As an independent, optional improvement, give component authors a way to group related parameters under one named
   type without lengthening the dispatch point's parameter list.

## Requirements

1. A component must be able to declare several dispatch points in a single `impl` block and a single public type, each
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
6. A component registered through `Commands::add_component` must only be able to request parameters that are marked
   `DynamicParam`. For a component whose type is known at the call site, a violation must be a compile time error. For
   other registration paths, `ConfigMut<T>`, the only built-in parameter that is not dynamically registrable, must
   reject registration at runtime.
   - Follows from the configuration locking and HOB parsing behavior described in the Technology Background.
7. A `Hob<T>` requested by a dynamically registered component must resolve from HOBs that were present at boot, even if
   no component registered before dispatch requested `T`.
   - Supports P5 because a decision made during dispatch can depend on HOB data.
8. A component with several dispatch points must share one instance between them and must not require `Clone`. A
   component with a single dispatch point must keep the receivers (`self`, `&self`, or `&mut self`) that it can use
   today.
   - Supports P3 and P4 without forcing a receiver change on components that do not use composition.
9. Grouping a dispatch point's parameters under one named type must not require dispatcher changes and must not change
   how the dispatcher validates, schedules, or diagnoses components. This requirement is independent of the other
   requirements.
   - Addresses P1 because growth in the number of granular dependencies is absorbed by a named type instead of the
     dispatch point signature.
   - Addresses P2 because named fields replace positional tuples.
10. A crate that provides a composite component must document its public constituents and whether registering each one
    directly is supported.
    - Addresses P4 because an integrator can tell what to register and when breaking a composite component apart is
      supported.
11. A component must obtain configuration, services, HOBs, protocols, and deferred changes through explicit parameter
    types. `&Storage` and `&mut Storage` are not parameters.
    - Supports Goal 3 because the parameter list stays the complete and accurate dependency expression, and it keeps the
      eligibility rules for dynamic registration enforceable.

## Unresolved Questions

- Whether the dispatcher should detect a component type that is registered more than once, for example when a platform
  registers both a composite component and one of its constituents. Matching on `MetaData::name()` is one option.

## Prior Art (Existing PI C Implementation)

The EDK II DXE Core dispatches each driver image independently, based on a dependency expression computed during build
time and placed as a section alongside the PE/COFF image in the Firmware File System (FFS) file. Functionality
associated with a component dispatch point as defined in this RFC may map to either a DXE module entry point, a
notification/callback mechanism, or a conditional function call.

For example, a DXE module entry point might install a protocol. The same may be done in a Patina component dispatch
point. However, a DXE module entry point might set up a protocol notification to be triggered when a certain protocol is
installed. A Patina component could do the same, but it can also have another dispatch point with the protocol
dependency expressed as a parameter. Finally, a DXE module might conditionally invoke a flow based on the presence of a
HOB. A Patina component can achieve the same by having a dispatch point that takes the HOB as a parameter, making the
dependency explicit and removing the conditional logic from code paths where it is not relevant.

Patina's dependency injection model already replaced the dependency expression with a component's entry point parameter
list (see [Monolithically Compiled Components](../../dxe_core/component_model.md)). This RFC extends that replacement
further by allowing better leverage of Rust's type system and dependency injection to schedule work based on explicit
and more focused dependencies.

The PI specification also has precedent for a driver participating in dispatch. A DXE driver can request that the DXE
Core dispatch drivers again through the DXE Services table. Dynamic composition is a typed, dependency injected version
of that idea, and the restrictions in this RFC exist because Patina's configuration and HOB handling assume that the
full set of components is known before dispatch starts.

## Alternatives

### Composition model and registration timing

#### Keep the current model as-is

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

Pros:

- Simplest mental model. The full set of components is known as soon as `ComponentInfo::components` returns, and nothing
  can be added later.
- The `Storage`, `ComponentDispatcher`, `Component`, and `IntoComponent` types do not change.

Cons:

- Every piece must be public, documented, and discoverable by an integrator (P4).
- Forgetting a piece may result in a silent, runtime only gap with no build time warning or error (P4).
- Integrators must learn how a crate divides its functionality and keep up with changes to that division (P4).
- Cannot express a decision the crate author makes. For example, a parameter list gates on whether a dependency is
  present and not on an individual configuration value (P5).
- Each new granular service tends to justify another independently gated component, so the costs above grow as
  granularity increases (P1 and P3).

**Why it was not selected:** It has no implementation cost, but it does not resolve the problems in the Motivation
section.

#### Static component bundles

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

Pros:

- Minimal effort to implement. There are no macro changes, no `Storage` or dispatcher changes, and no change to
  `Component` or `Param`.
- Gives every crate the same, easy to describe registration pattern.
- Keeps the property that the full component list is known at registration time.

Cons:

- Moves the list of `add.component(...)` calls from the integrator's code into the bundle author's code without changing
  the components themselves. Every component in the bundle still exists as a type and is still registered
  unconditionally (P3 and P4).
- Cannot express decisions made by the component author (P5). `bundle` is not dependency injected and runs at
  registration time, before any component has run, so it cannot use configuration that components finalize during
  dispatch.
- Adds a second grouping concept alongside `Component` instead of extending `Commands`, which already defers structural
  changes for configuration and services.

**Why it was not selected:** Bundles are the simplest way to give integrators a single registration point. They address
the repeated list of `add.component` calls but not the limitation that the composition of a set of functionality is
always public and always static.

#### Static composition only

In this approach, only static composition is provided. Conditional work is expressed through existing parameter gating,
where a component produces a service, configuration value, or other `Param` that later dispatch points depend on. This
facilitates patterns that have natural dependencies between components, where one component's output serves as another's
input.

Pros:

- One mechanism keeps crate designs consistent and avoids having different composition strategies in different crates
  increasing cognitive load to understand the composition model.
- All constituents are known when the component is registered, so they appear in diagnostics even when none can be
  dispatched.
- No lifecycle questions for configuration locking or HOB parsing.
- Smallest implementation for component composition as defined in this RFC.

Cons:

- A decision that depends on the value of a `Param` item, instead of its presence, needs an extra signal type such as a
  service installed only to gate the other work.
- The set of constituents is fixed at compile time. Work that is collected at runtime, such as one component per test
  case in `patina_test`, cannot be expressed.
- Constituents that share fields can become coupled through that shared state, with dispatch points that only work after
  another has run.

**Why it was not selected alone:** It does not cover P5 or collection driven cases without extra signals. It remains the
recommended first mechanism and the default when the set of constituents is fixed. See the unresolved question on
delivering the mechanisms separately.

#### Dynamic composition only

Only dynamic composition is provided, and a fixed set of constituents is registered by a dispatch point that calls
`add_component` for each one.

Pros:

- One mechanism for every composite component.
- The explicit `add_component(constituent)` call encourages separation of concerns, since each constituent is its own
  type with its own parameter list and no shared fields.
- Constituents are ordinary components, so a crate can make them public for direct registration.
- Covers collection driven cases such as `patina_test`.

Cons:

- A fixed set of constituents needs a registering dispatch point and a registration step that static composition does
  not.
- Constituents do not exist until the registering dispatch point runs, so diagnostics cannot list them if it never runs.
- Every parameter must reason about registration during dispatch, which is the source of the restrictions described by
  `DynamicParam`.

**Why it was not selected alone:** Static composition covers fixed sets with less overhead. Dynamic composition is
retained because P5 and runtime registration cases need it.

#### Registration-only initialization

A new component type with a registration-only interface that runs during component initialization before dispatch begins
and does not have dependency injection. The initialization function is an add-only registrar that can add components,
services, and configuration values but cannot retrieve anything.

Pros:

- Every constituent is registered before dispatch begins, so the dispatcher sees a flat queue and the lifecycle gaps
  that affect `ConfigMut<T>` and `Hob<T>` cannot occur.
- Parameters do not need to know about late registration, so there is nothing for future parameters to maintain.
- A registration can select one executable, such as `Self::method`, a function, or a closure that captures data.
- A static list of collected items, such as the `patina_test` registry, can be registered this way.

Cons:

- The initializer does not have dependency injection. A decision can use fields on the component but not `Config<T>`, a
  service, or a protocol, which limits the goal of letting the author decide at dispatch time (Goal 2, P5).
- It runs before any component dispatches, so it cannot depend on anything another component produces.
- Adds a second kind of component and a second authoring style next to `#[component]`.

**Why it was not selected:** `DynamicParam` and late `Hob<T>` parsing close the same lifecycle gaps while keeping
dependency injection available for the decision. A single authoring style is also easier to teach. The registrar remains
a viable fallback if the restricted dynamic model proves too difficult to maintain.

#### Unrestricted registration during dispatch

Any component can be registered through `Commands::add_component` and request any `Param`.

Pros:

- One set of parameters everywhere and no new trait.
- Simplest API.

Cons:

- A registered component with a `ConfigMut<T>` parameter does not run if `T` is already locked, and registering it can
  unlock a value that `Config<T>` consumers have already read.
- A registered component with a `Hob<T>` parameter is not dispatched if `T` was not requested before dispatch, because
  the single HOB parsing pass has already finished.
- Every future parameter has to consider registration during dispatch.

**Why it was not selected:** The problems appear as components that silently fail to dispatch. `DynamicParam` makes the
restriction explicit and `Hob<T>` gains late parsing, which are described later.

### Authoring and parameter eligibility

#### Type-level derive with method lists

A derive macro with attributes on the type names the dispatch points and an optional initializer.

```rust
#[derive(Component, Clone)]
#[dispatch(publish_properties, publish_boot_table)]
#[init(configure)]
pub struct PerformanceSupport {
    collect_mm_records: bool,
}
```

Pros:

- Derive macros with attributes are the common Rust way to attach behavior to a type.
  - The current `#[component]` attribute on an `impl` block goes against that grain.
- The type declaration shows what is always registered and where runtime selections happen.
- The methods are ordinary methods in any `impl` block.

Cons:

- A derive attribute cannot inspect methods in a separate `impl` block, so the compile time conflict check that
  `#[component]` performs on each signature is lost by default. A separate `#[validate_params]` attribute on each method
  restores it, but identification and validation become two annotations that can drift apart. A method listed without
  the attribute is only checked at registration.
- Compile errors point at the type attribute and not at the offending method.

**Why it was not selected:** An attribute on each method combines identification and validation, keeps errors on the
method, and keeps `#[component]` unchanged.

#### Naming the dispatchable method

Several options have been proposed for the attribute on the dispatchable method: `#[entry_point]`, using `#[dispatch]`,
and `#[dispatch_point]`.

Pros and cons:

- `entry_point` is familiar and already used by every component. However, it suggests the single start of a binary,
  which is misleading and confusing when a component has several.
- `dispatch` avoids the binary analogy but reads as a verb, so it is less clear as the name of a thing than a noun.
- `dispatch_point` is a noun, keeps the familiar "point" ending, and names what the dispatcher does with it.
- Accepting the existing `entry_point` method alongside the attribute would avoid touching existing components. But, it
  leaves two ways to declare a dispatch point, keeps the misleading name, and makes it unclear whether a lone method is
  a dispatch point.

**Why `dispatch_point` was selected:** It removes the analogy without losing the clarity of a noun. The `entry_point`
convention is removed, so every component adds the attribute. This is a simple refactoring change described in
[Migration and compatibility](#migration-and-compatibility).

#### `Param::DYNAMIC` constant instead of a trait

Add `const DYNAMIC: bool` to `Param`, defaulting to false, instead of a separate `DynamicParam` trait.

Pros:

- Avoids a second trait and a single implementation site per parameter.
- Readable at runtime, so a type-erased registration path can check it.
- A compile time check is possible by asserting the constant in a const context.

Cons:

- The restriction is not part of the type's bounds, so generic code cannot require it with a `where` clause and the
  compiler cannot name the problematic parameter through `on_unimplemented`.
- Wrappers such as tuples, `Option<P>`, and named groups must combine the constants correctly, and the default of false
  makes an omission silent. A missing trait implementation is a visible error at the call site.

**Why it was not selected:** The trait gives the clearest error at the `add_component` call and makes opting in
explicit. The runtime check that the constant would enable is covered for built-in parameters by the next section.

#### Runtime only eligibility check

Each parameter that is not safe to register late rejects registration in `init_state` when the component's metadata
records a producer.

Pros:

- No new trait, and it works for type-erased registration paths.

Cons:

- A mistake is found during boot instead of during the build.
- Every parameter author must remember to implement the check.

**Why it was not selected as the only mechanism:** It is kept as a backstop for `ConfigMut<T>`, which is the only
built-in parameter that is not a `DynamicParam`, and for type-erased paths.

#### Keep `&Storage` and `&mut Storage` as parameters

It has long been a concern that `Storage` (even today) could be used to access values outside the dependency tracking
system (explicit parameters), bypassing the guarantees provided by the other parameter types.

For example, using `Storage::get_config` to get a configuration instead of declaring a `Config<T>` parameter.

Storage references could be left as allowed. They could either stay as `Param` or with `&Storage` as a `DynamicParam`.
In the first case a dynamically registered component could not use them. In the second, a read-only view would be
allowed in dynamically registered components.

Pros:

- Keeps an escape hatch for code that resolves values it cannot name in its signature.
- Avoids migrating the components that use `Storage` today.
- A read-only `&Storage` is a much smaller risk than `&mut Storage`.

Cons:

- Both bypass the dependency expression, so the dispatcher cannot gate on what the component needs and diagnostics
  cannot report it.
- A component can read a configuration value before it is locked, mutate one after it is locked, or lock every
  configuration value, which undermines the gating that the other parameters preserve.
- `&mut Storage` is particularly risky because it allows mutation of values that other components may not expect to
  change based on access through explicitly typed parameters.

**Why it was not selected:** Removing them forces every access through a parameter that states what it uses.

### Ownership and shared state

#### Independent copies of `self`

Each dispatch point receives its own copy of the component, which requires `Clone`. This was the approach in the first
draft of this RFC.

Pros:

- Prevents aliased references to a single struct, and each dispatch point can run with any receiver (e.g., `&self`,
  `&mut self`, or `self`).
- Fits the current `StructComponent`, which owns an `Option<Self>` and consumes it for a `self` receiver.
- `Copy` would keep copies cheap. Data that must be shared can go through `Config` and `ConfigMut`.

Cons:

- A change such as `self.setting = value` in one dispatch point is not visible to the others, which is an easy mistake
  with several dispatch points.
- Several diverging copies of the component can cause logic bugs when data is moved into statics, callbacks, or later
  stored state.
- `Clone` or `Copy` excludes types that own resources that cannot be duplicated.
- The original motivation, components that also publish themselves as a service with `commands.add_service(self)`, no
  longer applies once the dispatch points share one instance.

**Why it was not selected:** Sharing one instance matches what authors expect from a single type and removes the
pitfall. A consuming receiver also cannot work for a second dispatch point because the first one takes the value.

#### Shared `&mut self`

Dispatch points share one instance and receive `&mut self`.

Pros:

- Direct mutation without interior mutability.

Cons:

- Independently dispatched parts may be eligible at the same time, so exclusive access either forces serialization or
  needs runtime checks that panic on conflict.
- Encourages ordering assumptions, such as one dispatch point expecting a field set by another, that the dispatcher does
  not guarantee.
- Works against parallel dispatch, which `Component` and `MetaData` are designed to allow for potential future adoption.

**Why it was not selected:** Shared `&self` with explicit interior mutability makes the shared state visible in the type
and avoids exclusive access.

#### Private configuration or services between dispatch points

Dispatch points do not share fields. Data that must pass between them goes through private `Config<T>` and
`ConfigMut<T>` types or through a service.

Pros:

- The dependency is explicit and gates dispatch, so ordering is visible in the parameter list.
- No shared mutable fields.

Cons:

- Configuration is finalized by locking, so it does not suit state that changes after startup.
- Adds types for what can be a simple field.

**Why it was not selected as a replacement:** The guidance is kept. Readiness between dispatch points should be
expressed through parameters, such as a service produced by one dispatch point and consumed by another, and shared
fields only hold state that does not decide whether another dispatch point can run. This provides practical separation
between shared state and dispatch dependencies that a component author can leverage.

#### Uniform `&self` for every component

Every dispatch point in the model, including those in components with one dispatch point, takes `&self`.

Pros:

- One rule, no receiver dependent behavior, and a simpler macro.
- Adding a second dispatch point later is not a breaking change.

Cons:

- Forces existing components that mutate fields to migrate, including those that call `commands.add_service(self)` such
  as `MmCommunicator`, `SwMmiManager`, and `PcdProvider`.
- Does not have benefit for a component that does not use composition.

**Why it was not selected:** A component with one dispatch point (a "simple component") can continue to use `self`,
`mut self`, `&self`, and `&mut self`. Only a component with several dispatch points requires `&self`.

### HOB handling for dynamically registered components

#### Exclude `Hob<T>` from dynamic registration

`Hob<T>` remains a `Param` but is not a `DynamicParam`.

Pros:

- No change to HOB parsing.

Cons:

- A dynamically registered component cannot depend on a HOB, which is not a limitation of the HOB data itself. The data
  was present at boot and only the typed parsing is missing.
- A registering component that reads the HOB can pass owned values to the constituent, but that adds boilerplate and
  couples the two.

**Why it was not selected:** The restriction is avoidable. Late parsing removes it and makes dynamic components capable
of requesting HOBs without relying on prior registration of parsers.

#### Require the parser to be registered before dispatch

A dynamic component can request `Hob<T>` only if a component registered before dispatch also requested `T`.

Pros:

- Small change, and parsers stay known at startup.

Cons:

- A hidden dependency on another component. When it is absent, the dynamic component does not dispatch and nothing
  points at the cause. This can create intricate coupling between components that is difficult to manage and reason
  about.

**Why it was not selected:** The failure is silent and depends on unrelated components.

#### Parse the HOB list again for each registration

Cons:

- Repeated consumers append duplicate values, and a malformed HOB logs an error for each parse.

**Why it was not selected:** The selected design parses each type once and caches the result as HOBs are read-only in
the DXE phase.

## Rust Code Design

Component composition now has two mechanisms. Static composition lets one type declare several dispatch points, each of
which is a constituent that is dispatched independently and shares one instance of the type. Dynamic composition lets a
dispatch point register further components while it runs, and each registered component is a constituent. A component
that uses either mechanism is a composite component. Static composition covers the simpler case where the constituents
do not vary. See [Terminology](#terminology) for the definitions used in this section. The names used in the examples
are illustrative.

Dynamic composition relies on two supporting changes, a parameter marker that describes what a dynamically registered
component may request and late parsing of HOBs. An optional, independent improvement for grouping dispatch point
parameters is described last and does not depend on either mechanism.

### Dispatch points and the component macro

`#[component]` remains on the `impl` block. Each dispatchable method inside it has `#[dispatch_point]`. The attribute on
the method performs the compile time validation that is done for `entry_point` today, with the same rules and with
errors reported on the method that has the problem.

- The first parameter must be `self`, `mut self`, `&self`, or `&mut self`, subject to the receiver rules in
  [Shared instance and receivers](#shared-instance-and-receivers).
- The remaining parameters must implement `Param`, and there is no duplicate or conflicting access, such as `Config<T>`
  with `ConfigMut<T>` for the same `T`, or more than one `Commands`. `&Storage` and `&mut Storage` are not parameter
  types and are rejected per this RFC.
- Each dispatch point has its own `MetaData`, so these checks apply to one method at a time. One dispatch point can use
  `ConfigMut<T>` while another in the same type uses `Config<T>`, and the second runs after the value is locked.

`#[component]` collects the marked methods and generates the `IntoComponent` implementation with one `Component` per
dispatch point. It reports an error when a block has no dispatch point, or when `#[dispatch_point]` is used outside a
`#[component]` block.

```rust
pub struct MyComponent;

#[component]
impl MyComponent {
    #[dispatch_point]
    fn publish(&self, config: Config<MyConfig>, mut commands: Commands) -> Result<()> {
        // ...
        Ok(())
    }

    #[dispatch_point]
    fn consume(&self, service: Service<dyn MyService>) -> Result<()> {
        // ...
        Ok(())
    }
}
```

A component with several dispatch points reports each in diagnostics as `TypeName::method_name`, for example
`MmCommunicationSupport::communicator`. A component with a single dispatch point keeps the type name, so existing log
output does not change. This makes `MetaData::name()` unique per dispatch point.

### Shared instance and receivers

Today, a component's value is stored in an `Option<Self>` inside its `StructComponent`. A `self` receiver takes the
value out, and `&self` or `&mut self` borrows it. That works because each component has exactly one dispatch point. With
several dispatch points, a consuming receiver would panic the second time, and a per-dispatch-point copy would make
`self.field = value` in one dispatch point invisible to the others.

The rule that follows is based on the number of dispatch points in the `#[component]` block.

| Dispatch points | Receivers allowed                                 | Instance                                    |
| --------------- | ------------------------------------------------- | ------------------------------------------- |
| One             | `self`, `mut self`, `&self`, `&mut self` as today | Owned by the one `StructComponent` as today |
| Two or more     | `&self` only                                      | One instance shared by all dispatch points  |

For a component with several dispatch points, `into_component` moves `Self` into a shared handle, and each generated
`Component` holds a clone of the handle instead of a copy of `Self`. The handle can be an `Rc` internally because the
dispatcher is serial (right now) and `Component` does not require `Send`. It should be a named type so that a later
switch to `Arc` for parallel dispatch is not a breaking change. The instance is dropped when the last constituent that
holds it is dropped, which is when it has been dispatched or rejected. The component does not need to be leaked.

Because every dispatch point receives `&self`, state that changes needs interior mutability. Some general guidance for
that is below:

- Use `Cell` for small `Copy` flags and counters, `RefCell` for state that only dispatch points touch, and a `TplMutex`
  for state that a notification callback or another TPL can access (see
  [Synchronization](../../dxe_core/synchronization.md)).
  - A `RefCell` panics if two borrows overlap. Keep borrows short and do not hold one across a call that can re-enter
    the component.
- Existing guidance on keeping state for later use still applies and is available in
  [Storing State for Later Use](../../component/storing_state.md).

A few consequences are worth stating directly.

- Shared access does not create an order. Dispatch points run independently, and the order they are listed in does not
  influence execution order. If one dispatch point depends on the work of another, the dependency belongs in its
  parameter list, for example a service that the first one produces. A pattern with optional fields that each dispatch
  point fills in, and a method that is only valid after both ran, is the coupling that this guidance discourages.
- A dispatch point cannot move the shared instance into a service. Components that publish themselves with
  `commands.add_service(self)` should keep a single dispatch point, or construct a separate service value inside the
  dispatch point from the fields it needs.
- A component keeps its shared instance alive until every dispatch point has run or has been rejected.

The dispatcher already treats each dispatch point as an independent, individually gated unit, and `&self` is what that
independence implies for a type they all belong to. It also leaves room for parallel scheduling because a dispatch point
never has exclusive access. The alternatives that copy or share `&mut self` are in
[Ownership and shared state](#ownership-and-shared-state).

### IntoComponent changes

To let one composite component produce several dispatchable `Component` values, one for each dispatch point,
`IntoComponent::into_component` returns a collection instead of a single `Box<dyn Component>`.

```rust
pub trait IntoComponent<Input> {
    fn into_component(self) -> Vec<Box<dyn Component>>;
}
```

The `#[component]` macro already generates this implementation for each component. Nothing significant changes for
simple components, since a block with a single dispatch point generates a one element `Vec`. A block with several
dispatch points generates one element per method. `Add<Component>::component` and `Commands::add_component` (described
below) both iterate the returned collection, so a registration call takes the same path regardless of whether the
component is simple or composite.

### Static composition

Static composition applies when a composite component always has the same constituents and those are declared as static
dispatch points.

#### patina_mm static composition example

The split in `patina_mm` between `SwMmiManager` and `MmCommunicator` is used here to illustrate this mechanism. Each
dispatch point builds and publishes its own service value, which replaces the pattern of publishing `self`.

```rust
pub struct MmCommunicationSupport;

#[component]
impl MmCommunicationSupport {
    #[dispatch_point]
    fn sw_mmi_trigger(
        &self,
        config: Config<MmCommunicationConfiguration>,
        platform_mm_control: Option<Service<dyn PlatformMmControl>>,
        mut commands: Commands,
    ) -> Result<()> {
        // Same behavior as SwMmiManager::entry_point today, but publishes a separate SwMmiTrigger service value.
    }

    #[dispatch_point]
    fn communicator(
        &self,
        config: Config<MmCommunicationConfiguration>,
        sw_mmi_trigger: Service<dyn SwMmiTrigger>,
        protocols: Service<dyn ProtocolServices>,
        mut commands: Commands,
    ) -> Result<()> {
        // Same behavior as MmCommunicator::entry_point today, but publishes a separate MmCommunication service value.
    }
}
```

The `communicator` dispatch point depends on the service that `sw_mmi_trigger` produces, so it runs after it. Since the
fields are not shared, the type does not need `Clone` or interior mutability.

An integrator registers the one composite component.

```rust
// Today
add.component(SwMmiManager::new());
add.component(MmCommunicator::new());

// With static composition
add.component(MmCommunicationSupport);
```

The constituents of a static composite component are dispatch points and do not have separate Rust types, so an
integrator cannot register one of them without the other. If a platform needs to supply its own implementation of the
`SwMmiTrigger` service and keep the rest, a static composite component is not the right design choice. The crate would
need to keep the communicator as a separate public simple component, or make it a public constituent of a dynamic
composite component. The `MmCommunicationConfiguration` already allows the platform to customize the trigger details,
which is why a static composite component is a reasonable default for this example as that is expected to be sufficient
for `SwMmiTrigger` customization without the need for an entirely separate implementation.

### Parameter eligibility: Param and DynamicParam

`Param` retains its meaning. It describes how a value is retrieved from `Storage` and what the parameter reads or
writes. A new marker trait called `DynamicParam` is introduced that indicates a parameter can also be requested by a
component that is registered while dispatch is running.

```rust
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be requested by a component that is registered during dispatch",
    note = "Only parameters that implement `DynamicParam` can be used by components added with `Commands::add_component`."
)]
pub trait DynamicParam: Param {}
```

A single type can implement both traits. For example, `Config<T>` is a `Param` and a `DynamicParam`, and `ConfigMut<T>`
only implements `Param`. A component registered through `ComponentInfo::components` can use any `Param`, as it does
today. Only registration through `Commands::add_component` requires `DynamicParam` (use as a dynamic constituent).

#### Why a separate trait is used

- The distinction is about when `init_state` may run, which is a property of the parameter type and not of any
  particular component. `init_state` is where a parameter changes `Storage`, such as `ConfigMut<T>` unlocking a value or
  `Hob<T>` registering a parser. Those effects assume registration before dispatch. A marker on the type records that
  assumption in one place.
- It composes the way `Param` already does. `Option<P>` and tuples delegate `init_state` to their contents, so they are
  `DynamicParam` when every contained parameter is. The same applies to the named groups proposed below.
- It uses the compiler for what is known at compile time, in the same spirit as the compile time conflict checks that
  `#[component]` performs, and it does not add to dispatcher logic.
- It is separate from availability. `validate` still decides at runtime whether a parameter can be resolved right now.
  `DynamicParam` only says it is meaningful to ask after dispatch has begun.
- It does not change existing components. Types that do not implement it behave as they do today.

#### Eligibility of each existing parameter

| Parameter                 | Param | DynamicParam          | Reason                                                                                                                                                                                   |
| ------------------------- | ----- | --------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Config<T>`               | Yes   | Yes                   | `init_state` adds a locked default only when absent and records a read. `validate` waits for the lock. Late registration does not change what other components observe.                  |
| `ConfigMut<T>`            | Yes   | No                    | `init_state` calls `unlock_config`. Registering late could reopen a value that `Config<T>` consumers already read, or the component would never run because the value is already locked. |
| `Service<T>`              | Yes   | Yes                   | `init_state` only registers an index. A provider that already ran is visible immediately and otherwise the component waits as usual.                                                     |
| `Protocol<P>`             | Yes   | Yes                   | Delegates to `Service<dyn ProtocolServices>` and checks that the protocol is present at validate time. No change to `Storage`.                                                           |
| `Hob<T>`                  | Yes   | Yes                   | Supported by late parsing. `init_state` registers the parser and parses the retained HOBs for `T` if the initial pass has already run.                                                   |
| `Commands`                | Yes   | Yes                   | Only queues deferred changes and records the producer. Registering further components is bounded by the same rule on the new component.                                                  |
| `StandardRuntimeServices` | Yes   | Yes                   | Reads a value that is set before dispatch. No registration side effect.                                                                                                                  |
| `Handle`                  | Yes   | Yes                   | Reads the core image handle that is set before dispatch. No registration side effect.                                                                                                    |
| `Option<P>`               | Yes   | When `P` is           | `init_state` delegates to `P`, so it inherits every effect of `P`. `Option<ConfigMut<T>>` still unlocks the value and stays excluded.                                                    |
| Tuple `(P1, P2, ...)`     | Yes   | When every element is | `init_state` runs each element. Eligibility is the conjunction, for every implemented arity.                                                                                             |
| Named group (see below)   | Yes   | When every field is   | Same rule as a tuple, keyed by field name.                                                                                                                                               |
| Custom parameters         | Yes   | Only by opting in     | Authors implement `DynamicParam` after confirming that late registration cannot affect other components.                                                                                 |

`&Storage` and `&mut Storage` are not in the table because they are no longer parameters. See
[Storage is not a parameter](#storage-is-no-longer-a-parameter).

In short, `ConfigMut<T>` is the only built-in parameter that is `Param` only. The other built-in parameters implement
both traits, and wrappers inherit from what they contain. New parameters must choose to opt in explicitly by
implementing `DynamicParam`.

#### Storage is no longer a parameter

`&Storage` and `&mut Storage` are removed as parameter types. Therefore, they are not `Param` or `DynamicParam`. The
`Storage` type itself remains the internal store that the core, the dispatcher, and `Param::init_state` use.

These are the reasons why `&Storage` and `&mut Storage` are no longer considered parameters:

- They bypass the dependency expression. A dispatch point that takes `Storage` can read or write any configuration
  value, service, or HOB without declaring it, so the dispatcher cannot gate on it and diagnostics cannot say what the
  component needed.
- They bypass the configuration and HOB gating that the other parameters preserve. Through `Storage` a component can
  read a configuration value before it is locked, which `Config<T>` waits for, or mutate one after it is locked with
  `get_config_mut`, which `ConfigMut<T>` does not allow. It can lock every configuration value at once, and it can read
  HOBs without registering a parser, so late parsing never runs for them. These calls also take effect immediately,
  where `Commands` defers changes so they do not conflict with the dispatch point's own parameters.
- Removing them forces every access to go through an explicit parameter that declares what it uses which is consistent
  with the goals of dependency injection.

Existing uses move to explicit parameters.

| Access through `Storage`                          | Explicit replacement                            |
| ------------------------------------------------- | ----------------------------------------------- |
| `storage.add_service(s)`, `storage.add_config(c)` | `Commands::add_service`, `Commands::add_config` |
| `storage.get_service::<S>()`                      | A `Service<S>` parameter                        |
| `storage.get_config::<C>()`                       | A `Config<C>` parameter                         |
| `storage.get_config_mut::<C>()`                   | A `ConfigMut<C>` parameter                      |
| `storage.get_hob::<H>()`                          | A `Hob<H>` parameter                            |

Note: A component that adds a service and then needs it in the same dispatch point should hold the value it built
instead of looking it up, because `Commands` applies after the dispatch point returns.

#### Enforcement

`Commands::add_component` only accepts a component that implements `IntoDynamicComponent`. The `#[component]` macro
generates that implementation with a bound on each dispatch point, requiring that the dispatch point's `Param` type
implements `DynamicParam`. A component with even one dispatch point that requests a non-dynamic parameter does not
implement the trait. The result is a compile time error at the `add_component` call that names the unsupported parameter
through the `on_unimplemented` message above.

```rust
pub trait IntoDynamicComponent<Input>: IntoComponent<Input> {}
```

Because the bound is on each dispatch point, a dynamically registered component that has several dispatch points must
have every one of them eligible. A component that is added by the binary integrator with `add.component(...)` is not
affected.

The compile time check needs the concrete type. A registry of type-erased components cannot use it, and a custom `Param`
can skip it. As a backstop, `ConfigMut<T>`, the only built-in parameter that is not `DynamicParam`, rejects registration
at runtime when the component's `MetaData` records a producer, which is set before `initialize` runs. This matches how
conflicting parameters are caught at registration today when the macro cannot see them. Code that builds a registry of
type-erased components, such as `patina_test`, applies the bound where each entry is created so that its parameters are
checked there.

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
    /// registered through `ComponentInfo::components`. Every parameter of the component must be a `DynamicParam`.
    pub fn add_component<I: 'static>(&mut self, component: impl IntoDynamicComponent<I> + 'static) {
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

`Commands` already receives `&mut MetaData` during `Param::init_state`, so it can capture the name of the dispatch point
it belongs to once at registration. The name is stored in the parameter state and copied into a new `producer` field
each time `get_param` creates the `Commands` value.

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

#### Late HOB parsing

A `Hob<T>` parameter works today because `Hob<T>::init_state` registers the parser for `T` before the core parses the
HOB list once. A component registered during dispatch registers its parser after that pass, so the `T` entry would stay
empty even though the HOB exists. The HOB data is not missing. Only the typed parsing is.

The fix keeps the HOB handling inside `Storage` and the `Hob<T>` parameter, and does not change the dispatcher.

- When the core parses the HOB list, `Storage` also retains each guided HOB's GUID and payload. The payloads belong to
  the core's `HobList<'static>`, so they stay valid for the life of the dispatcher.
- `Storage` records the `TypeId` of each type that has been parsed.
- `Hob<T>::init_state` registers the parser as it does today. If the initial pass has already run and `T` has not been
  parsed, it parses the retained payloads whose GUID matches `T::HOB_GUID` immediately. This is possible because
  `init_state` has `&mut Storage`.
- Parsing is once per type and not once per GUID, since one GUID can have several parsers. Later components that request
  the same `T` find it recorded and do nothing. Several HOBs with the same GUID still produce several values.
- A HOB that is absent or fails to parse is recorded as attempted too. A parse failure is logged once with the same
  message as today, and a component that requires the HOB is not dispatched while one that uses `Option<Hob<T>>` runs
  with `None`.
- The existing warning for a guided HOB with no registered parser still reflects the state during the initial pass. A
  later dynamic registration can consume it.

Late parsing also works for components registered before dispatch. Those are handled by the initial pass as before.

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

`Component::run` calls `storage.apply_deferred()` before it runs a component's dispatch point. That call is what turns a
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
        // Component::initialize, which registers the component's Param access requirements in a clean MetaData
        // (and parses any late HOBs), and places it in self.components or self.rejected depending on whether
        // initialization succeeds.
        self.insert_component(self.components.len(), component);
    }

    existing_dispatched || staged_any
}
```

The following steps describe a pass in which a dynamic composite component `A` registers a constituent `B`. To keep the
steps simple, `A`, `B`, and the other components mentioned each have one dispatch point, so the dispatcher holds one
`Component` value for each.

1. The `retain_mut` loop evaluates `A`. `A.run(&mut self.storage)` first applies any deferred commands left over from
   earlier components in the same pass, then runs `A`'s dispatch point, which calls `commands.add_component(B)`. This
   only queues a closure, so nothing is staged yet.
2. If another component `C` runs later in the same pass, `C.run` applies deferred commands at its start, which is when
   `B` is pushed into `Storage::staged_components`. If `A` was the last component evaluated in the pass, this does not
   happen automatically, which is why `dispatch` calls `storage.apply_deferred()` immediately after the loop.
3. `dispatch` drains `staged_components` and calls `insert_component` for `B`, as if `B` had been passed to
   `ComponentInfo::components` before dispatch began. `B.initialize(&mut self.storage)` runs and registers the `Param`
   access requirements of `B`. Every parameter of `B` is a `DynamicParam`, so none of them assume registration before
   dispatch. `B` is then placed in `self.components` or `self.rejected`.
4. `dispatch` reports that something changed if an existing component was dispatched in step 1 or at least one component
   was staged in step 3. The outer loop (see "Technology Background") continues while something changed, so `B` is
   guaranteed at least one more pass before the dispatcher can stop.
5. From this point the dispatcher handles `B` like any component that was known from the start. It is validated and
   retried across passes, and it is eventually dispatched or reported by `display_not_dispatched`.
   `B.metadata().produced_by()` returns the name of `A`, so diagnostics can report that `B`, registered by `A`, was
   never dispatched instead of just stating that `B` was never dispatched.
6. If the dispatch point of `B` calls `commands.add_component` in turn, the same steps repeat for the component it
   registers. The proposal currently does not impose a recursion limit. Though, that could be added if necessary.
7. The existing two phase transition is not impacted. It locks configuration once a full pass makes no progress and then
   runs the loop again, and that decision is driven entirely by whether anything changed in the last full pass, which
   already accounts for newly staged components through step 4. A dynamically registered component that uses `Config<T>`
   waits for the lock or runs immediately if the value is already locked. A composite component that needs
   `ConfigMut<T>` to decide what to register does not run, and therefore does not register anything, until that
   requirement is satisfied under the existing `Config` and `ConfigMut` rules. The constituents it registers cannot use
   `ConfigMut<T>` because it is not a `DynamicParam`.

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
    #[dispatch_point]
    fn register(self, mut commands: Commands) -> Result<()> {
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

Here `SmbiosSupport` is a dynamic composite component. Its dispatch point is dispatched and registers `SmbiosProvider`
and, when configured, `SmbiosProtocolPublisher`, which are its constituents. The decision input in this example is a
field set by the integrator. It could instead be a `Config<T>` or other injected dependency of the composite component.
Both constituents take only `Service<T>` and `Commands` parameters, which are `DynamicParam`, so the calls compile.
`SmbiosSupport` has one dispatch point, so it can keep the `self` receiver.

#### Collection driven example

A dispatch point can select constituents from a collection. This sketch follows the `patina_test` case, where each
selected test becomes its own component and declares its own dependencies. It is illustrative, since the test registry
stores type-erased entries.

```rust
#[component]
impl TestSelector {
    #[dispatch_point]
    fn select(self, filter: Config<TestFilter>, mut commands: Commands) -> Result<()> {
        for case in test_cases().filter(|case| filter.matches(case)) {
            commands.add_component(case);
        }
        Ok(())
    }
}
```

Each test case declares its own parameters, such as `fn my_test(_: P1, _: P2) -> Result`. The macro that creates a
registry entry, such as `#[patina_test]`, applies the `DynamicParam` bound to those parameters so that a test that
requests `ConfigMut<T>` fails when the test is written. The sketch does not make the check automatic for registries in
general (see the unresolved question on type-erased registries).

### Using static and dynamic composition together

The two mechanisms are not mutually exclusive. A type with several `#[dispatch_point]` methods is a static composite
component, and one of those dispatch points can also call `commands.add_component`, which makes the type a dynamic
composite component as well. That dispatch point is then a constituent of the static composition and the registering
dispatch point of the dynamic composition. A component that is registered dynamically can itself declare several
dispatch points.

The mechanisms differ in ways that matter when choosing between them.

- The constituents of a static composite component are known when the component is registered, so they appear in
  diagnostics even if none of them can be dispatched. Those of a dynamic composite component are registered when its
  dispatch point runs, so diagnostics report only the composite component if that dispatch point is not dispatched.
- A dynamic composite component can decide which constituents to register. Its constituents are also components, so the
  crate can make their types public and let a platform register them directly, if desired.
- Static composition shares one instance, which is convenient but allows coupling through shared fields. Dynamic
  composition separates constituents into their own types with their own state.

Static composition is all or nothing because its constituents are dispatch points that are included in the single
registration of the static composite component by the integrator. That does not mean each dispatch point will run, but
each dispatch point will be evaluated to run. Dynamic composition is useful when the composition depends on runtime
conditions or when the constituents are collected, such as per test components. Prefer static composition when the set
of constituents is fixed. Also, simple components that have a single dispatch point and do not require dynamic
registration are a straightforward way to provide a basic component.

### Documenting composite components

An integrator registers a composite component without needing to know how it is built. However, the integrator does need
to know what it is made of and whether any constituent is supported for direct registration. A crate that provides a
composite component communicates this in at least the following three places.

1. The crate and module documentation names the composite component as the registration point. The documentation of the
   composite component lists each constituent with its purpose and dependencies. For a dynamic composite component, it
   also states whether registering each constituent directly is supported and when to do so.
2. Visibility in Rust matches the documentation. A constituent registered by a dynamic composite component is not `pub`
   when it is an implementation detail, and it is `pub` when direct registration is supported. Note that a constituent
   declared by static composition cannot be registered directly because it is a dispatch point and not a component.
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

### Migration and compatibility

- Platform code does not change. Every component, simple or composite, is registered with `add.component(...)`.
- A component with one `entry_point` method becomes a component with one `#[dispatch_point]` method. The `entry_point`
  convention is removed, so every existing component adds the attribute to its method. The method name, receiver, and
  parameters do not need to change, and `#[component]` reports any block that has no dispatch point.
- Components that take `&Storage` or `&mut Storage` must move to explicit parameters (see
  [Storage is not a parameter](#storage-is-no-longer-a-parameter)).
- A component that becomes a static composite component must use `&self` for every dispatch point, which means mutable
  fields move to interior mutability and a component that publishes itself with `commands.add_service(self)` builds a
  separate service value instead.
- Code that implements `IntoComponent` by hand must return a `Vec`. The macro generates the implementation for normal
  components. `Component` gains `metadata_mut` and `MetaData` gains `produced_by`.
- Components that are registered with `Commands::add_component` must use only `DynamicParam` parameters. `ConfigMut<T>`
  cannot be used in them.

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
#[dispatch_point]
fn publish(
    self,
    performance: Service<dyn PerformanceManager>,
    runtime_services: StandardRuntimeServices,
    services: FbptServices,
) -> Result<()> {
    // Use services.events, services.config_table, services.memory, and services.protocols by name.
}
```

A group that contains `Config<T>` or `Hob<T>` takes a lifetime parameter in the same way those types do. Each field
keeps its name, so the dispatch point body does not have to unpack a tuple by position, and a group can nest other
groups without hitting the parameter count limit of the tuple `Param` implementations. A dispatcher change is not
expected to be necessary. Conflicts between grouped parameters, such as two groups that both request `ConfigMut<T>` for
the same `T`, will be caught by the `Access` check in `Param::init_state`. That check already covers tuples, since the
compile time checks in the `#[component]` macro only recognize parameter types written literally in the dispatch point
signature.

The derive also implements `DynamicParam` for the group when every field is a `DynamicParam`, in the same way a tuple
does. A group that contains a `ConfigMut<T>` field is a `Param` only.

## Guide-Level Explanation

Most components remain simple components and need no change. A simple component has one dispatch point, declares the
dependencies that dispatch point needs, and is dispatched when they are available.

Component composition adds a second kind of component. A composite component presents a set of functionality as a single
component and relies on constituents to do the work. An author chooses between two mechanisms depending on when the
composition is decided.

If the constituents are always the same, the component can declare several `#[dispatch_point]` methods in one `impl`
block instead of the author writing several separate types. This is a static composite component. Each method is a
constituent that is dispatched independently and declares only the dependencies it needs. An integrator registers the
one type and gets all of the functionality. Because the constituents are dispatch points and not separate types, an
integrator cannot register only part of the functionality through them.

The dispatch points of a static composite component all share one instance of the type and receive it as `&self`. Think
of the type as a place for state that all of its parts legitimately share and use `Cell`, `RefCell`, or a `TplMutex`
when that state changes. If one part needs something another part produces, express that as a dependency in the
parameter list, such as a service, and not as an assumption about which part runs first.

If whether a constituent should exist depends on a runtime condition, such as a configuration value, the component can
instead register it from its dispatch point with `commands.add_component(...)`. This is a dynamic composite component.
The constituent is an ordinary component, and the crate decides whether to make its type public. Its parameter list
still decides when it runs, so a decision made by the composite component and the availability of dependencies work
together. A component registered this way can only request parameters marked `DynamicParam`. That is most of what
components use, including `Config<T>`, `Service<T>`, `Protocol<P>`, and `Hob<T>`. `ConfigMut<T>` is not allowed, and the
compiler reports the parameter at the `add_component` call. Direct `Storage` access is not available to any component.

For an integrator, registration looks the same as it does today. Any component, simple or composite, is added with
`add.component(SomeComponent)` inside `ComponentInfo::components`. How a crate divides its functionality can change
without any change to platform code, including turning a simple component into a composite component. The documentation
of a composite component says which constituents, if any, can be registered directly (see "Documenting composite
components"). The dispatch point parameter list is still the only dependency expression, whether a dispatch point
belongs to a simple component, a composite component, or a component that a composite component registers.

The grouped dependency parameters proposal overlaps with component composition in the problems it addresses, but it is a
separate, smaller change that can be adopted independently.
