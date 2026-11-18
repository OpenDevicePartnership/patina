# UEFI Section Extractor

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

A crate containing multiple UEFI section extractor implementations. It supports LZMA, Brotli, and CRC32 extraction.
These are all gated behind features as including them can greatly impact the binary size (primarily Brotli). In order
to use them in a platform, enable the given feature.
