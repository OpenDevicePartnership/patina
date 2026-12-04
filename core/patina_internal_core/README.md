# Patina Internal Core

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

Internal library for shared core code.

**Internal Use Only.** The APIs in this crate are not stable or safe for use outside of their
intended scope within Patina.

## Modules

- `collections` - Data structure implementations.
- `depex` - Dependency expression (DEPEX) parsing and evaluation used by the core dispatcher.
