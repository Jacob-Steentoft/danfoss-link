# Notice

This crate's protocol knowledge, and some of its logic translated from Python to Rust, come from
**[Ole-JH/ha-danfoss-link](https://github.com/Ole-JH/ha-danfoss-link)** (MIT licence) and, through
it, from **[dfhdsrfjgdf/ha-danfoss-link](https://github.com/dfhdsrfjgdf/ha-danfoss-link)** (MIT
licence). Concretely: what the controller requires of the app's certificate (the Subject Key
Identifier rule, the brainpoolP320r1 curve, the shape of the self-signed certificate) and the way
keys and certificates are loaded and written come from `custom_components/danfoss_link/api/credentials.py`
and `docs/connection-spec.md` of that integration. The two files `tests/fixtures/app_brainpool_cert.pem`
and `tests/fixtures/app_brainpool_key.pem`, in the repository (they are not in the published crate), are
copied unchanged from its `tests/fixtures/`.

The licence of that work, with its copyright lines exactly as they are in its `LICENSE` file:

    MIT License

    Copyright (c) 2026 Ole-JH
    Copyright (c) 2026 Danfoss Link HA integration contributors (https://github.com/dfhdsrfjgdf/ha-danfoss-link)

    Permission is hereby granted, free of charge, to any person obtaining a copy
    of this software and associated documentation files (the "Software"), to deal
    in the Software without restriction, including without limitation the rights
    to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
    copies of the Software, and to permit persons to whom the Software is
    furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all
    copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
    AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
    SOFTWARE.

Danfoss and Danfoss Link are trademarks of Danfoss A/S. This project is not affiliated with
Danfoss or Trifork.

## Alarm texts and time handling

`src/model/alarm_texts.rs` is the English half of `custom_components/danfoss_link/alarm_texts.py` of
the same project (MIT, licence above), copied as a data table (62 texts, from the Danfoss Link
app's string resources). The rules for the controller's clock and for which time keys a mode
uses (`src/model/time.rs`, `src/model/house.rs`) and the shapes of active house modes follow
`cc_time.py`, `coordinator.py` and `docs/protocol.md` of the same project.

## Test vectors

The JSON files in `tests/vectors/`, in the repository (not in the published crate), are from Project Wycheproof (C2SP,
<https://github.com/C2SP/wycheproof>), licensed under the **Apache License 2.0**; the licence text is
`tests/vectors/LICENSE-wycheproof-apache-2.0.txt`. They are test data only.

## Dependencies

The curve is built on the RustCrypto crates (`elliptic-curve`, `ecdsa`, `primeorder`, `primefield`,
`crypto-bigint`, `der`, `x509-cert`, ...), licensed Apache-2.0 OR MIT. The way the curve is wired
up follows RustCrypto's `bp384` and `p521` crates.
