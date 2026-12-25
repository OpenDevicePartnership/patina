//! Random-number generation services and shared generator handles.
//!
//! [`Random`] aggregates RNG sources and will return a [`RandomNumberGenerator`] instance for the
//! default or selected algorithm. See the [`Random`] service trait definition for more details.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use core::mem::MaybeUninit;

use crate::{BinaryGuid, standard::efi};
use alloc::sync::Arc;
use zerocopy::FromBytes;

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// EDK II's unsafe RNG algorithm GUID.
const EDKII_RNG_ALGORITHM_UNSAFE_GUID: BinaryGuid = BinaryGuid::from_string("869f728c-409d-4ab4-ac03-71d309c1b3f4");

/// Temporary until this is added to r-efi.
const EFI_RNG_ALGORITHM_ARM_RNDR_GUID: BinaryGuid = BinaryGuid::from_string("43d2fde3-9d4e-4d79-0296-a89bca780841");

/// A random-number generation algorithm exposed by the firmware.
///
/// The legacy UEFI X9.31 AES and 3DES algorithms as well as raw entropy are intentionally omitted.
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

    /// Secure algorithm not defined by the Patina SDK.
    ///
    /// The algorithm must be secure. Any insecure algorithm should use the `InsecurePseudoRandom` variant instead.
    UnknownSecure(UnknownSecureGuid),

    /// An insecure, non-cryptographic pseudo-random number generator.
    InsecurePseudoRandom,
}

/// A constrained wrapper for the algorithm GUID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnknownSecureGuid {
    /// Private field containing the algorithm's GUID. Prevents initialization of invalid `RandomAlgorithm` variants.
    guid: BinaryGuid,
}

impl RandomAlgorithm {
    /// Returns the algorithm's GUID for use with the UEFI RNG protocol.
    ///
    /// [`Self::InsecurePseudoRandom`] uses EDK II's `EDKII_RNG_ALGORITHM_UNSAFE` GUID.
    pub const fn guid(&self) -> BinaryGuid {
        match self {
            Self::Sp80090Hash256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HASH_256_GUID),
            Self::Sp80090Hmac256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HMAC_256_GUID),
            Self::Sp80090Ctr256 => BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_CTR_256_GUID),
            Self::UnknownAArch64Rndr => EFI_RNG_ALGORITHM_ARM_RNDR_GUID,
            Self::InsecurePseudoRandom => EDKII_RNG_ALGORITHM_UNSAFE_GUID,
            Self::UnknownSecure(algo) => algo.guid,
        }
    }

    /// Creates a `RandomAlgorithm` from the given GUID, if it is recognized.
    ///
    /// Returns `None` if the GUID corresponds to an algorithm that is intentionally omitted,
    /// such as raw entropy or legacy UEFI algorithms.
    pub const fn from_guid(guid: BinaryGuid) -> Option<Self> {
        match guid {
            BinaryGuid(
                efi::protocols::rng::ALGORITHM_RAW
                | efi::protocols::rng::ALGORITHM_X9_31_AES_GUID
                | efi::protocols::rng::ALGORITHM_X9_31_3DES_GUID,
            ) => None,
            BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HASH_256_GUID) => Some(Self::Sp80090Hash256),
            BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_HMAC_256_GUID) => Some(Self::Sp80090Hmac256),
            BinaryGuid(efi::protocols::rng::ALGORITHM_SP800_90_CTR_256_GUID) => Some(Self::Sp80090Ctr256),
            EFI_RNG_ALGORITHM_ARM_RNDR_GUID => Some(Self::UnknownAArch64Rndr),
            EDKII_RNG_ALGORITHM_UNSAFE_GUID => Some(Self::InsecurePseudoRandom),
            _ => Some(Self::UnknownSecure(UnknownSecureGuid { guid })),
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

