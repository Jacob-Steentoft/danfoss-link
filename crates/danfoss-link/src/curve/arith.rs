//! The plumbing that teaches the RustCrypto crates about brainpoolP320r1.
//!
//! RustCrypto has no crate for this curve. This file does what its `bp384` crate does for the
//! 384-bit sibling: it names the curve, gives it a field and a scalar type built with the
//! `primefield` macros, and hands the curve parameters to `primeorder`, which then provides the
//! point arithmetic. Nothing here is meant to be used directly by the rest of the program;
//! `super` wraps it in a small API of our own.
//!
//! One detail differs from `bp384`. `crypto-bigint` has no byte-array encoding for 320 bits, so a
//! `U384` is used. `p521`, which is 521 bits wide and held in 576, works the same way. The size of
//! a serialised number stays 40 bytes (`FieldBytesSize = U40`); `primefield` derives it from the
//! bit length of the modulus.

use super::params;
use elliptic_curve::{
    CurveArithmetic, PrimeCurveArithmetic,
    array::typenum::U40,
    bigint::{Limb, Odd, U384},
    field,
    hazmat::FieldArithmetic,
    ops::Reduce,
    scalar::{FromUintUnchecked, IsHigh},
    subtle::{Choice, ConditionallySelectable, ConstantTimeGreater},
};
use primeorder::{PrimeCurveParams, mul_backend, point_arithmetic, wnaf};

/// The integer type that holds field elements and scalars (see the module comment).
pub type Uint = U384;

/// The 40-byte serialised form of a field element or scalar.
pub type FieldBytes = elliptic_curve::FieldBytes<BrainpoolP320r1>;

const ORDER: Odd<Uint> = Odd::<Uint>::from_be_hex(ORDER_HEX_PADDED);

// `from_be_hex` wants the full width of `Uint` (96 digits), so the 80 digits of the RFC are
// padded with sixteen zeros in front. A test checks that this is the same number as `N_HEX`.
const ORDER_HEX_PADDED: &str = "0000000000000000d35e472036bc4fb7e13c785ed201e065f98fcfa5b68f12a32d482ec7ee8658e98691555b44c59311";
const MODULUS_HEX_PADDED: &str = "0000000000000000d35e472036bc4fb7e13c785ed201e065f98fcfa6f6f40def4f92b9ec7893ec28fcd412b1f1b32e27";

/// The curve brainpoolP320r1.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, PartialOrd, Ord)]
pub struct BrainpoolP320r1;

impl elliptic_curve::Curve for BrainpoolP320r1 {
    type FieldBytesSize = U40;
    type Uint = Uint;
    const ORDER: Odd<Uint> = ORDER;
}

impl elliptic_curve::PrimeCurve for BrainpoolP320r1 {}

impl elliptic_curve::point::PointCompression for BrainpoolP320r1 {
    const COMPRESS_POINTS: bool = false;
}

impl elliptic_curve::pkcs8::AssociatedOid for BrainpoolP320r1 {
    const OID: elliptic_curve::pkcs8::ObjectIdentifier =
        elliptic_curve::pkcs8::ObjectIdentifier::new_unwrap(params::OID);
}

// The `primefield` macros call a method that `crypto-bigint` has deprecated (`bits`).
#[allow(deprecated)]
pub(crate) mod field_impl {
    use super::*;
    use elliptic_curve::{
        ff::PrimeField,
        subtle::{ConstantTimeEq, CtOption},
    };

    primefield::monty_field_params! {
        name: FieldParams,
        modulus: MODULUS_HEX_PADDED,
        uint: Uint,
        byte_order: primefield::ByteOrder::BigEndian,
        multiplicative_generator: 5,
        doc: "Montgomery parameters for the brainpoolP320r1 field prime p."
    }

    primefield::monty_field_element! {
        name: FieldElement,
        params: FieldParams,
        uint: Uint,
        doc: "Element of the brainpoolP320r1 base field (modulo p)."
    }

    primefield::monty_field_arithmetic! {
        name: FieldElement,
        params: FieldParams,
        uint: Uint
    }

    impl elliptic_curve::ops::BatchInvert for FieldElement {}
}

