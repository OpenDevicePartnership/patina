//! Integer-associated page and memory-size constants.
//!
//! Import [`PageConstants`] or [`SizeConstants`] to select a constant's type with an integer qualifier instead
//! of casting it. Constants that do not fit the selected type fail at compile time.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0
//!

macro_rules! typed_constants {
    ($(#[$meta:meta])* pub trait $name:ident {
        $($(#[$constant_meta:meta])* $constant:ident = $value:expr),+ $(,)?
    }) => {
        $(#[$meta])*
        pub trait $name: Sized {
            $(
                $(#[$constant_meta])*
                const $constant: Self;
            )+
        }

        typed_constants!(@impl $name, u8; $($constant = $value),+);
        typed_constants!(@impl $name, u16; $($constant = $value),+);
        typed_constants!(@impl $name, u32; $($constant = $value),+);
        typed_constants!(@impl $name, u64; $($constant = $value),+);
        typed_constants!(@impl $name, u128; $($constant = $value),+);
        typed_constants!(@impl $name, usize; $($constant = $value),+);
    };
    (@impl $name:ident, $integer:ty; $($constant:ident = $value:expr),+) => {
        impl $name for $integer {
            $(
                const $constant: Self = {
                    let value: u128 = $value;
                    assert!(
                        value <= Self::MAX as u128,
                        concat!(stringify!($constant), " does not fit in ", stringify!($integer)),
                    );
                    value as Self
                };
            )+
        }
    };
}

typed_constants! {
    /// UEFI page constants represented in an unsigned integer type.
    ///
    /// Implemented for the primitive unsigned integers. Accessing a constant that
    /// does not fit the selected type is a compile-time error.
    ///
    /// ## Examples
    ///
    /// ```
    /// use patina::PageConstants;
    ///
    /// const PAGE_BYTES: u64 = u64::UEFI_PAGE_SIZE;
    /// const PAGE_SHIFT: u8 = u8::UEFI_PAGE_SHIFT;
    /// let address = 0x1234_u64;
    /// assert_eq!(PAGE_BYTES, 1_u64 << PAGE_SHIFT);
    /// assert_eq!(address & !u64::UEFI_PAGE_MASK, 0x1000);
    /// ```
    ///
    /// ```compile_fail,E0080
    /// use patina::PageConstants;
    /// const PAGE_BYTES: u8 = u8::UEFI_PAGE_SIZE;
    /// ```
    ///
    /// Signed integers are not supported:
    ///
    /// ```compile_fail,E0599
    /// use patina::PageConstants;
    /// let _ = i64::UEFI_PAGE_SIZE;
    /// ```
    pub trait PageConstants {
        /// EFI memory allocation functions work in units of `EFI_PAGEs` that are 4KB.
        /// This should in no way be confused with the page size of the processor.
        /// An `EFI_PAGE` is just the quanta of memory in EFI.
        UEFI_PAGE_SIZE = 0x1000,
        /// The mask to apply to an address to get the page offset in UEFI.
        UEFI_PAGE_MASK = 0xfff,
        /// The shift to apply to an address to get the page frame number in UEFI.
        UEFI_PAGE_SHIFT = 12,
    }
}

typed_constants! {
    /// Memory-size constants represented in an unsigned integer type.
    ///
    /// Implemented for the primitive unsigned integers. Accessing a constant that
    /// does not fit the selected type is a compile-time error.
    ///
    /// ## Examples
    ///
    /// ```
    /// use patina::{PageConstants, SizeConstants};
    ///
    /// const SMALL: u16 = u16::SIZE_32KB;
    /// const LARGE: u32 = u32::SIZE_2GB;
    /// const FOUR_GB: u64 = u64::SIZE_4GB;
    /// const WIDE: u128 = u128::SIZE_256TB;
    /// assert_eq!(u64::from(LARGE) * 2, FOUR_GB);
    /// assert_eq!(FOUR_GB / u64::UEFI_PAGE_SIZE, 1 << 20);
    /// assert_eq!(u128::from(SMALL) << 33, WIDE);
    /// ```
    ///
    /// Undersized types are rejected rather than truncated:
    ///
    /// ```compile_fail,E0080
    /// use patina::SizeConstants;
    /// const FOUR_GB: u32 = u32::SIZE_4GB;
    /// ```
    ///
    /// ```compile_fail,E0080
    /// use patina::SizeConstants;
    /// const SIXTY_FOUR_KB: u16 = u16::SIZE_64KB;
    /// ```
    pub trait SizeConstants {
        /// 1KB, 1024 bytes, 0x400, 2^10
        SIZE_1KB = 0x400,
        /// 2KB, 2048 bytes, 0x800, 2^11
        SIZE_2KB = 0x800,
        /// 4KB, 4096 bytes, 0x1000, 2^12
        SIZE_4KB = 0x1000,
        /// 8KB, 8192 bytes, 0x2000, 2^13
        SIZE_8KB = 0x2000,
        /// 16KB, 16384 bytes, 0x4000, 2^14
        SIZE_16KB = 0x4000,
        /// 32KB, 32768 bytes, 0x8000, 2^15
        SIZE_32KB = 0x8000,
        /// 64KB, 65536 bytes, 0x10000, 2^16
        SIZE_64KB = 0x10000,
        /// 128KB, 0x20000, 2^17
        SIZE_128KB = 0x20000,
        /// 256KB, 0x40000, 2^18
        SIZE_256KB = 0x40000,
        /// 512KB, 0x80000, 2^19
        SIZE_512KB = 0x80000,
        /// 1MB, 0x100000, 2^20
        SIZE_1MB = 0x100000,
        /// 2MB, 0x200000, 2^21
        SIZE_2MB = 0x200000,
        /// 4MB, 0x400000, 2^22
        SIZE_4MB = 0x400000,
        /// 8MB, 0x800000, 2^23
        SIZE_8MB = 0x800000,
        /// 16MB, 0x1000000, 2^24
        SIZE_16MB = 0x1000000,
        /// 32MB, 0x2000000, 2^25
        SIZE_32MB = 0x2000000,
        /// 64MB, 0x4000000, 2^26
        SIZE_64MB = 0x4000000,
        /// 128MB, 0x8000000, 2^27
        SIZE_128MB = 0x8000000,
        /// 256MB, 0x10000000, 2^28
        SIZE_256MB = 0x10000000,
        /// 512MB, 0x20000000, 2^29
        SIZE_512MB = 0x20000000,
        /// 1GB, 0x40000000, 2^30
        SIZE_1GB = 0x40000000,
        /// 2GB, 0x80000000, 2^31
        SIZE_2GB = 0x80000000,
        /// 4GB, 0x100000000, 2^32
        SIZE_4GB = 0x100000000,
        /// 8GB, 0x200000000, 2^33
        SIZE_8GB = 0x200000000,
        /// 16GB, 0x400000000, 2^34
        SIZE_16GB = 0x400000000,
        /// 32GB, 0x800000000, 2^35
        SIZE_32GB = 0x800000000,
        /// 64GB, 0x1000000000, 2^36
        SIZE_64GB = 0x1000000000,
        /// 128GB, 0x2000000000, 2^37
        SIZE_128GB = 0x2000000000,
        /// 256GB, 0x4000000000, 2^38
        SIZE_256GB = 0x4000000000,
        /// 512GB, 0x8000000000, 2^39
        SIZE_512GB = 0x8000000000,
        /// 1TB, 0x10000000000, 2^40
        SIZE_1TB = 0x10000000000,
        /// 2TB, 0x20000000000, 2^41
        SIZE_2TB = 0x20000000000,
        /// 4TB, 0x40000000000, 2^42
        SIZE_4TB = 0x40000000000,
        /// 8TB, 0x80000000000, 2^43
        SIZE_8TB = 0x80000000000,
        /// 16TB, 0x100000000000, 2^44
        SIZE_16TB = 0x100000000000,
        /// 32TB, 0x200000000000, 2^45
        SIZE_32TB = 0x200000000000,
        /// 64TB, 0x400000000000, 2^46
        SIZE_64TB = 0x400000000000,
        /// 128TB, 0x800000000000, 2^47
        SIZE_128TB = 0x800000000000,
        /// 256TB, 0x1000000000000, 2^48
        SIZE_256TB = 0x1000000000000,
    }
}