/// Service trait for providing RNG implementations.
///
/// This service provides an aggregated interface to access multiple underlying RNG sources.
/// The caller can use [`Random::get_rng`] to receive the implementation defined default algorithm.
/// The caller may also use [`Random::get_rng_with_algorithm`] with an algorithm chosen from
/// the `supported_algorithms` list.
///
/// See the [`RandomNumberGenerator`] for details on generating random numbers.
///
/// ## Examples
///
/// Given a [`Random`] service named `random`, generate typed values or fill a byte buffer:
///
/// ```
/// use core::mem::MaybeUninit;
/// use patina::component::service::random::{Random, RandomAlgorithm, RandomError};
///
/// # fn example(random: &dyn Random) -> Result<(), RandomError> {
/// let rng = random.get_rng()?;
/// let value: u64 = rng.generate()?;
/// let array = rng.generate::<[u8; 16]>()?;
///
/// let rng = random.get_rng_with_algorithm(RandomAlgorithm::Sp80090Ctr256)?;
/// let mut buffer = [MaybeUninit::uninit(); 32];
/// let bytes: &mut [u8] = rng.generate_bytes(&mut buffer)?;
/// # Ok(())
/// # }
/// ```
///
/// ## Entropy
///
/// The Random service does not currently expose a raw entropy source directly, and `EFI_RNG_ALGORITHM_RAW`
/// as defined in the UEFI specification cannot be instantiated into [`RandomAlgorithm`] to avoid conflating
/// raw entropy with the higher-level random number generation provided by this service. Future versions of this
/// service may provide a way to access raw entropy directly if needed.
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait Random: Send + Sync {
    /// Returns the supported algorithms.
    fn supported_algorithms(&self) -> &[RandomAlgorithm];

    /// Returns the default random number generator.
    ///
    /// The specific algorithm returned is an implementation decision, but can be checked
    /// by calling [`RandomNumberGenerator::algorithm`] on the returned generator.
    ///
    /// ## Security
    ///
    /// The default algorithm must be secure if possible. However, if no secure algorithm is available, an insecure
    /// algorithm may be used. Security sensitive applications can either choose an algorithm explicitly using
    /// [`Random::get_rng_with_algorithm`] or use [`Random::get_secure_rng`] to only obtain the default generator if it
    /// is secure.
    ///
    /// ## Errors
    ///
    /// Returns [`RandomError::NotReady`] if no default generator is available.
    fn get_rng(&self) -> Result<RandomNumberGenerator, RandomError>;

    /// Returns the default random number generator only if it is secure.
    ///
    /// See [`Random::get_rng`] for more details.
    ///
    /// # Errors
    ///
    /// Returns [`RandomError::UnsupportedAlgorithm`] if no secure generator is available.
    fn get_secure_rng(&self) -> Result<RandomNumberGenerator, RandomError> {
        let rng = self.get_rng()?;
        if rng.algorithm().is_insecure() { Err(RandomError::UnsupportedAlgorithm) } else { Ok(rng) }
    }

    /// Returns a random number generator using the specified algorithm.
    ///
    /// # Errors
    ///
    /// Returns [`RandomError::UnsupportedAlgorithm`] if the algorithm is not supported,
    /// or [`RandomError::NotReady`] if its generator is unavailable.
    ///
    /// # Parameters
    ///
    /// - `algorithm`: The algorithm to use for the random number generator.
    fn get_rng_with_algorithm(&self, algorithm: RandomAlgorithm) -> Result<RandomNumberGenerator, RandomError>;
}

/// A trait implemented by the underlying random number generator implementations.
///
/// Consumers will use [`RandomNumberGenerator`], and will not interact with this implementation directly.
///
/// # Safety
///
/// Implementations must initialize every byte of `output` before [`Self::fill_bytes`]
/// returns `Ok(())`. On error, partial initialization is allowed.
pub unsafe trait RngAlgorithmImpl: Send + Sync {
    /// Returns the algorithm used by this random number generator.
    fn algorithm(&self) -> RandomAlgorithm;

    /// Initializes `output` using this implementation's algorithm.
    ///
    /// On success, every byte of the supplied buffer is initialized.
    /// On error, any portion of `output` may remain uninitialized.
    fn fill_bytes(&self, output: &mut [MaybeUninit<u8>]) -> Result<(), RandomError>;
}

#[cfg(any(test, feature = "mockall"))]
mockall::mock! {
    /// Mock RNG implementation with initialized-buffer expectations.
    ///
    /// Its [`RngAlgorithmImpl`] implementation initializes the entire buffer to zero
    /// before invoking fill expectations. Callbacks receive initialized bytes, so
    /// returning success without writing still satisfies the initialization contract.
    pub RngAlgorithmImpl {
        /// Returns the configured algorithm.
        pub fn algorithm(&self) -> RandomAlgorithm;
        /// Fills an initialized buffer using the configured expectation.
        pub fn fill_bytes(&self, output: &mut [u8]) -> Result<(), RandomError>;
    }
}

