# RFC: `Firmware SBOM Discovery and ACPI Publication`

This RFC proposes a common mechanism for discovering Software Bill of Materials (SBOM) data from
multiple firmware sources and publishing them as an N-entry list in one ACPI SBOM table. Each table
entry contains one standalone SBOM; the individual SBOM payloads are not merged into a single SBOM
document. Pre-DXE firmware provides entries through GUIDed HOBs, while DXE producers expose entries
through an SBOM entry protocol. A component or driver collects entries from both sources and publishes
the ACPI table through the platform's ACPI implementation. A combined HOB consumer and table publisher
may add HOB-derived entries directly; a separate HOB consumer exposes them through the protocol.

Each entry consists of a metadata header followed by opaque raw SBOM bytes. During boot, firmware
validates only the header and the entry's byte boundaries; it does not decompress, parse, or
semantically validate the raw SBOM. The table publisher deduplicates entries based on their complete
serialized bytes, including the header and payload, and copies each unique entry unchanged into the
table. A primary requirement is compatibility
between Patina-based and EDK II-based firmware: every discovery method described by this RFC must
be possible in both implementations, and both implementations must produce the same serialized
entry format. Patina and EDK II may use different internal integration points to perform discovery.

## Change Log

- 2026-10-12: Initial RFC created.
- 2026-11-06: Define the HOB handoff and publish once at ReadyToBoot through
  `EFI_ACPI_TABLE_PROTOCOL`.
- 2026-11-10: Use the serialized entry directly as the protocol interface and retain
  image-discovered entries after image unload.
- 2026-11-23:
  - Remove the `EFI_` prefix from proposed SBOM table and protocol identifiers
    because they are not defined by the UEFI specification.
  - Define `Flags` as a reserved bitmask: producers write zero and consumers preserve it
    without interpretation or rejection based solely on nonzero flags.
  - Explain the `python-uswid` compatibility rationale for entry revision `0x04` and require
    that exact revision during validation.
  - Remove the undefined "oversized" entry category.
  - Clarify coordination with the Firmware Embedded SBOM Specification author and the
    relationship between its embedding guidance, the proposed entry layout, and tooling.
  - Show the owned `Option<Box<[u8]>>` field added to `PrivateImageData`.
  - Clarify the Patina-first plan: approve the RFC, merge and actively use the implementation,
    then pursue specification proposals based on that experience.
- 2026-11-30: Support uSWID-compatible revisions `0x01` through `0x04`, and propose revision `0x05`
  with a source GUID. Correct the field order and permit zero-filled header padding.

## Motivation

A platform may expose multiple standalone SBOMs originating from different layers of the firmware
build and boot process. The implementation proposed in this RFC collects and publishes those
standalone SBOMs together as an N-entry list in one ACPI SBOM table. It does not build a single SBOM
from the various SBOM sources. The discovery mechanisms are:

1. An SBOM entry embedded in a PE/COFF image's `.sbom` section.
2. SBOM entries passed through a GUIDed Hand-Off Block (HOB).

The RFC also defines a common publication interface through which platform code can expose SBOM
entries obtained by a platform-defined mechanism. The RFC does not prescribe how the platform
discovers those entries.

PE/COFF images are already parsed by a DXE Core. Discovering their SBOM data in the core avoids
reparsing the same data elsewhere and allows metadata to remain associated with the loaded image.
Both Patina and EDK II must be able to implement this discovery path without depending on a
Patina-specific component model or an EDK II-specific library interface.

GUIDed HOB discovery and the platform publication interface do not require DXE Core changes. A
component or driver that consumes GUIDed HOBs may also own ACPI table publication and contribute
HOB-derived entries directly. If those responsibilities are separated, the HOB consumer publishes
each HOB instance through the common interface.

After discovery, the structurally well-formed entries must be copied unchanged into an ACPI table
for an operating system consumer. Each entry remains a standalone SBOM within the table's N-entry
list. A common handoff between independent producers and the table aggregator is therefore
required. That handoff must:

- Work across Patina and EDK II implementations.
- Be available without introducing an early DXE Core dependency.
- Allow independent producers to contribute entries.
- Preserve each entry until it has been consumed.
- Treat SBOM metadata as optional so failures do not prevent otherwise valid firmware from loading.

