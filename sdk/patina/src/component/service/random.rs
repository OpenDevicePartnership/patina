//! Random-number generation service interface.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{BinaryGuid, standard::efi};
use zerocopy::{FromBytes, IntoBytes};

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// EDK II's unsafe RNG algorithm GUID.
const EDKII_RNG_ALGORITHM_UNSAFE_GUID: BinaryGuid = BinaryGuid::from_string("869f728c-409d-4ab4-ac03-71d309c1b3f4");

/// Temporary until this is added to r-efi.
const EFI_RNG_ALGORITHM_ARM_RNDR_GUID: BinaryGuid = BinaryGuid::from_string("43d2fde3-9d4e-4d79-0296-a89bca780841");

/// A random-number generation algorithm exposed by the firmware.
///
/// The legacy UEFI X9.31 AES and 3DES algorithms are intentionally omitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RandomAlgorithm {
    /// NIST SP 800-90A hash-based generator using SHA-256.
    Sp80090Hash256,

    /// NIST SP 800-90A HMAC-based generator using SHA-256.
    Sp80090Hmac256,

    /// NIST SP 800-90A AES-CTR with a 256-bit key.
    ///
    /// This algorithm is used by the x86 `RDRAND` instruction.
    Sp80090Ctr256,

    /// The implementation-defined "market requirement appropriate" algorithm provided by `AArch64` `RNDR`.
    ///
    /// Reference: [Properties of the generated random number.](https://support.arm.com/documentation/ddi0487/md/-Part-K-Appendixes/-Appendix-K12-Random-Number-Generation/-K12-1-Properties-of-the-generated-random-number)
    UnknownAArch64Rndr,

    /// Entropy supplied directly by the source without passing through a deterministic random-bit generator.
    ///
    /// Intended for uses such as seeding another random-number generator.
    RawEntropy,

    /// Secure algorithm not defined by the Patina SDK.
    ///
    /// The algorithm must be secure. Any insecure algorithm should use the `InsecurePseudoRandom` variant instead.
    UnknownSecure(BinaryGuid),

    /// An insecure, non-cryptographic pseudo-random number generator.
    InsecurePseudoRandom,
}

impl RandomAlgorithm {
    /// Returns the algorithm's GUID for use with the UEFI RNG protocol.
    ///
    /// [`Self::InsecurePseudoRandom`] uses EDK II's `EDKII_RNG_ALGORITHM_UNSAFE` GUID.
    pub const fn guid(self) -> BinaryGuid {
        match self {
            Self::Sp80090Hash256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HASH_256_GUID),
            Self::Sp80090Hmac256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HMAC_256_GUID),
            Self::Sp80090Ctr256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_CTR_256_GUID),
            Self::UnknownAArch64Rndr => EFI_RNG_ALGORITHM_ARM_RNDR_GUID,
            Self::RawEntropy => BinaryGuid(efi::protocols::rng::ALGORITHM_RAW),
            Self::UnknownSecure(guid) => guid,
            Self::InsecurePseudoRandom => EDKII_RNG_ALGORITHM_UNSAFE_GUID,
        }
    }

    /// Returns `true` if the algorithm is considered insecure and should not be used for cryptographic
    /// or other security critical purposes.
    pub const fn is_insecure(&self) -> bool {
        match self {
            RandomAlgorithm::Sp80090Hash256
            | RandomAlgorithm::Sp80090Hmac256
            | RandomAlgorithm::Sp80090Ctr256
            | RandomAlgorithm::UnknownAArch64Rndr
            | RandomAlgorithm::RawEntropy
            | RandomAlgorithm::UnknownSecure(_) => false,
            RandomAlgorithm::InsecurePseudoRandom => true,
        }
    }
}

/// An error returned by a [`Random`] service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RandomError {
    /// The requested algorithm is not supported by this service.
    UnsupportedAlgorithm,
    /// The random source is not ready or unable to produce random data at this time.
    NotReady,
}

impl From<RandomError> for efi::Status {
    fn from(error: RandomError) -> Self {
        match error {
            RandomError::UnsupportedAlgorithm => efi::Status::UNSUPPORTED,
            RandomError::NotReady => efi::Status::NOT_READY,
        }
    }
}

/// Provides random bytes using a platform random-number generator.
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait Random: Send + Sync {
    /// Returns the supported algorithms.
    ///
    /// The first algorithm in the returned slice is the default algorithm and
    /// is returned by [`RandomExt::default_algorithm`].
    fn supported_algorithms(&self) -> &[RandomAlgorithm];

    /// Fills `output` using `algorithm`.
    fn fill_bytes_with_algorithm(&self, algorithm: RandomAlgorithm, output: &mut [u8]) -> Result<(), RandomError>;
}

/// Extension trait for [`Random`] providing convenience methods.
pub trait RandomExt: Random {
    /// Returns the default algorithm.
    ///
    /// The default algorithm is the first algorithm in the list of supported algorithms, if any.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if the default algorithm is insecure while a secure option is available.
    fn default_algorithm(&self) -> Option<RandomAlgorithm> {
        let algorithms = self.supported_algorithms();
        let default = algorithms.first().copied()?;

        debug_assert!(
            !default.is_insecure() || algorithms.iter().all(RandomAlgorithm::is_insecure),
            "The default algorithm should be secure when a secure option is available"
        );

        Some(default)
    }

    /// Fills `output` using the default algorithm.
    fn fill_bytes(&self, output: &mut [u8]) -> Result<(), RandomError> {
        let algorithm = self.default_algorithm().ok_or(RandomError::UnsupportedAlgorithm)?;
        self.fill_bytes_with_algorithm(algorithm, output)
    }