#[cfg(any(test, feature = "mockall"))]
// SAFETY: The adapter initializes every byte before exposing only initialized bytes.
unsafe impl RngAlgorithmImpl for MockRngAlgorithmImpl {
    fn algorithm(&self) -> RandomAlgorithm {
        self.algorithm()
    }

    fn fill_bytes(&self, output: &mut [MaybeUninit<u8>]) -> Result<(), RandomError> {
        for byte in output.iter_mut() {
            byte.write(0);
        }
        // SAFETY: Every byte was initialized above, and the view retains exclusive access.
        let output = unsafe { output.assume_init_mut() };
        self.fill_bytes(output)
    }
}

/// A structure for generating random values.
///
/// This structure provides a convenient interface for generating random values and bytes.
/// The [`Self::generate`] method produces a random-byte initialized value for types that implement the [`FromBytes`] trait.
/// The [`Self::generate_bytes`] method fills a buffer with random bytes, ensuring that all bytes are initialized.
///
/// When filling large buffers, The [`Self::generate_bytes`] method should be preferred to avoid stack allocations
/// and unnecessary movement of large structures in memory.
///
/// ### Shared State
///
/// The random number generator relies on a shared RNG implementation instance, so the seed/state is not unique
/// to a specific `RandomNumberGenerator` instance. The sequence of random values may not be predictable for a
/// known seed if responses are interleaved across multiple instances.
#[derive(Clone)]
pub struct RandomNumberGenerator {
    rng: Arc<dyn RngAlgorithmImpl>,
}

impl core::fmt::Debug for RandomNumberGenerator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RandomNumberGenerator").field("algorithm", &self.algorithm()).finish()
    }
}

impl RandomNumberGenerator {
    /// Creates a new `RandomNumberGenerator` using the specified underlying implementation.
    ///
    /// ## Parameters
    ///
    /// - `rng`: A reference to the underlying random number generator implementation.
    pub fn new(rng: Arc<dyn RngAlgorithmImpl>) -> Self {
        Self { rng }
    }

    /// Returns the algorithm used by this random number generator.
    ///
    /// See [`RandomAlgorithm`] for more details.
    pub fn algorithm(&self) -> RandomAlgorithm {
        self.rng.algorithm()
    }

