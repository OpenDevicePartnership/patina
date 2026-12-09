//! Random-number generation service interface.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::standard::efi;
use zerocopy::{FromBytes, IntoBytes};

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// A random-number generation algorithm exposed by the firmware.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RandomAlgorithm {
    /// NIST SP 800-90A AES-CTR with a 256-bit key.
    ///
    /// This algorithm is used by the x86 `RDRAND` instruction.
    Sp80090Ctr256,

    /// The implementation-defined "market requirement appropriate" algorithm provided by `AArch64` `RNDR`.
    ///
    /// Reference: [Properties of the generated random number.](https://support.arm.com/documentation/ddi0487/md/-Part-K-Appendixes/-Appendix-K12-Random-Number-Generation/-K12-1-Properties-of-the-generated-random-number)
    UnknownAArch64Rndr,

    /// An insecure, non-cryptographic pseudo-random number generator.
    InsecurePseudoRandom,
}

impl RandomAlgorithm {
    /// Returns `true` if the algorithm is considered insecure and should not be used for cryptographic
    /// or other security critical purposes.
    pub fn is_insecure(&self) -> bool {
        match self {
            RandomAlgorithm::Sp80090Ctr256 | RandomAlgorithm::UnknownAArch64Rndr => false,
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
    /// The first algorithm in the returned slice is the preferred algorithm and
    /// is used by the [extension methods](RandomExt).
    fn supported_algorithms(&self) -> &[RandomAlgorithm];

    /// Fills `output` using `algorithm`.
    fn fill_bytes_with_algorithm(&self, algorithm: RandomAlgorithm, output: &mut [u8]) -> Result<(), RandomError>;
}

/// Extension trait for [`Random`] providing convenience methods.
pub trait RandomExt: Random {
    /// Fills `output` using the implementation's preferred algorithm.
    fn fill_bytes(&self, output: &mut [u8]) -> Result<(), RandomError> {
        let algorithm = self.supported_algorithms().first().copied().ok_or(RandomError::UnsupportedAlgorithm)?;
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