    /// Returns a random value using the implementation's preferred algorithm.
    ///
    /// Supports integers, fixed-size byte arrays, and other types that accept every bit pattern
    /// and can safely expose their storage as mutable bytes. Numeric values use native byte order.
    fn get<T: FromBytes + IntoBytes>(&self) -> Result<T, RandomError> {
        let mut value = T::new_zeroed();
        self.fill_bytes(value.as_mut_bytes())?;
        Ok(value)
    }

    /// Returns a random value using the specified algorithm.
    ///
    /// Supports integers, fixed-size byte arrays, and other types that accept every bit pattern
    /// and can safely expose their storage as mutable bytes. Numeric values use native byte order.
    fn get_with_algorithm<T: FromBytes + IntoBytes>(&self, algorithm: RandomAlgorithm) -> Result<T, RandomError> {
        let mut value = T::new_zeroed();
        self.fill_bytes_with_algorithm(algorithm, value.as_mut_bytes())?;
        Ok(value)
    }
}

impl<T: Random + ?Sized> RandomExt for T {}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use mockall::predicate::{always, eq};

    #[test]
    fn test_random_algorithm_to_guid() {
        let custom_guid = BinaryGuid::from_string("12345678-9abc-4def-8012-3456789abcde");
        let cases = [
            (RandomAlgorithm::Sp80090Hash256, BinaryGuid::from_string("a7af67cb-603b-4d42-ba21-70bfb6293f96")),
            (RandomAlgorithm::Sp80090Hmac256, BinaryGuid::from_string("c5149b43-ae85-4f53-9982-b94335d3a9e7")),
            (RandomAlgorithm::Sp80090Ctr256, BinaryGuid::from_string("44f0de6e-4d8c-4045-a8c7-4dd168856b9e")),
            (RandomAlgorithm::UnknownAArch64Rndr, BinaryGuid::from_string("43d2fde3-9d4e-4d79-0296-a89bca780841")),
            (RandomAlgorithm::RawEntropy, BinaryGuid::from_string("e43176d7-b6e8-4827-b784-7ffdc4b68561")),
            (RandomAlgorithm::UnknownSecure(custom_guid), custom_guid),
            (RandomAlgorithm::InsecurePseudoRandom, BinaryGuid::from_string("869f728c-409d-4ab4-ac03-71d309c1b3f4")),
        ];

        for (algorithm, expected) in cases {
            assert_eq!(algorithm.guid(), expected, "{algorithm:?}");
        }
    }

    #[test]
    fn test_random_algorithm_uefi_additions_are_not_flagged_insecure() {
        for algorithm in [RandomAlgorithm::Sp80090Hash256, RandomAlgorithm::Sp80090Hmac256, RandomAlgorithm::RawEntropy]
        {
            assert!(!algorithm.is_insecure(), "{algorithm:?}");
        }
    }

    #[test]
    fn test_random_default_algorithm_allows_only_insecure_options() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(alloc::vec![RandomAlgorithm::InsecurePseudoRandom]);

        assert_eq!(random.default_algorithm(), Some(RandomAlgorithm::InsecurePseudoRandom));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "The default algorithm should be secure when a secure option is available")]
    fn test_random_default_algorithm_rejects_insecure_default_when_secure_option_available() {
        let mut random = MockRandom::new();
        random
            .expect_supported_algorithms()
            .once()
            .return_const(alloc::vec![RandomAlgorithm::InsecurePseudoRandom, RandomAlgorithm::Sp80090Ctr256]);

        let _ = random.default_algorithm();
    }

    #[test]
    fn test_random_get_integer_uses_preferred_algorithm_and_native_byte_order() {
        let mut random = MockRandom::new();
        random
            .expect_supported_algorithms()
            .once()
            .return_const(alloc::vec![RandomAlgorithm::Sp80090Ctr256, RandomAlgorithm::InsecurePseudoRandom]);
        random.expect_fill_bytes_with_algorithm().with(eq(RandomAlgorithm::Sp80090Ctr256), always()).once().returning(
            |_, output| {
                output.copy_from_slice(&[0x12, 0x34]);
                Ok(())
            },
        );

        let service: &dyn Random = &random;
        assert_eq!(service.get::<u16>(), Ok(u16::from_ne_bytes([0x12, 0x34])));
    }

    #[test]
    fn test_random_get_byte_array() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(alloc::vec![RandomAlgorithm::Sp80090Ctr256]);
        random.expect_fill_bytes_with_algorithm().with(eq(RandomAlgorithm::Sp80090Ctr256), always()).once().returning(
            |_, output| {
                output.copy_from_slice(&[0x00, 0x7f, 0x80, 0xff]);
                Ok(())
            },
        );

        assert_eq!(random.get::<[u8; 4]>(), Ok([0x00, 0x7f, 0x80, 0xff]));
    }

    #[test]
    fn test_random_get_without_supported_algorithms() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(alloc::vec![]);
        random.expect_fill_bytes_with_algorithm().never();

        assert_eq!(random.get::<u32>(), Err(RandomError::UnsupportedAlgorithm));
    }

    #[test]
    fn test_random_get_propagates_source_error() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(alloc::vec![RandomAlgorithm::Sp80090Ctr256]);
        random.expect_fill_bytes_with_algorithm().once().returning(|_, output| {
            output.fill(0xff);
            Err(RandomError::NotReady)
        });

        assert_eq!(random.get::<usize>(), Err(RandomError::NotReady));
    }
}
