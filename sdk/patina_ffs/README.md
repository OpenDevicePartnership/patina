# Patina Firmware File System (FFS) Crate

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

Rust support for the UEFI Platform Initialization (PI) Specification defined Firmware File System (FFS). Offers
zero-copy inspection helpers for firmware volumes, files, and sections together with serialization to spec-compliant
byte streams. It targets firmware environments that run without the Rust standard library.

## Key Capabilities

- Parse firmware volumes, firmware files, and sections directly from immutable byte slices using `VolumeRef`,
  `FileRef`, and `Section`.
- Compose new firmware content with builders (`Volume`, `File`, `Section`) that enforce header layout, checksum
  calculation, erase polarity, and inter-section padding.
- Provide trait-based extension points (`SectionExtractor`, `SectionComposer`) so platforms can plug in custom
  decompression or guided-section handling.
- Return consistent errors through `FirmwareFileSystemError`, which maps to Patina’s `EfiError` and `efi::Status`.

## Core Data Types

- `VolumeRef<'a>` – A view over a firmware volume that validates headers, block maps, and extended headers, and exposes
  iterators over contained files. It also supports creation from a physical address (`unsafe fn new_from_address`).
- `Volume` – A firmware volume builder that accepts a block map and a collection of files and emits byte streams.
- `FileRef<'a>` and `File` – Read and compose firmware files, including large-file headers, checksum enforcement, and
  section traversal.
- `Section` and `SectionHeader` – Represent leaf and encapsulation sections, track dirty state, and serialize with the
  correct header variant (standard or extended). `SectionIterator` walks a serialized section list with 4-byte
  alignment handling.
- `SectionExtractor` – Trait that defines interfaces to expand encapsulated sections (for example Brotli or UEFI
  Compress), with implementations available in the `patina_ffs_extractors` companion crate.
- `SectionComposer` – Trait for turning higher-level inputs into serialized section payloads before they are inserted
  into a `File`.

## Example: Scanning Firmware Volumes (FVs)

Pass a `SectionExtractor` such as `patina_ffs_extractors::BrotliSectionExtractor` to expand
encapsulated sections while scanning a volume.

```rust
use patina::pi::fw_fs::ffs;
use patina_ffs::{FirmwareFileSystemError, section::SectionExtractor, volume::VolumeRef};

fn count_pe32_sections(
    fv_bytes: &[u8],
    extractor: &dyn SectionExtractor,
) -> Result<usize, FirmwareFileSystemError> {
    let fv = VolumeRef::new(fv_bytes)?;
    let mut count = 0;
    for file in fv.files() {
        for section in file?.sections_with_extractor(extractor)? {
            if section.section_type_raw() == ffs::section::raw_type::PE32 {
                count += 1;
            }
        }
    }
    Ok(count)
}
```

## Example: Composing a Driver File

```rust
extern crate alloc;

use alloc::vec::Vec;
use patina::{BinaryGuid, pi::fw_fs::ffs};
use patina_ffs::file::File;
use patina_ffs::section::{Section, SectionHeader};

fn build_driver_file(name: BinaryGuid, pe_image: Vec<u8>) -> File {
    let mut file = File::new(name, ffs::file::raw::r#type::DRIVER);
    let section = Section::new_from_header_with_data(
        SectionHeader::Standard(ffs::section::raw_type::PE32, pe_image.len().try_into().unwrap()),
        pe_image,
    )
    .expect("section build");
    file.sections_mut().push(section);
    file.set_data_checksum(true);
    file
}
```