#[allow(deprecated)]
pub(crate) mod scalar_impl {
    use super::*;
    use elliptic_curve::{
        ff::PrimeField,
        subtle::{ConstantTimeEq, CtOption},
    };

    primefield::monty_field_params! {
        name: ScalarParams,
        modulus: ORDER_HEX_PADDED,
        uint: Uint,
        byte_order: primefield::ByteOrder::BigEndian,
        multiplicative_generator: 6,
        doc: "Montgomery parameters for the brainpoolP320r1 group order n."
    }

    primefield::monty_field_element! {
        name: Scalar,
        params: ScalarParams,
        uint: Uint,
        doc: "Element of the brainpoolP320r1 scalar field (modulo n)."
    }

    primefield::monty_field_arithmetic! {
        name: Scalar,
        params: ScalarParams,
        uint: Uint
    }

    elliptic_curve::scalar_impls!(BrainpoolP320r1, Scalar);

    wnaf::impl_wnaf_size_for_scalar!(Scalar);

    impl AsRef<Scalar> for Scalar {
        fn as_ref(&self) -> &Scalar {
            self
        }
    }

    impl FromUintUnchecked for Scalar {
        type Uint = Uint;

        fn from_uint_unchecked(uint: Self::Uint) -> Self {
            Self::from_uint_unchecked(uint)
        }
    }

    impl IsHigh for Scalar {
        fn is_high(&self) -> Choice {
            const HALF: Uint = ORDER.as_ref().shr_vartime(1);
            self.to_canonical().ct_gt(&HALF)
        }
    }

    // Written by hand, as `p521` does, because the macro `monty_field_reduce!` insists on an
    // integer type that is exactly as wide as the serialised number.
    //
    // A 320-bit input is smaller than 2n (n is above 0.8 * 2^320), so one conditional
    // subtraction of n is a full reduction.
    impl Reduce<Uint> for Scalar {
        fn reduce(w: &Uint) -> Self {
            let (r, underflow) = w.borrowing_sub(&ORDER, Limb::ZERO);
            let underflow = Choice::from((underflow.0 >> (Limb::BITS - 1)) as u8);
            Self::from_uint_unchecked(Uint::conditional_select(w, &r, !underflow))
        }
    }

    impl Reduce<FieldBytes> for Scalar {
        fn reduce(bytes: &FieldBytes) -> Self {
            <Self as Reduce<Uint>>::reduce(&field::bytes_to_uint::<BrainpoolP320r1>(bytes))
        }
    }
}

pub use field_impl::FieldElement;
pub use scalar_impl::Scalar;

pub type AffinePoint = primeorder::AffinePoint<BrainpoolP320r1>;
pub type ProjectivePoint = primeorder::ProjectivePoint<BrainpoolP320r1>;

impl CurveArithmetic for BrainpoolP320r1 {
    type AffinePoint = AffinePoint;
    type ProjectivePoint = ProjectivePoint;
    type Scalar = Scalar;
}

impl FieldArithmetic for BrainpoolP320r1 {
    type FieldElement = FieldElement;
}

impl PrimeCurveArithmetic for BrainpoolP320r1 {
    type CurveGroup = ProjectivePoint;
}

impl PrimeCurveParams for BrainpoolP320r1 {
    // A is not -3 on the Brainpool "r1" curves, so the generic formulas are the right ones.
    type PointArithmetic = point_arithmetic::EquationAIsGeneric;
    type Backend = mul_backend::VariableOnly;

    const EQUATION_A: FieldElement = FieldElement::from_hex_vartime(params::A_HEX);
    const EQUATION_B: FieldElement = FieldElement::from_hex_vartime(params::B_HEX);
    const GENERATOR: (FieldElement, FieldElement) = (
        FieldElement::from_hex_vartime(params::GX_HEX),
        FieldElement::from_hex_vartime(params::GY_HEX),
    );
}

// ECDSA: the signatures are not normalised to low S (see `super::PublicKey::verify`).
impl ecdsa::EcdsaCurve for BrainpoolP320r1 {
    const NORMALIZE_S: bool = false;
}

impl ecdsa::DigestAlgorithm for BrainpoolP320r1 {
    type Digest = sha2::Sha256;
}
