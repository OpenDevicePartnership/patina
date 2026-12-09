//! Random-number generation service interface.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{BinaryGuid, component::service::Service, standard::efi};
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

/// Service trait for providing RNG functionality.
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait Random: Send + Sync {
    /// Returns the supported algorithms.
    ///
    /// The first algorithm in the returned slice is the default algorithm and
    /// is used by [`Self::get_rng`].
    fn supported_algorithms(&self) -> &[RandomAlgorithm];

    /// Returns the default random number generator, if available.
    fn get_rng(&self) -> Option<RandomNumberGenerator>;

    /// Returns a random number generator using the specified algorithm, if available.
    ///
    /// # Parameters
    ///
    /// - `algorithm`: The algorithm to use for the random number generator.
    fn get_rng_with_algorithm(&self, algorithm: RandomAlgorithm) -> Option<RandomNumberGenerator>;
}

/// A trait implemented by the underlying random number generator implementations. This
/// functionality is wrapper for consumers by the `RandomNumberGenerator` struct.
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait RngAlgorithmImpl: Send + Sync {
    /// Returns the algorithm used by this random number generator.
    fn algorithm(&self) -> RandomAlgorithm;

    /// Fills `output` using the default algorithm.
    fn fill_bytes(&self, output: &mut [u8]) -> Result<(), RandomError>;
}

/// A structure for generating random values.
///
/// ## Shared RNG Implementation
///
/// The random number generator relies on a shared RNG implementation instance so the seed/sequence is not unique
/// to a specific `RandomNumberGenerator` instance. As such, the subsequent random values generated by different
/// instances may not be independent and so a given seed may not provide a predictable sequence of random values.
#[derive(Clone, Copy)]
pub struct RandomNumberGenerator {
    rng: Service<dyn RngAlgorithmImpl>,
}

impl RandomNumberGenerator {
    /// Creates a new `RandomNumberGenerator` using the specified underlying implementation.
    ///
    /// # Parameters
    ///
    /// - `rng`: A reference to the underlying random number generator implementation.
    pub fn new(rng: Service<dyn RngAlgorithmImpl>) -> Self {
        Self { rng }
    }

    /// Returns the algorithm used by this random number generator.
    ///
    /// See [`RandomAlgorithm`] for more details.
    pub fn algorithm(&self) -> RandomAlgorithm {
        self.rng.algorithm()
    }

    /// Fills the provided buffer with random bytes using the underlying random number generator.
    ///
    /// # Parameters
    ///
    /// - `output`: The buffer to fill with random bytes.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the operation was successful.
    /// - `Err(RandomError)` if an error occurred during random byte generation.
    pub fn generate_bytes(&self, output: &mut [u8]) -> Result<(), RandomError> {
        self.rng.fill_bytes(output)
    }

    /// Generates a random value of the specified type using the underlying random number generator.
    ///
    /// # Returns
    ///
    /// - `Ok(T)` if the operation was successful.
    /// - `Err(RandomError)` if an error occurred during random value generation.
    pub fn generate<T: FromBytes + IntoBytes>(&self) -> Result<T, RandomError> {
        let mut value = T::new_zeroed();
        self.generate_bytes(value.as_mut_bytes())?;
        Ok(value)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use alloc::boxed::Box;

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
    fn test_random_number_generator_generate_integer_uses_native_byte_order() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_algorithm().once().return_const(RandomAlgorithm::Sp80090Ctr256);
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x12, 0x34]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Service::mock(Box::new(implementation)));
        assert_eq!(rng.algorithm(), RandomAlgorithm::Sp80090Ctr256);
        assert_eq!(rng.generate::<u16>(), Ok(u16::from_ne_bytes([0x12, 0x34])));
    }

    #[test]
    fn test_random_number_generator_generate_byte_array() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x00, 0x7f, 0x80, 0xff]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Service::mock(Box::new(implementation)));
        assert_eq!(rng.generate::<[u8; 4]>(), Ok([0x00, 0x7f, 0x80, 0xff]));
    }

    #[test]
    fn test_random_number_generator_generate_bytes_fills_requested_slice() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x00, 0x7f, 0x80, 0xff]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Service::mock(Box::new(implementation)));
        let mut output = [0xaa; 6];
        assert_eq!(rng.generate_bytes(&mut output[1..5]), Ok(()));
        assert_eq!(output, [0xaa, 0x00, 0x7f, 0x80, 0xff, 0xaa]);
    }

    #[test]
    fn test_random_number_generator_propagates_source_errors() {
        for error in [RandomError::UnsupportedAlgorithm, RandomError::NotReady] {
            let mut implementation = MockRngAlgorithmImpl::new();
            implementation.expect_fill_bytes().times(2).returning(move |output| {
                output[0] = 0xff;
                Err(error)
            });

            let rng = RandomNumberGenerator::new(Service::mock(Box::new(implementation)));
            let mut output = [0; 2];
            assert_eq!(rng.generate_bytes(&mut output), Err(error));
            assert_eq!(output, [0xff, 0]);
            assert_eq!(rng.generate::<usize>(), Err(error));
        }
    }

    #[test]
    fn test_random_number_generator_copies_share_backend() {
        let mut implementation = MockRngAlgorithmImpl::new();
        let mut next = 0x12;
        implementation.expect_fill_bytes().times(2).returning(move |output| {
            output.copy_from_slice(&[next]);
            next += 1;
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Service::mock(Box::new(implementation)));
        let copy = rng;
        assert_eq!(rng.generate::<u8>(), Ok(0x12));
        assert_eq!(copy.generate::<u8>(), Ok(0x13));
    }
}
