# Wycheproof test vectors

These JSON files are copied unchanged from the Project Wycheproof repository
(<https://github.com/C2SP/wycheproof>, directory `testvectors_v1/`, commit
`cb2308fa39a7451e03405ef4796d62dc9924d82d` of the `main` branch when they were downloaded), by
the C2SP project, **licence Apache-2.0** (full text: `LICENSE-wycheproof-apache-2.0.txt`). They are
test data only and are not part of anything that is built or shipped.

The repository holds these files for the curve brainpoolP320r1 (all of them are here):

| file | what | vectors |
|---|---|---|
| `ecdh_brainpoolP320r1_test.json` | ECDH, public keys as ASN.1 `SubjectPublicKeyInfo` | 771 |
| `ecdsa_brainpoolP320r1_sha384_test.json` | ECDSA with SHA-384, DER signatures | 489 |
| `ecdsa_brainpoolP320r1_sha384_p1363_test.json` | ECDSA with SHA-384, raw `r\|\|s` signatures | 265 |
| `ecdsa_brainpoolP320r1_sha3_384_test.json` | ECDSA with SHA3-384, DER signatures | 489 |

There is no SHA-256 or SHA-512 file for this curve, and no `ecdh_point`/`ecdh_pem` variant
(`tests/wycheproof.rs` therefore runs every ECDH vector through the `SubjectPublicKeyInfo`
parser of `cert`).

How the vectors were fetched (the only network contact besides cargo):

    curl -sfL https://raw.githubusercontent.com/C2SP/wycheproof/main/testvectors_v1/<file>.json -o <file>.json
    curl -sfL https://raw.githubusercontent.com/C2SP/wycheproof/main/LICENSE -o LICENSE-wycheproof-apache-2.0.txt
