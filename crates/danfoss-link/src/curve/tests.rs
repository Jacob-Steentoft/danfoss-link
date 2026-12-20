//! Tests of the field and scalar types themselves: the constants the macros need, and the
//! properties that make those constants right. (Tests of the public API are in `tests/`.)

use super::arith::{FieldElement, Scalar, Uint};
use super::params;
use elliptic_curve::{
    bigint::NonZero,
    ff::{Field, PrimeField},
};

/// `(modulus - 1) / divisor` as an exponent for `Field::pow_vartime`.
fn exponent_over(modulus_hex: &str, divisor: &Uint) -> Uint {
    let modulus = Uint::from_be_hex(&format!("{modulus_hex:0>96}"));
    let minus_one = modulus.wrapping_sub(&Uint::ONE);
    let quotient = minus_one
        .checked_div(divisor)
        .into_option()
        .expect("divisor is not zero");
    // The remainder must be zero: the divisor really divides modulus - 1.
    assert_eq!(quotient.wrapping_mul(divisor), minus_one, "not a divisor");
    quotient
}

fn from_small<F: Field + From<u64>>(n: u64) -> F {
    F::from(n)
}

#[test]
fn the_padded_hex_constants_are_the_rfc_numbers() {
    // `arith.rs` writes p and n with sixteen extra zeros; they must be the numbers of the RFC.
    assert_eq!(FieldElement::MODULUS.trim_start_matches('0'), params::P_HEX);
    assert_eq!(Scalar::MODULUS.trim_start_matches('0'), params::N_HEX);
    assert_eq!(FieldElement::NUM_BITS, 320);
    assert_eq!(Scalar::NUM_BITS, 320);
}

#[test]
fn field_generator_5_is_the_smallest_non_residue() {
    // What the square-root code needs: a number that is not a square modulo p. For p with
    // p - 1 = 2 * odd (S = 1) the root of unity is simply -1, and it is g^((p-1)/2) = -1 only
    // when g is a non-residue.
    assert_eq!(FieldElement::S, 1);
    assert_eq!(FieldElement::MULTIPLICATIVE_GENERATOR, from_small(5));
    assert_eq!(FieldElement::MULTIPLICATIVE_GENERATOR.to_repr().len(), 40);
    for small in [2u64, 3, 4] {
        assert!(
            bool::from(from_small::<FieldElement>(small).sqrt().is_some()),
            "{small} is a square mod p"
        );
    }
    assert!(
        bool::from(from_small::<FieldElement>(5).sqrt().is_none()),
        "5 must not be a square mod p"
    );
    assert_eq!(
        FieldElement::MULTIPLICATIVE_GENERATOR
            .pow_vartime(&exponent_over(params::P_HEX, &Uint::from_u64(2))),
        -FieldElement::ONE,
        "Euler criterion: 5^((p-1)/2) = -1"
    );
    assert_eq!(FieldElement::ROOT_OF_UNITY, -FieldElement::ONE);
    assert_eq!(
        FieldElement::ROOT_OF_UNITY * FieldElement::ROOT_OF_UNITY_INV,
        FieldElement::ONE
    );
}

/// The prime factors of `p - 1` that could be found: `p - 1 = 2 * 11^3 * 13^2 * 59 * C`, where
/// `C` (a 294-bit number) is composite and was not factored. So "5 is a primitive root of p"
/// can only be checked for these primes, not proved. Nothing in the code needs it (see
/// `params::FIELD_GENERATOR`).
#[test]
fn field_generator_5_passes_the_checks_that_are_possible_for_a_primitive_root() {
    for q in [2u64, 11, 13, 59] {
        let exp = exponent_over(params::P_HEX, &Uint::from_u64(q));
        assert_ne!(
            FieldElement::MULTIPLICATIVE_GENERATOR.pow_vartime(&exp),
            FieldElement::ONE,
            "5^((p-1)/{q}) must not be 1"
        );
    }
}

