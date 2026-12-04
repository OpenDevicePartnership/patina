# Patina MM CPU Component

**Version compatibility:** The exact same version of crates must be used for all crates published from the
[Patina workspace](https://github.com/OpenDevicePartnership/patina).

See [Patina version compatibility](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

The Patina MM CPU component produces the PI `EFI_MM_CPU_PROTOCOL` inside the MM User Core. The protocol allows MM
drivers to read architecture-standard registers from a CPU's MM save state, including information about the trapping
I/O instruction that generated a software MMI.

Because the MM save state resides in supervisor-only SMRAM, save-state reads are forwarded to the MM Supervisor. The
supervisor enforces the save-state security policy before returning the requested value.

Writing the save state is not supported: `WriteSaveState` always returns `EFI_UNSUPPORTED`.
