# UEFI Section Extractor

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

This crate implements `patina_ffs::section::SectionExtractor` for UEFI firmware sections.

## Features

Enable only the extractors your platform needs to limit build time and binary size.
All three features are disabled by default.

- `brotli`: `BrotliSectionExtractor` decompresses Brotli GUID-defined sections.
- `crc32`: `Crc32SectionExtractor` validates CRC32 GUID-defined sections and returns the payload.
- `lzma`: `LzmaSectionExtractor` decompresses LZMA GUID-defined sections.
