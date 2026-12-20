# Captured from the vendor's relay

Bytes the vendor's relay (`mdg-danfoss.hosted.trifork.com`) sends in the clear to every client, at
the start of the TLS handshake of the control connection, plus one message shape of the
controller's handshake. Nothing here identifies a home or a controller: no controller certificate,
no client certificate or key, no routing token, nothing that was encrypted, no credentials.

| file | what it is |
|---|---|
| `relay_certificate.der` | the relay's certificate, `CN=MDG Control v2,O=Trifork A/S,C=DK` (752 bytes), SPKI SHA-256 `ce6f6a71...3096` |
| `relay_ca_certificate.der` | its CA's self-signed certificate, `CN=MDG CA,O=Trifork A/S,L=Aarhus,C=DK` (777 bytes) |
| `relay_certificate_request.bin` | the body of the relay's CertificateRequest (623 bytes: certificate types, signature algorithms and the names of the CAs it accepts) |
| `controller_certificate_request.bin` | the body of a controller's CertificateRequest (38 bytes: certificate types `[1, 2, 64]` and fifteen signature algorithms; no CA names) |
| `flights.json` | four control connections to the relay: the client's ClientHello record (hex) and the relay's first flight (ServerHello ... ServerHelloDone) as the byte chunks it was read in |

Used by `src/tls/tests/real.rs` (signatures, replayed flights), `tests/relay_certs.rs`
(certificates) and, for the CertificateRequest bodies, by the fake servers in `src/tls/testing.rs`.
