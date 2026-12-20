//! The numbers that define the curve brainpoolP320r1.
//!
//! Source: RFC 5639 ("Elliptic Curve Cryptography (ECC) Brainpool Standard Curves and Curve
//! Generation"), section 3.4 "Domain Parameters for 320-Bit Curves", curve brainpoolP320r1
//! (<https://www.rfc-editor.org/rfc/rfc5639#section-3.4>). Every value here is checked
//! against what OpenSSL prints for the same curve by `tests/curve_params.rs`.
//!
//! All numbers are big-endian hexadecimal, 40 bytes (80 hex digits) each.

/// The prime `p` of the field the curve lives in (RFC 5639, 3.4).
pub const P_HEX: &str =
    "d35e472036bc4fb7e13c785ed201e065f98fcfa6f6f40def4f92b9ec7893ec28fcd412b1f1b32e27";

/// Curve coefficient `A` in `y^2 = x^3 + A*x + B` (RFC 5639, 3.4). Not -3, so the general
/// formulas for `A` are needed.
pub const A_HEX: &str =
    "3ee30b568fbab0f883ccebd46d3f3bb8a2a73513f5eb79da66190eb085ffa9f492f375a97d860eb4";

/// Curve coefficient `B` (RFC 5639, 3.4).
pub const B_HEX: &str =
    "520883949dfdbc42d3ad198640688a6fe13f41349554b49acc31dccd884539816f5eb4ac8fb1f1a6";

/// x coordinate of the base point `G` (RFC 5639, 3.4).
pub const GX_HEX: &str =
    "43bd7e9afb53d8b85289bcc48ee5bfe6f20137d10a087eb6e7871e2a10a599c710af8d0d39e20611";

/// y coordinate of the base point `G` (RFC 5639, 3.4).
pub const GY_HEX: &str =
    "14fdd05545ec1cc8ab4093247f77275e0743ffed117182eaa9c77877aaac6ac7d35245d1692e8ee1";

/// The order `q` of `G`, written `n` in the code (RFC 5639, 3.4). It is prime.
pub const N_HEX: &str =
    "d35e472036bc4fb7e13c785ed201e065f98fcfa5b68f12a32d482ec7ee8658e98691555b44c59311";

/// The cofactor `h` (RFC 5639, 3.4): the curve has exactly `n` points, so every point other
/// than the identity generates the whole group and no "small subgroup" attack exists.
pub const COFACTOR: u32 = 1;

/// The object identifier of the curve, `1.3.36.3.3.2.8.1.1.9` (RFC 5639, section 4.1:
/// `brainpoolP320r1 = { versionOne 9 }`).
pub const OID: &str = "1.3.36.3.3.2.8.1.1.9";

/// A number below `p` that is not a square modulo `p`. The field code needs one to take
/// square roots. It is the smallest one (2 and 3 are squares). Proved in `tests/curve_params.rs`.
///
/// It is also what the `ff` trait calls `MULTIPLICATIVE_GENERATOR`, but only the non-residue
/// property is used and proved: the factorisation of `p - 1` is incomplete (see the tests),
/// so "primitive root" cannot be proved for `p`.
pub const FIELD_GENERATOR: u32 = 5;

/// The smallest primitive root modulo `n` (a generator of the whole multiplicative group).
/// `n - 1` is completely factored in `tests/curve_params.rs`, which proves it. The first
/// prototype used 3, which is a non-residue (enough for the code to work) but not a primitive root.
pub const SCALAR_GENERATOR: u32 = 6;
