# Performance

The performance subsystem records firmware boot performance measurements and publishes them for
consumption by the operating system through the ACPI Firmware Performance Data Table (FPDT). The
records themselves live in the Firmware Basic Boot Performance Table (FBPT), which the DXE Core
builds during boot and the
[`patina_performance`](https://github.com/OpenDevicePartnership/patina-components/tree/main/patina_performance)
crate's `FbptPublisher` component (hosted in
[`patina-components`](https://github.com/OpenDevicePartnership/patina-components)) publishes at End of DXE.

This document details how the performance system is implemented across its multiple crates, modules,
and implementations.

## Layers

- **SDK** - Shared types and the service contract. It defines the interfaces and common structures used by all layers.
- **DXE Core** - The measurement engine. `CorePerformance` implements `PerformanceManager` and owns all
  global state and will process new performance records. This is implemented in the core to ensure early
  availability of performance data.
- **Component** - The DXE integration and interoperability layer, split into four single-purpose components in the
  `patina_performance` crate:
  - `FbptPublisher` publishes the FBPT for the ACPI FPDT
  - `MeasurementProtocolPublisher` installs the `EdkiiPerformanceMeasurement` protocol for C drivers
  - `PropertyPublisher` installs the `PerformanceProperty` configuration table
  - `MmRecordCollector` optionally merges Management Mode (MM) performance records
    - Note that this component has a dependency on the `MmCommunication` service.
- **UEFI** - Traditional UEFI drivers, boot loaders, and protocols. These will consume the traditional UEFI
  or EDKII interfaces.

## Interfaces

`CorePerformance` is the single implementation of the `PerformanceManager` service. All other
external callers reach the implementation through one of three interfaces:

1. `PerformanceManager` service (used by components)
2. `EdkiiPerformanceMeasurement` protocol (used by drivers)
3. Published ACPI tables (read by applications & OS)

The core is responsible for exposing #1, while the `patina_performance` crate's components expose #2 and #3. The
class diagram below demonstrates this.

```mermaid
---
config:
  look: handDrawn
---
classDiagram
    class PerformanceManager {
        <<service trait>>
        +create_measurement()
        +publish_table()
        +etc()
    }
    class CorePerformance {
        -measurement_configuration
        -measurement_storage
        +core_only_measurements()
    }
    class FBPT {
        -measurement_list
        -published_table_pointer
        +add_record()
        +publish_table()
    }
    class RustComponent {
        <<component>>
    }
    class MeasurementProtocolPublisher {
        <<component>>
    }
    class PropertyPublisher {
        <<component>>
    }
    class FbptPublisher {
        <<component>>
    }
    class MmRecordCollector {
        <<component>>
    }
    class EdkiiPerformanceMeasurement {
        <<protocol>>
        +create_performance_measurement()
    }
    class PerformanceProperty {
        <<config table>>
    }
    class UefiDriver {
        <<UEFI driver>>
    }

    PerformanceManager <|.. CorePerformance : implements
    CorePerformance *-- FBPT : owns
    RustComponent ..> PerformanceManager : uses service
    MeasurementProtocolPublisher ..> PerformanceManager : uses service
    MeasurementProtocolPublisher ..> EdkiiPerformanceMeasurement : installs
    PropertyPublisher ..> PerformanceManager : uses service
    PropertyPublisher ..> PerformanceProperty : installs
    FbptPublisher ..> PerformanceManager : uses service
    MmRecordCollector ..> PerformanceManager : uses service
    EdkiiPerformanceMeasurement ..> PerformanceManager : forwards to
    UefiDriver ..> EdkiiPerformanceMeasurement : calls
```

## Configuration

Whether performance measurement is enabled is decided by the DXE Core. The Core resolves a `PerformanceConfig` and,
when enabled, registers the `PerformanceManager` service. When disabled the service is absent, so each of
`patina_performance`'s components has an unsatisfied service dependency and none of them dispatch.

```rust
pub struct PerformanceConfig {
    pub enabled: u8,               // ENABLED / DISABLED
    pub enabled_measurements: u32, // bitmask of `Measurement`
}
```

The configuration is resolved in priority order:

1. A `PerformanceConfig` guided HOB produced before the DXE Core runs.
2. Otherwise, the platform's `PlatformInfo::DEFAULT_PERFORMANCE_CONFIG`. If not overridden, this will
   default to disabled.

`enabled_measurements` is a bitmask of the `Measurement` values that gate the Core's boot
instrumentation: `StartImage`, `LoadImage`, `DriverBindingSupport`, `DriverBindingStart`, and
`DriverBindingStop`. Measurements requested through the service or the EDK II protocol are recorded
whenever performance is enabled.