#[test]
fn scalar_generator_is_a_primitive_root_of_the_group_order() {
    // n - 1 = 2^4 * 5 * 7 * 13 * 89 * 317 * 28661 * Q, with Q a 288-bit prime (checked with
    // `openssl prime`, see tests/fixtures/openssl_prime_checks.txt). With the complete list of
    // prime factors, "g^((n-1)/q) != 1 for each prime q" proves that g has order n - 1.
    let q_big = Uint::from_be_hex(&format!(
        "{:0>96}",
        "277aa8a57aa006bc2d57f2a33ccf5d60c3e2aa77db6815439d572e5659c8b2821848ff"
    ));
    let small: [(u64, u32); 7] = [
        (2, 4),
        (5, 1),
        (7, 1),
        (13, 1),
        (89, 1),
        (317, 1),
        (28661, 1),
    ];
    let mut product = q_big;
    for (p, e) in small {
        for _ in 0..e {
            product = product
                .checked_mul(&Uint::from_u64(p))
                .into_option()
                .expect("fits");
        }
    }
    let n_minus_1 = Uint::from_be_hex(&format!("{:0>96}", params::N_HEX)).wrapping_sub(&Uint::ONE);
    assert_eq!(product, n_minus_1, "the factor list must multiply to n - 1");

    let g = Scalar::MULTIPLICATIVE_GENERATOR;
    assert_eq!(g, from_small(6));
    let mut primes: Vec<Uint> = small.iter().map(|(p, _)| Uint::from_u64(*p)).collect();
    primes.push(q_big);
    for q in primes {
        assert_ne!(
            g.pow_vartime(&exponent_over(params::N_HEX, &q)),
            Scalar::ONE,
            "g^((n-1)/q) must not be 1"
        );
    }
    assert_eq!(
        g.pow_vartime(&exponent_over(params::N_HEX, &Uint::ONE)),
        Scalar::ONE
    );

    // The old prototype value 3 is NOT a primitive root (it only happens to be a non-residue).
    let three: Scalar = from_small(3);
    let mut three_is_primitive = true;
    for q in [2u64, 5, 7, 13, 89, 317, 28661] {
        three_is_primitive &=
            three.pow_vartime(&exponent_over(params::N_HEX, &Uint::from_u64(q))) != Scalar::ONE;
    }
    three_is_primitive &= three.pow_vartime(&exponent_over(params::N_HEX, &q_big)) != Scalar::ONE;
    assert!(!three_is_primitive, "3 is not a primitive root mod n");
    let _ = NonZero::new(Uint::ONE);
}

#[test]
fn scalar_root_of_unity_has_order_exactly_2_to_the_s() {
    // n - 1 = 2^4 * t with t odd. The macros derive ROOT_OF_UNITY = g^t; it must have order 16.
    assert_eq!(Scalar::S, 4);
    let root = Scalar::ROOT_OF_UNITY;
    assert_eq!(
        root.pow_vartime(&Uint::from_u64(16)),
        Scalar::ONE,
        "root^(2^4) = 1"
    );
    assert_eq!(
        root.pow_vartime(&Uint::from_u64(8)),
        -Scalar::ONE,
        "root^(2^3) = -1, so the order is exactly 16"
    );
    assert_eq!(root * Scalar::ROOT_OF_UNITY_INV, Scalar::ONE);
    assert!(
        bool::from(Scalar::MULTIPLICATIVE_GENERATOR.sqrt().is_none()),
        "a primitive root is a non-residue"
    );
}

#[test]
fn square_roots_work_in_both_fields() {
    // The square root code uses the constants above; check it on a spread of values.
    for n in 1u64..60 {
        let f = from_small::<FieldElement>(n * 7919 + 1);
        let sq = f.square();
        let r = sq.sqrt().into_option().expect("a square has a root");
        assert!(r == f || r == -f);
        let s = from_small::<Scalar>(n * 104729 + 3);
        let sq = s.square();
        let r = sq.sqrt().into_option().expect("a square has a root");
        assert!(r == s || r == -s);
    }
}

#[test]
fn encoding_is_40_bytes_and_rejects_out_of_range() {
    let p_minus_1 = format!("{:0>80}", params::P_HEX);
    let mut bytes = [0u8; 40];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&p_minus_1[2 * i..2 * i + 2], 16).unwrap();
    }
    // p itself is rejected, p - 1 accepted (last byte 0x27 -> 0x26).
    assert!(FieldElement::from_slice(&bytes).is_none());
    bytes[39] -= 1;
    let fe = FieldElement::from_slice(&bytes).expect("p - 1 is in range");
    assert_eq!(fe, -FieldElement::ONE);
    assert_eq!(fe.to_repr().as_slice(), &bytes);
}