    /// Fills uninitialized storage and returns an initialized view of the entire buffer.
    ///
    /// On error, any portion of `output` may remain uninitialized.
    pub fn generate_bytes<'a>(&self, output: &'a mut [MaybeUninit<u8>]) -> Result<&'a mut [u8], RandomError> {
        self.rng.fill_bytes(output)?;
        // SAFETY: The backend's unsafe trait contract guarantees every byte is initialized
        // on success. The returned view retains exclusive access to the same buffer.
        Ok(unsafe { output.assume_init_mut() })
    }

    /// Generates a random value of the specified type using the underlying random number generator.
    ///
    /// If generating a large amount of random data, the `generate_bytes` should be used to avoid stack allocations and
    /// movement of the structure in memory.
    ///
    /// ## Returns
    ///
    /// - `Ok(T)` if the operation was successful.
    /// - `Err(RandomError)` if an error occurred during random value generation.
    ///
    /// ## Type Validity
    ///
    /// `T` must implement the [`FromBytes`] trait which guarantees that any bit pattern is a valid instance of `T`.
    /// This does not guarantee any semantic validity beyond the bit pattern being valid for `T`. See the [`FromBytes`]
    /// safety contract in the trait for more details.
    pub fn generate<T: FromBytes>(&self) -> Result<T, RandomError> {
        let mut value = MaybeUninit::<T>::uninit();

        // SAFETY: `value` exclusively owns size_of::<T>() bytes. MaybeUninit<u8> has byte
        // alignment and permits uninitialized contents, so this view creates no initialized T.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(value.as_mut_ptr().cast::<MaybeUninit<u8>>(), core::mem::size_of::<T>())
        };

        self.rng.fill_bytes(bytes)?;

        // SAFETY: Successful generation initialized every byte, and no borrowed views remain.
        // FromBytes guarantees the resulting bit pattern is a valid T.
        Ok(unsafe { value.assume_init() })
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use alloc::sync::Arc;

    struct RandomWithDefaultSecureRng(MockRandom);

    impl Random for RandomWithDefaultSecureRng {
        fn supported_algorithms(&self) -> &[RandomAlgorithm] {
            self.0.supported_algorithms()
        }

        fn get_rng(&self) -> Result<RandomNumberGenerator, RandomError> {
            self.0.get_rng()
        }

        fn get_rng_with_algorithm(&self, algorithm: RandomAlgorithm) -> Result<RandomNumberGenerator, RandomError> {
            self.0.get_rng_with_algorithm(algorithm)
        }
    }

    #[test]
    fn test_random_get_secure_rng_returns_secure_default() {
        for algorithm in [
            RandomAlgorithm::Sp80090Ctr256,
            RandomAlgorithm::UnknownSecure(UnknownSecureGuid {
                guid: BinaryGuid::from_string("12345678-9abc-4def-8012-3456789abcde"),
            }),
        ] {
            let mut implementation = MockRngAlgorithmImpl::new();
            implementation.expect_algorithm().once().return_const(algorithm);
            implementation.expect_fill_bytes().never();
            let default_rng = RandomNumberGenerator::new(Arc::new(implementation));
            let expected = default_rng.clone();
            let mut random = MockRandom::new();
            random.expect_get_rng().once().return_once(move || Ok(default_rng));

            let rng = RandomWithDefaultSecureRng(random).get_secure_rng().unwrap();
            assert!(Arc::ptr_eq(&rng.rng, &expected.rng));
        }
    }

    #[test]
    fn test_random_get_secure_rng_rejects_insecure_default() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_algorithm().once().return_const(RandomAlgorithm::InsecurePseudoRandom);
        implementation.expect_fill_bytes().never();
        let mut random = MockRandom::new();
        random.expect_get_rng().once().return_once(move || Ok(RandomNumberGenerator::new(Arc::new(implementation))));

        assert_eq!(RandomWithDefaultSecureRng(random).get_secure_rng().unwrap_err(), RandomError::UnsupportedAlgorithm);
    }

    #[test]
    fn test_random_get_secure_rng_propagates_default_generator_errors() {
        for error in [RandomError::NotReady, RandomError::UnsupportedAlgorithm] {
            let mut random = MockRandom::new();
            random.expect_get_rng().once().return_once(move || Err(error));

            assert_eq!(RandomWithDefaultSecureRng(random).get_secure_rng().unwrap_err(), error);
        }
    }

    #[test]
    fn test_random_algorithm_guid_round_trip() {
        let custom_guid = BinaryGuid::from_string("12345678-9abc-4def-8012-3456789abcde");
        let cases = [
            (RandomAlgorithm::Sp80090Hash256, BinaryGuid::from_string("a7af67cb-603b-4d42-ba21-70bfb6293f96")),
            (RandomAlgorithm::Sp80090Hmac256, BinaryGuid::from_string("c5149b43-ae85-4f53-9982-b94335d3a9e7")),
            (RandomAlgorithm::Sp80090Ctr256, BinaryGuid::from_string("44f0de6e-4d8c-4045-a8c7-4dd168856b9e")),
            (RandomAlgorithm::UnknownAArch64Rndr, BinaryGuid::from_string("43d2fde3-9d4e-4d79-0296-a89bca780841")),
            (RandomAlgorithm::UnknownSecure(UnknownSecureGuid { guid: custom_guid }), custom_guid),
            (RandomAlgorithm::InsecurePseudoRandom, BinaryGuid::from_string("869f728c-409d-4ab4-ac03-71d309c1b3f4")),
        ];

        for (algorithm, expected) in cases {
            assert_eq!(algorithm.guid(), expected, "{algorithm:?}");
            assert_eq!(RandomAlgorithm::from_guid(expected), Some(algorithm), "{algorithm:?}");
        }
    }

    #[test]
    fn test_random_algorithm_from_guid_rejects_raw_entropy_and_legacy_algorithms() {
        for guid in [
            efi::protocols::rng::ALGORITHM_RAW,
            efi::protocols::rng::ALGORITHM_X9_31_AES_GUID,
            efi::protocols::rng::ALGORITHM_X9_31_3DES_GUID,
        ] {
            assert_eq!(RandomAlgorithm::from_guid(BinaryGuid(guid)), None, "{guid:?}");
        }
    }

    #[test]
    fn test_random_algorithm_uefi_additions_are_not_flagged_insecure() {
        for algorithm in [RandomAlgorithm::Sp80090Hash256, RandomAlgorithm::Sp80090Hmac256] {
            assert!(!algorithm.is_insecure(), "{algorithm:?}");
        }
    }

    #[test]
    fn test_random_number_generator_debug_shows_algorithm() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_algorithm().once().return_const(RandomAlgorithm::Sp80090Ctr256);
        implementation.expect_fill_bytes().never();

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        assert_eq!(alloc::format!("{rng:?}"), "RandomNumberGenerator { algorithm: Sp80090Ctr256 }");
    }

    #[test]
    fn test_random_number_generator_generate_integer_uses_native_byte_order() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_algorithm().once().return_const(RandomAlgorithm::Sp80090Ctr256);
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x12, 0x34]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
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

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        assert_eq!(rng.generate::<[u8; 4]>(), Ok([0x00, 0x7f, 0x80, 0xff]));
    }

    #[test]
    fn test_random_number_generator_generate_bytes_fills_requested_slice() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x00, 0x7f, 0x80, 0xff]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let mut output = [MaybeUninit::new(0xaa); 6];
        assert_eq!(rng.generate_bytes(&mut output[1..5]), Ok(&mut [0x00, 0x7f, 0x80, 0xff][..]));
        // SAFETY: The original bytes were initialized, and the successful fill initialized the subslice.
        assert_eq!(unsafe { output.assume_init_ref() }, &[0xaa, 0x00, 0x7f, 0x80, 0xff, 0xaa]);
    }

    #[test]
    fn test_random_number_generator_generate_bytes_initializes_buffer() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().once().returning(|output| {
            output.copy_from_slice(&[0x00, 0x7f, 0x80, 0xff]);
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let mut output = [MaybeUninit::uninit(); 4];
        let expected_ptr = output.as_mut_ptr().cast::<u8>();
        let initialized = rng.generate_bytes(&mut output).unwrap();
        assert_eq!(initialized.as_mut_ptr(), expected_ptr);
        assert_eq!(initialized, [0x00, 0x7f, 0x80, 0xff]);
    }

    #[test]
    fn test_random_number_generator_propagates_source_errors() {
        for error in [RandomError::UnsupportedAlgorithm, RandomError::NotReady] {
            let mut implementation = MockRngAlgorithmImpl::new();
            implementation.expect_fill_bytes().times(2).returning(move |output| {
                output[0] = 0xff;
                Err(error)
            });

            let rng = RandomNumberGenerator::new(Arc::new(implementation));
            let mut uninitialized = [MaybeUninit::uninit(); 2];
            assert_eq!(rng.generate_bytes(&mut uninitialized), Err(error));
            assert_eq!(rng.generate::<usize>(), Err(error));
        }
    }

    #[test]
    fn test_random_number_generator_clones_share_backend() {
        let mut implementation = MockRngAlgorithmImpl::new();
        let mut next = 0x12;
        implementation.expect_fill_bytes().times(2).returning(move |output| {
            output.copy_from_slice(&[next]);
            next += 1;
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let clone = rng.clone();
        assert_eq!(rng.generate::<u8>(), Ok(0x12));
        drop(rng);
        assert_eq!(clone.generate::<u8>(), Ok(0x13));
    }

    #[test]
    fn test_random_number_generator_generate_empty_uninitialized_buffers() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().times(2).returning(|output| {
            assert!(output.is_empty());
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let mut output = [];
        assert!(rng.generate_bytes(&mut output).unwrap().is_empty());
        assert_eq!(rng.generate::<[u8; 0]>(), Ok([]));
    }

    #[test]
    fn test_random_number_generator_mock_initializes_no_op_success() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().times(2).return_const(Ok(()));

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let mut output = [MaybeUninit::new(0xa5); 4];
        assert_eq!(rng.generate_bytes(&mut output).unwrap(), &[0; 4]);
        assert_eq!(rng.generate::<u64>(), Ok(0));
    }

    #[test]
    fn test_random_number_generator_mock_initializes_unwritten_bytes() {
        let mut implementation = MockRngAlgorithmImpl::new();
        implementation.expect_fill_bytes().once().returning(|output| {
            output[0] = 0xff;
            Ok(())
        });

        let rng = RandomNumberGenerator::new(Arc::new(implementation));
        let mut output = [MaybeUninit::new(0xa5); 4];
        assert_eq!(rng.generate_bytes(&mut output).unwrap(), &[0xff, 0, 0, 0]);
    }
}
