# Test fixtures

Everything here was made once and is committed; the tests read the files and need no OpenSSL. The
keys are throwaway test keys. **Do not re-run the scripts casually**: they make new random keys and
overwrite the files, and some tests are tied to the old values (`curve_oracle.json`).
The files are stored byte for byte (`.gitattributes` turns line-end conversion off), because some
tests compare the crate's output with them as text.

Tool versions: `openssl 3.5.9` (command line only, never linked into anything), `cargo 1.100`.

## `openssl_brainpoolP320r1_params.txt`

    openssl ecparam -name brainpoolP320r1 -param_enc explicit -text -noout > openssl_brainpoolP320r1_params.txt

`tests/curve_params.rs` parses it and compares every number with `src/curve/params.rs`.

## `openssl_prime_checks.txt`

    openssl prime -hex d35e47...1b32e27     # p
    openssl prime -hex d35e47...c59311      # n
    openssl prime -hex 277aa8...1848ff      # the large prime factor Q of n - 1

Proof that p, n and Q are prime. The factorisation `n - 1 = 2^4 * 5 * 7 * 13 * 89 * 317 * 28661 * Q`
(from trial division plus Miller-Rabin) is what `src/curve/tests.rs`
uses to prove that 6 is a primitive root modulo n.

## `curve_oracle.json`  (`make_curve_oracle.py`)

    python tests/fixtures/make_curve_oracle.py

Uses these OpenSSL commands (run by the script, `$i` is the key number):

    openssl ecparam -name brainpoolP320r1 -genkey -noout -out k$i.pem        # 6 key pairs
    openssl ec -in k$i.pem -pubout -out pub$i.pem
    openssl ec -in k$i.pem -text -noout                                       # private scalar, public point
    openssl pkeyutl -derive -inkey k$i.pem -peerkey pub$j.pem                  # 7 ECDH results
    openssl dgst -sha256 -sign k$i.pem -out sig msg                            # 6 + 6 signatures made by openssl
    openssl dgst -sha384 -sign k$i.pem -out sig msg
    openssl dgst -sha256 -verify pub$i.pem -signature osig msg                 # openssl checks OUR signatures

and `cargo run --example sign_fixture` for our 6 signatures (3 SHA-256, 3 SHA-384, different keys).
The script refuses to write the file unless our signature, openssl's verdict ("Verified OK") and a
separate pure-Python implementation of RFC 6979 (included in the script) all agree.

## Certificates and keys  (`make_cert_fixtures.sh`)

    bash tests/fixtures/make_cert_fixtures.sh

| file | made with |
|---|---|
| `app_brainpool_cert.pem`, `app_brainpool_key.pem` | copied from `ha-danfoss-link/tests/fixtures/` (MIT, see `../../NOTICE.md`): explicit-parameters certificate and PKCS#8 key |
| `openssl_named_key.pem`, `openssl_named_cert.pem` | `openssl ecparam -name brainpoolP320r1 -genkey -noout`; `openssl req -new -x509 -key ... -subj //CN=openssl-made-named -days 36500 -sha256` |
| `openssl_explicit_key.pem`, `openssl_explicit_cert.pem` | the same with `-param_enc explicit` on `ecparam` |
| `openssl_named_key_pkcs8.pem`, `openssl_explicit_key_pkcs8.pem` | `openssl pkcs8 -topk8 -nocrypt -in ...` |
| `openssl_named_key_with_params_block.pem` | `openssl ecparam -name brainpoolP320r1 -genkey` (no `-noout`: an `EC PARAMETERS` block comes first; a different key from `openssl_named_key.pem`) |
| `openssl_named_pubkey.pem` | `openssl x509 -in openssl_named_cert.pem -pubkey -noout` |
| `openssl_p256_key.pem`, `openssl_p256_cert.pem` | `ecparam -name prime256v1`, same `req` command: a certificate on another curve |
| `our_identity_cert.pem`, `our_identity_key_sec1.pem`, `our_identity_key_pkcs8.pem` | `cargo run --example make_identity -- <key> <serial> <time> "Home Assistant"` with the fixed key, serial `3068571300123771585` and time `1797422400` given in the script, so the output can be reproduced byte for byte |
| `our_identity_openssl_text.txt` | `openssl x509 -in our_identity_cert.pem -noout -text` |
| `our_identity_openssl_verify.txt` | `openssl verify -CAfile self self` (`self` = copy of the certificate): `self: OK` |
| `our_identity_pubkey.pem` | `openssl x509 -in our_identity_cert.pem -pubkey -noout` |

OpenSSL on Windows writes CRLF line ends; the script converts every file to LF at the end.

## `curve_vectors.json`  (`make_curve_vectors.py`)

    python tests/fixtures/make_curve_vectors.py

Needs `openssl` 3.2 or newer (deterministic ECDSA) and Python 3, nothing else; about ten seconds.
Throwaway keys again, so running it replaces the file and `tests/curve_vectors.rs` still passes
(the test reads the file and checks counts, not particular values). Expected values come from a
small Python big-integer implementation of the curve inside the script, and the script stops unless
OpenSSL says the same wherever OpenSSL can say it:

    openssl ec -inform DER -in k.der -text -noout                      # public key of an edge scalar k
    openssl pkeyutl -derive -inkey a.pem -peerkey b.pub.pem           # ECDH for edge scalars
    openssl dgst -sha256 -sign s.pem -sigopt nonce-type:1 -out sig m  # RFC 6979 signatures (80 of them,
                                                                       # 12 with a rejected first nonce)
    openssl dgst -sha1|-sha224|-sha512 -sign s.pem ...                 # signatures over other hashes
    openssl pkeyutl -sign -inkey s.pem -in digest                      # signatures over raw digests of
                                                                       # 7, 20, 39, 40, 41, 48, 64 bytes
    openssl pkeyutl -verify -pubin -inkey s.pub.pem -in digest -sigfile sig   # openssl checks ours

Point addition, doubling, `P + (-P)` and k times an arbitrary point have no openssl command; those
come from the Python implementation alone (which agrees with openssl on every k times G, so the
formulas are the right ones).

## `captured/`

Bytes recorded from the vendor's relay, in the clear: public data, see [`captured/README.md`](captured/README.md).

## `synthetic/`

Made-up controller answers in the shapes a controller sends: see [`synthetic/README.md`](synthetic/README.md).
