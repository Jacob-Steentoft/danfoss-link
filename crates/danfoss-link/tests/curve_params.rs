//! The curve constants against what OpenSSL prints for the same curve.
//!
//! `tests/fixtures/openssl_brainpoolP320r1_params.txt` is the captured output of
//! `openssl ecparam -name brainpoolP320r1 -param_enc explicit -text -noout`. The test parses that
//! text and compares every number with the constants in `curve::params`, so no OpenSSL is needed
//! when the tests run.

use danfoss_link::curve::{Point, params};

/// Collect the colon-separated hex lines below a heading such as "Prime:" into one hex string,
/// without the leading `00` sign byte OpenSSL adds in front of numbers whose top bit is set.
fn section(text: &str, heading: &str) -> String {
    let mut lines = text.lines();
    let first = lines
        .by_ref()
        .find(|l| l.trim_start().starts_with(heading))
        .unwrap_or_else(|| panic!("no section {heading}"));
    // The "Cofactor" line carries its value on the same line; the others on the lines below.
    assert!(
        first.trim_end().ends_with(':') || first.contains(": "),
        "{first}"
    );
    let mut hex = String::new();
    for line in lines {
        if line.starts_with("    ") {
            hex.push_str(&line.trim().replace(':', ""));
        } else {
            break;
        }
    }
    hex
}

fn strip_sign_byte(hex: &str) -> &str {
    if hex.len() == 82 && hex.starts_with("00") {
        &hex[2..]
    } else {
        hex
    }
}

#[test]
fn constants_equal_the_openssl_description_of_brainpoolp320r1() {
    let text = include_str!("fixtures/openssl_brainpoolP320r1_params.txt");
    assert!(text.contains("(320 bit)") && text.contains("Field Type: prime-field"));

    assert_eq!(strip_sign_byte(&section(text, "Prime:")), params::P_HEX);
    assert_eq!(section(text, "A:"), params::A_HEX);
    assert_eq!(section(text, "B:"), params::B_HEX);
    assert_eq!(strip_sign_byte(&section(text, "Order:")), params::N_HEX);

    let generator = section(text, "Generator (uncompressed):");
    assert_eq!(
        generator,
        format!("04{}{}", params::GX_HEX, params::GY_HEX),
        "generator point"
    );

    let cofactor_line = text.lines().find(|l| l.starts_with("Cofactor:")).unwrap();
    assert!(cofactor_line.contains(" 1 (0x1)"), "{cofactor_line}");
    assert_eq!(params::COFACTOR, 1);
}

#[test]
fn all_numbers_are_40_bytes_and_the_generator_decodes_as_a_valid_point() {
    for hex in [
        params::P_HEX,
        params::A_HEX,
        params::B_HEX,
        params::GX_HEX,
        params::GY_HEX,
        params::N_HEX,
    ] {
        assert_eq!(hex.len(), 80);
    }
    // The generator survives the full validation of the decoder (on the curve, in range).
    let mut bytes = vec![0x04];
    for h in [params::GX_HEX, params::GY_HEX] {
        bytes.extend((0..40).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()));
    }
    let decoded = Point::from_uncompressed(&bytes).expect("G is a valid point");
    assert_eq!(decoded, Point::generator());
    assert_eq!(decoded.to_uncompressed().unwrap().to_vec(), bytes);
}