## Technology Background

### Firmware SBOMs

An SBOM describes the software components contained in a deliverable. The
[Firmware Embedded SBOM Specification](https://github.com/open-source-firmware/sbom) distinguishes
between an SBOM for one component and the aggregate SBOM for a complete firmware image or platform.
It recommends embedding component metadata in the firmware artifact so the metadata remains paired
with the exact binary that it describes.

For PE/COFF components, the specification identifies `.sbom` as the section used for embedded SBOM
metadata. This RFC defines how already-encoded SBOM entries are discovered and transported at
runtime. It does not define how an SBOM payload is generated.

### UEFI Protocol Discovery

UEFI permits the same protocol GUID to be installed on many handles. A consumer can locate all
handles supporting that GUID and process each protocol interface. Only one instance of a protocol
GUID can be installed on a particular handle, but each handle can represent a different producer or
source object.

This model is usually used for device or service interfaces. The protocol proposed by this RFC
instead represents one complete serialized SBOM table entry per protocol instance. It has no
function table and creates no call-time dependency between a producer and the aggregator. Its
interface points directly to the serialized entry, whose header describes its complete byte length.

### ACPI Publication

Both Patina and EDK II aggregators publish the completed table through
`EFI_ACPI_TABLE_PROTOCOL.InstallAcpiTable`. The ACPI implementation allocates and owns a copy of the
table in `EfiACPIReclaimMemory`; the aggregator may release its temporary construction buffer after
installation.

## Goals

1. Ensure every SBOM discovery method can be implemented by both Patina and EDK II and produces the
   same serialized entry format.
2. Allow the Patina and EDK II DXE Cores to discover SBOM entries while loading PE/COFF images.
3. Allow a GUIDed HOB consumer either to contribute entries directly when it owns ACPI table
   publication or to use the common publication interface when those responsibilities are
   separated.
4. Publish all available, structurally well-formed SBOMs as independent entries in one ACPI SBOM
   table.
5. Ensure SBOM-specific failures never prevent an otherwise valid image from loading.
6. Keep the discovery path independent of payload format and compression.

## Requirements

1. Every discovery method defined by this RFC must be implementable in both Patina-based and EDK
   II-based firmware. The implementations may use different internal integration points, but must
   produce the same serialized `ACPI_SBOM_TABLE_ENTRY` format.
2. One protocol instance must represent exactly one complete serialized
   `ACPI_SBOM_TABLE_ENTRY`, consisting of the entry header followed by the opaque raw SBOM
   payload.
3. A producer must structurally validate the entry header, supported revision, header length,
   payload length, checked length arithmetic, and exact serialized entry boundary before installing
   the protocol.
4. Discovery and aggregation must not decompress, parse, or semantically validate the raw SBOM
   payload.
5. A producer must guarantee that the entry bytes exposed or referenced by the protocol remain
   readable for the complete entry length.
6. A producer must own the complete serialized entry for as long as the protocol remains installed.
7. Protocol data must be immutable after installation.
8. Missing, unreadable, malformed, or unsupported-revision SBOM entries must be
   reported and ignored without failing the image load that discovered them.
9. Allocation failures and SBOM protocol installation failures must also be reported and ignored
   without failing the image load.
10. The PE/COFF discovery path must install a structurally well-formed `.sbom` entry on the loaded
    image handle. After a successful load, the protocol and its backing entry storage must remain
    available even if the image is later unloaded.
11. Each SBOM GUIDed HOB must contain exactly one serialized entry, without an ACPI description
    header. Only the HOB's expected eight-byte alignment padding may follow the entry.
12. A component or driver that consumes GUIDed HOB instances may also act as the ACPI SBOM table
    collector and publisher. In that combined design, it must add every structurally well-formed
    HOB-derived entry directly to its collection and may skip installing SBOM entry protocols for
    those entries. If the HOB consumer and table publisher are separate, every structurally
    well-formed HOB instance must be exposed through its own SBOM entry protocol installed on a
    distinct handle.
13. Platform implementations using the common publication interface may use an existing source
    handle or create a dedicated handle.
14. The aggregator must locate all SBOM entry protocol instances that are available at its
    collection point and include any GUIDed HOB entries that it consumes directly. It must
    deduplicate entries based on their complete serialized bytes, including the header and payload.
15. The final ACPI SBOM table must be published in `EfiACPIReclaimMemory`. The published table must
    contain owned copies of every entry and must not borrow producer-owned protocol memory.
16. The ACPI table must represent an N-entry list of standalone SBOMs. The aggregator must not merge
    or otherwise combine the raw SBOM payloads into a single SBOM document.
17. ACPI SBOM table publication must be attempted once at ReadyToBoot, while allocation services
    remain available. Repeated signals must not trigger another attempt, even after a
    failure. When no entries are available, no table is installed.

## Specification and Code-First Plan

The proposed ACPI table and firmware discovery interfaces are not approved specification
definitions. The intended sequence is to obtain approval for this RFC in Patina, merge the
implementation, and put it into active use in Patina before taking the design to the relevant
specification working groups. Implementation and usage experience will inform those proposals.

The subsequent specification work is expected to cover the ACPI table contract and the applicable
UEFI/PI image-discovery, protocol, and HOB contracts. The `.sbom` embedding work includes the
coordination described under Prior Art. No specification-change request has been filed yet;
references and status will be recorded here once available.

This Patina-first sequence differs from the documented
[code-first process](../../code_first/code_first_process.md), which requires working-group approval
before merging a corresponding code-first implementation. Agreement on that sequencing difference
is therefore needed as part of this RFC's review; this RFC does not claim that an exception has
already been approved.

## Unresolved Questions

ACPI and UEFI/PI specification acceptance remain pending the work described above.

## Out of Scope

The following work is out of scope:

- Generating SPDX, CycloneDX, Concise Software Identification (CoSWID), or vendor-defined payloads.
- Validating payload semantics after decompression.
- Defining an operating system interface beyond the final ACPI table.
- Defining detached or network-retrieved SBOM delivery.
- Requiring every possible firmware component to carry embedded SBOM data.

## Prior Art (Existing PI C Implementation)

There is no existing PI architectural protocol that collects firmware SBOM entries.

The [Firmware Embedded SBOM Specification](https://github.com/open-source-firmware/sbom) provides
the closest prior art for embedding metadata. Its
[embedding guidance](https://github.com/open-source-firmware/sbom/blob/main/source/embedding.rst)
describes `.sbom` PE/COFF sections, but it does not define the DXE
producer-to-aggregator interface proposed here.

The entry layout is being developed directly with Richard Hughes, the author of the Firmware
Embedded SBOM Specification. Revisions `0x01` through `0x04` follow the
[uSWID header layouts](https://github.com/hughsie/python-uswid#uswid-header-versions) used by
`python-uswid`, except for omitting the magic and adjusting the header length. Revision `0x05` is
an extension proposed by this RFC, not an upstream uSWID revision.
The entry header carries format and compression information, allowing the DXE Core to validate
entry boundaries and the aggregator to copy entries without interpreting their payloads.

The published embedding guidance describes CoSWID metadata in `.sbom` sections and prohibits the
uSWID magic header in PE binaries; it does not explicitly describe this RFC's complete entry
envelope in that section. Coordination with the specification author continues to clarify the
guidance and interoperability of producer and extractor tooling. `python-uswid` PE tooling writes
raw CoSWID in `.sbom` sections, not this RFC's magicless envelope. Existing direct-CoSWID sections
must not be assumed to contain this RFC's entry header and need explicit conversion.

[RFC 0001](0001-guided-hob-to-hob-param.md) describes Patina's typed GUIDed HOB parsing model. A
component uses that model to parse the SBOM HOB format defined below. The component may also publish
the ACPI table and contribute the entries directly, or it may install one protocol instance on a
distinct handle for each structurally well-formed HOB entry.

EDK II's
[`EFI_ADAPTER_INFORMATION_PROTOCOL`](https://github.com/tianocore/edk2/blob/05b96e3ccf3fe6b899651d2e245b29a4f7a0e472/MdePkg/Include/Protocol/AdapterInformation.h)
is prior art for associating GUID-typed data with a handle. The EDK II network stack uses it to query
information supplied by network adapters and lower network layers. It is considered as an
alternative below rather than adopted as the SBOM discovery contract.

## Alternatives

### Central Callable SBOM Collector Protocol

A conventional design would have one producer install a protocol with an operation such as
`RegisterEntry()`. Every discovery mechanism would locate that protocol and submit entries to it.
The protocol producer would own the collection and eventually publish the ACPI table.

This design has useful properties:

- The collection has one explicit owner.
- Producers receive immediate registration errors.
- The collector can deduplicate entries and enforce limits as entries arrive.
- Protocol enumeration is unnecessary.

However, PE/COFF discovery occurs in the DXE Core. The collector protocol would need to be
available before the core performs the first relevant image load. A
normal DXE driver cannot satisfy that ordering for images the core loads before dispatching the
driver, including the collector driver itself.

Using a protocol from the DXE Core does not automatically make that protocol a PI architectural
protocol. Architectural protocols are the specific PI-defined protocols with dispatcher and core
semantics. Nevertheless, making this collector an external required dependency would create an
architectural-like bootstrap requirement without a PI-defined contract.

The ordering problem could be avoided by:

- Building and initializing the collector inside each DXE Core.
- Having each core buffer entries until an external collector appears.
- Deferring all image discovery to a later driver that reparses loaded images.

The first two options add a larger core-specific API and state machine than the per-entry protocol.
The third duplicates parsing and can miss transient sources. The callable collector is therefore
not the proposed design.

### Adapter Information Protocol

The UEFI Adapter Information Protocol exposes information blocks identified by GUID and provides
`GetInformation()`, `SetInformation()`, and `GetSupportedTypes()` operations. An SBOM information
type could be defined, and consumers could query that type from handles supporting the protocol.

This reuses a standard protocol but has several disadvantages:

- The protocol is defined for information about an adapter. Loaded images and GUIDed HOBs are not
  naturally adapters.
- Every producer would need to implement a callable function table, allocation behavior, supported
  type enumeration, and error handling for immutable data.
- A source handle may already have an Adapter Information Protocol produced by another driver. A
  second producer cannot install the same protocol GUID on that handle, so the implementations
  would need to coordinate and merge supported information types.
- The aggregator would still need to enumerate all Adapter Information Protocol handles and then
  query each handle for SBOM support.
- The generic interface obscures the simple lifetime rule that one protocol instance references
  one serialized ACPI entry.

The Adapter Information Protocol remains useful prior art, especially for GUID-typed information,
but it is not selected for SBOM discovery.

## Rust Code Design

### Proposed ACPI SBOM Table Format

This RFC defines an ACPI SBOM table containing a standard ACPI description header followed by zero
or more variable-length SBOM table entries:

```c
#pragma pack(1)

typedef struct {
  EFI_ACPI_DESCRIPTION_HEADER Header;
  // ACPI_SBOM_TABLE_ENTRY Entries[];
} ACPI_SBOM_TABLE;

typedef struct {
  UINT8   Revision;
  UINT16  HeaderLength;
  UINT32  PayloadLength;
} ACPI_SBOM_TABLE_ENTRY_V1_HEADER;

// The revision 0x01 header is the common prefix of every supported entry.
typedef ACPI_SBOM_TABLE_ENTRY_V1_HEADER ACPI_SBOM_TABLE_ENTRY;

typedef struct {
  ACPI_SBOM_TABLE_ENTRY_V1_HEADER Common;
  UINT8 Flags;
} ACPI_SBOM_TABLE_ENTRY_V2_HEADER;

typedef struct {
  ACPI_SBOM_TABLE_ENTRY_V2_HEADER Common;
  UINT8 Compression;
} ACPI_SBOM_TABLE_ENTRY_V3_HEADER;

typedef struct {
  ACPI_SBOM_TABLE_ENTRY_V3_HEADER Common;
  UINT8 Format;
} ACPI_SBOM_TABLE_ENTRY_V4_HEADER;

typedef struct {
  ACPI_SBOM_TABLE_ENTRY_V4_HEADER Common;
  EFI_GUID SourceGuid;
} ACPI_SBOM_TABLE_ENTRY_V5_HEADER;

#pragma pack()
```

The table is a container for multiple independent SBOM documents. Each raw SBOM payload remains a
separate entry for the operating system to process individually.

An SBOM entry header is prepended to the raw SBOM bytes when the firmware artifact is built or
packaged. `HeaderLength` and `PayloadLength` frame the complete serialized entry, while `Format` and
`Compression` tell a later consumer how the opaque payload is encoded. This allows firmware to
transport the entry and copy it directly into the final ACPI table without understanding the SBOM
document.

All integer fields are little-endian. The common prefix is seven bytes. Revision-specific fields
follow it in the order shown below, followed by optional zero-filled header padding. `HeaderLength`
includes the entire magicless header and its padding; the payload starts at that offset.
`PayloadLength` counts only payload bytes. Entries of different revisions may coexist in one table.
The ACPI table revision is independent of entry revisions.

| Revision | Minimum header length | Fields following the common prefix | Implicit metadata |
| --- | ---: | --- | --- |
| `0x01` | `0x0007` | None | No flags; uncompressed CoSWID |
| `0x02` | `0x0008` | `Flags` | CoSWID; flag `0x01` selects zlib, otherwise uncompressed |
| `0x03` | `0x0009` | `Flags`, `Compression` | CoSWID |
| `0x04` | `0x000A` | `Flags`, `Compression`, `Format` | None |
| `0x05` | `0x001A` | `Flags`, `Compression`, `Format`, `SourceGuid` | None |

When converting a complete uSWID blob, remove its 16-byte magic and subtract 16 from its
`HeaderLength`; retain the remaining header bytes, padding, and payload. The `PayloadLength`
does not change. This conversion is required in each transport defined here, including `.sbom`
sections, HOBs, protocol interfaces, and ACPI entries.

`SourceGuid` identifies the firmware component or source associated with the SBOM. It is
producer-supplied metadata, not proof of identity or authenticity. Firmware preserves it without
verifying it. Revisions `0x01` through `0x04` do not carry a source GUID. The GUID uses the UEFI `EFI_GUID` wire
representation: the first 32-bit field and following two 16-bit fields are little-endian, followed
by the remaining eight bytes in order.

The wire-format values are:

| Field | Value |
| --- | --- |
| ACPI table signature | `SBOM` |
| ACPI table revision | `0x01` |
| Flags: no flags set | `0x00` |
| Flags: compressed | `0x01` |
| Format: CoSWID | `0x00` |
| Format: CycloneDX | `0x01` |
| Format: SPDX | `0x02` |
| Format: vendor-defined | `0xFF` |
| Compression: none | `0x00` |
| Compression: zlib | `0x01` |
| Compression: LZMA | `0x02` |
| Compression: vendor-defined | `0xFF` |

For revision `0x02`, the compressed flag implies zlib. For revisions `0x03` and later,
`Compression` supplies the compression identifier. Unknown flags and format or compression
identifiers are preserved without rejecting an entry solely for their values.

The raw packed structures describe the wire format. Implementations must structurally validate the
entry header and byte boundaries before exposing an entry through the protocol or copying an entry
into a table.

### Structural Validation Scope

In this RFC, validating an SBOM entry means validating only the entry's transport envelope. It does
not mean validating the raw SBOM document contained in `Payload`.

Structural entry validation checks that:

- The seven-byte common header can be read from the available bytes.
- `Revision` is `0x01` through `0x05`; all other revision values are rejected.
- `HeaderLength` is at least the minimum for the declared revision, and extra header bytes are zero.
- The complete revision-specific header, including the GUID for revision `0x05`, is present.
- `HeaderLength + PayloadLength` can be calculated without integer overflow.
- The calculated entry length exactly matches the serialized entry bytes retained by the producer.
  A `.sbom` section may have zero-filled trailing PE padding. A GUIDed HOB may have only the
  padding needed to reach its next eight-byte boundary; those padding bytes need not be zero.
  Padding is discarded before collection or protocol installation.

Boot firmware does not:

- Decompress the payload.
- Parse CoSWID, CycloneDX, SPDX, or vendor-defined SBOM data.
- Validate the payload against a schema.
- Determine whether the SBOM is complete, accurate, authentic, or applicable to its source.

The firmware preserves the header and opaque payload. An operating system consumer uses `Format`,
`Compression`, and the length fields to select the appropriate decompressor and SBOM parser.

### SBOM Entry Protocol

The protocol interface is one serialized SBOM table entry:

```c
#define SBOM_ENTRY_PROTOCOL_GUID \
  { 0x6F84698B, 0xC4E9, 0x4BD0, \
    { 0x9C, 0x8F, 0x5E, 0xB6, 0xC6, 0xF4, 0x68, 0x71 } }

typedef ACPI_SBOM_TABLE_ENTRY SBOM_ENTRY_PROTOCOL;
```

Patina's proposed interface lives in `patina::vendor_protocols::sbom`, using the wire type from
`patina::uefi::acpi_table::sbom`:

```rust
pub type SbomProtocol = SbomEntryHeaderR1;

// SAFETY: Every protocol instance begins with the common SBOM entry header.
unsafe impl ProtocolInterface for SbomProtocol {
    const PROTOCOL_GUID: BinaryGuid =
        BinaryGuid::from_string("6F84698B-C4E9-4BD0-9C8F-5EB6C6F46871");
}
```

UEFI stores a pointer directly to the entry bytes. A consumer reads and validates the common
seven-byte header, calculates the total entry length as `HeaderLength + PayloadLength` with checked
arithmetic, and parses the complete entry. The protocol carries no separate allocation length.

The producer guarantees that the complete revision-specific header and declared payload remain readable and
immutable throughout the installed lifetime. Reconstructing the entry requires that memory-validity
contract; consumers cannot detect a truncated allocation from the protocol pointer alone. In Patina,
the unsafe `SbomEntryView::from_raw` helper reconstructs a validated borrowed entry from the interface
pointer. The protocol's wire type is the common `SbomEntryHeaderR1` prefix; the view borrows a
revision-specific zerocopy dynamically sized entry, and its accessors do not revalidate the entry.

### Producer Contract

A producer follows this sequence:

1. Locate bytes that may contain one SBOM entry.
2. Structurally validate the entry header and exact byte boundary without parsing the payload.
3. Copy the exact serialized bytes into producer-owned storage when the source storage does not
   already have a suitable lifetime.
4. Install a pointer to the serialized entry bytes as the SBOM entry protocol interface.
5. Keep the entry bytes immutable at a stable address while installed.
6. Uninstall the exact interface pointer before freeing the entry bytes.

If any SBOM-specific step fails, the producer logs a warning with source context, discards any
partial SBOM state, and allows the source image operation to continue.

### PE/COFF Discovery

The Patina and EDK II DXE Cores implement the same behavior in their image-loading paths:

1. Parse the source PE/COFF image and search for a section named `.sbom`.
2. If the section is absent, continue without logging an error.
3. Parse one structurally well-formed serialized `ACPI_SBOM_TABLE_ENTRY`, including its payload,
   from the section. If the section cannot be read, parsing fails, or any trailing byte is nonzero,
   log a warning and continue loading the image.
4. Copy the validated entry into independently allocated storage.
5. Install the protocol on the loaded image handle.
6. If copying or protocol installation fails, log a warning and continue loading the image.
7. On failed-load rollback, uninstall the protocol before releasing the entry bytes.
8. After a successful load, retain the protocol and its backing entry storage when the image is
   unloaded. The entry remains eligible for collection at ReadyToBoot.

While the image remains loaded, consumers can associate the entry with the image by querying other
protocols on the same handle, such as Loaded Image and Loaded Image Device Path. After unload, the
SBOM entry protocol remains installed even though those image protocols have been removed.

### GUIDed HOB Discovery and Platform Publication

Pre-DXE firmware publishes one entry per GUIDed HOB using this GUID:

```c
#define SBOM_HOB_GUID \
  { 0x16797303, 0x315F, 0x41D3, \
    { 0xBF, 0x33, 0x3D, 0xF9, 0x25, 0x75, 0x6F, 0x05 } }
```

The data after `EFI_HOB_GUID_TYPE` is one `ACPI_SBOM_TABLE_ENTRY`, not a complete ACPI table.
The entry lengths describe its header and payload. Multiple instances contribute multiple
independent entries.

A Patina component or EDK II driver may consume those HOBs. Two deployment patterns are supported:

1. **Combined HOB consumer and table publisher:** The component or driver that consumes the HOBs
   also owns collection and ACPI table publication. It adds every structurally well-formed
   HOB-derived entry directly to its collection and does not need to install an SBOM entry protocol
   for those entries.
2. **Separate HOB consumer and table publisher:** The HOB consumer installs one SBOM entry protocol
   for each structurally well-formed HOB instance. Each protocol is installed on its own newly
   created handle, allowing any number of HOB instances to be represented.

The common protocol is also the extension interface through which platform code publishes SBOM
entries obtained by any platform-defined mechanism. This RFC does not prescribe the platform's
discovery implementation. If a platform-defined source already has a stable UEFI handle, the
producer should install the protocol there. Otherwise, the producer creates a new handle by
installing the protocol with a null input handle. The producer may install additional identifying
protocols, such as a device path or a future source metadata protocol, when attribution is required.

Patina implements the combined path in the standalone `patina_sbom` component. Its `hob` module
owns the `SbomHob` definition and parsing. The SDK owns the
generic ACPI definitions, SBOM wire types/parsers, and SBOM discovery protocol.

### Collection and ACPI Publication

The table collector and publisher is a Patina component or EDK II driver rather than DXE Core
functionality. In Patina, `SbomComponent` consumes HOBs during component dispatch and registers a
self-managed ReadyToBoot notification at TPL Callback. `Service<dyn EventServices>` and
`Service<dyn ProtocolServices>` are required dependencies; only `Option<Hob<SbomHob>>` is optional.
The platform must provide `EFI_ACPI_TABLE_PROTOCOL` before the notification runs.

At the first ReadyToBoot notification, while allocation services remain available:

1. Start with the validated GUIDed HOB entries copied during dispatch.
2. Locate every handle supporting the SBOM entry protocol.
3. Read and validate each entry's common header, derive its total length, and parse and copy the
   complete entry under the producer's memory-validity contract.
4. Ignore structurally malformed entries with a warning and deduplicate the accepted entries
   based on their raw bytes.
5. If no entries remain, skip installation. Otherwise calculate the final table length with checked
   arithmetic, enforce the ACPI `UINT32` length limit, and handle allocation failure.
6. Construct the complete table image containing the ACPI header and all accepted entries.
7. Copy each accepted entry without modifying its serialized representation.
8. Populate the ACPI header and calculate its checksum.
9. Publish the table through `EFI_ACPI_TABLE_PROTOCOL`. The ACPI publication layer
   must copy the final table into `EfiACPIReclaimMemory`.
10. Close the publication event after the attempt, whether it succeeds, fails, or has no entries.
    Do not retry on later ReadyToBoot signals.

```mermaid
flowchart LR
    PeLoader[PE/COFF Loader] --> ImageHandle[Loaded Image Handle]
    HobConsumer[GUIDed HOB Consumer] -->|Combined Path| Aggregator
    HobConsumer -->|Separated Path| HobHandles[One Handle Per HOB Instance]
    PlatformPublisher[Platform Publisher] --> SourceHandle

    ImageHandle -->|SBOM Entry Protocol| Aggregator
    HobHandles -->|SBOM Entry Protocols| Aggregator
    SourceHandle -->|SBOM Entry Protocol| Aggregator

    ReadyToBoot[First ReadyToBoot Notification] --> Aggregator
    Aggregator --> AcpiProtocol[EFI_ACPI_TABLE_PROTOCOL]
    AcpiProtocol --> AcpiTable[SBOM ACPI Table]
```

The ACPI publication layer owns the final `EfiACPIReclaimMemory` allocation. Uninstalling a source
protocol after collection cannot invalidate the published table.
Entry order is not an attribution or ordering guarantee. The publisher does not replace an existing
SBOM table or incorporate entries discovered after its notification.

### Error Handling

SBOM data is supplemental metadata. It must not become a new failure dependency for `LoadImage`
or platform boot.

Producers log and skip failures at the source boundary. The aggregator logs and skips individual
structurally malformed entries so one producer cannot suppress every other well-formed entry. A
failure to allocate or publish the final ACPI table is reported by the aggregator but does not
retroactively fail the operations that discovered source entries.
Protocol discovery failures abort the publication attempt and are reported rather than treated as
an empty collection. In Patina, HOB-copy and event-registration failures propagate from the
component entry point; final table construction and installation failures are logged by the
notification before it closes its event.

Implementations must not log payload bytes. Payloads may be large and may contain vendor-specific
information.

## Guide-Level Explanation

An SBOM entry producer installs one immutable serialized entry directly as the SBOM entry protocol
interface in the UEFI protocol database.

For a PE/COFF image, the DXE Core looks for `.sbom` while it already has the image bytes available.
If there is no section, loading proceeds normally. If the section cannot be read or is structurally
malformed, the core logs a warning and still loads the image. A structurally well-formed entry is
copied into a new owned field on `PrivateImageData` (unrelated fields omitted):

```rust,ignore
struct PrivateImageData {
    // Existing image state fields are unchanged.
    #[cfg(feature = "unstable-sbom")]
    sbom_section: Option<Box<[u8]>>,
}
```

`sbom_section` owns the validated entry header and payload, excluding trailing section padding.
`None` indicates that no entry has been retained.

```rust
fn load_sbom_section(&mut self, image: &[u8]) {
    let section = match pecoff::get_section(".sbom", &self.pe_info, image) {
        Ok(Some(section)) => section,
        Ok(None) => return,
        Err(err) => {
            let pe_file_name = self.pe_info.filename_or("Unknown");
            log::warn!("Ignoring {pe_file_name} .sbom section that could not be read: {err:?}");
            return;
        }
    };

    let (entry, padding) = match SbomEntryView::parse_prefix(section) {
        Ok(entry) => entry,
        Err(error) => {
            let pe_file_name = self.pe_info.filename_or("Unknown");
            log::warn!("Ignoring invalid .sbom entry in {pe_file_name}: {error}");
            return;
        }
    };
    if padding.iter().any(|byte| *byte != 0) {
        let pe_file_name = self.pe_info.filename_or("Unknown");
        log::warn!("Ignoring .sbom entry with nonzero trailing data in {pe_file_name}");
        return;
    }

    self.sbom_section = Some(entry.as_bytes().into());
}
```

`PrivateImageData::install_additional_interfaces` installs the SBOM entry protocol on the loaded
image handle. After successful installation, the entry storage is retained independently of the
image. Image unload removes the image protocols but leaves the SBOM entry protocol and its bytes
available for collection. Failed-load rollback removes the SBOM protocol before releasing its bytes.

A platform registers the standalone publisher with its ACPI OEM and creator metadata:

```rust,ignore
add.component(patina_sbom::component::SbomComponent::new(
    *b"PATINA",
    *b"PLATFORM",
    1,
    u32::from_le_bytes(*b"TOOL"),
    1,
));
```

The component's dependency-injected `Option<Hob<patina_sbom::hob::SbomHob>>` parameter lets it run
when no matching HOB exists. `Hob<T>` retains every parsed instance, so iteration processes all
matching HOB entries. Required Event and Protocol Services let the component register the
notification and discover protocol entries; they are not optional. A separate HOB consumer can
instead install one SBOM entry protocol on a new handle per entry.

At its first ReadyToBoot notification, the table publisher combines any GUIDed HOB entries it
consumed directly with all entries found by enumerating the SBOM entry protocol. It structurally
validates each entry header and boundary, copies the header and opaque payload into one ACPI table,
fills in the platform's ACPI header values, computes the checksum, and publishes the result into
`EfiACPIReclaimMemory`. The operating system later interprets each raw SBOM payload according to the
metadata in its prepended entry header. The publication step does not merge the payloads or produce
a new SBOM document.
