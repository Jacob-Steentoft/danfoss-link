#!/usr/bin/env bash
# Makes the server certificate used by src/tls/tests/openssl.rs (the interop test against
# `openssl s_server`). Run from crates/danfoss-link:
#   bash tests/fixtures/tls/make_tls_fixtures.sh
# Needs the `openssl` command line tool (3.x). No network. Overwrites the two files below with a
# new throwaway key; nothing else depends on their values.
set -euo pipefail
cd "$(dirname "$0")"
# A brainpoolP320r1 key and a self-signed certificate (named curve, ECDSA with SHA-256).
# '//' keeps Git Bash on Windows from rewriting the path-like subject.
openssl ecparam -name brainpoolP320r1 -genkey -noout -out server_key.pem
openssl req -new -x509 -key server_key.pem -subj "//CN=tls-interop-server" -days 36500 -sha256 -out server_cert.pem
# A NIST P-256 certificate: OpenSSL's s_server can serve this one (it cannot serve a
# brainpoolP320r1 certificate in TLS 1.2, see src/tls/tests/openssl.rs), so it is used to check that
# a real OpenSSL accepts our ClientHello and that we read its ServerHello.
openssl ecparam -name prime256v1 -genkey -noout -out p256_server_key.pem
openssl req -new -x509 -key p256_server_key.pem -subj "//CN=tls-interop-p256" -days 36500 -sha256 -out p256_server_cert.pem
