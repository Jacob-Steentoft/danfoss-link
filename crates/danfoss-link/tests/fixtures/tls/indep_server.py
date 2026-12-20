#!/usr/bin/env python3
"""An independent TLS 1.2 test server, for src/tls (standard library only).

Why it exists: stock OpenSSL cannot serve a brainpoolP320r1 certificate, so the Rust client could
only ever be tested against the Rust test server (src/tls/testing.rs), written by the same author.
This script shares no code with the crate. AES, GCM, the elliptic curves, ECDSA and the PRF are
written out from FIPS 197, NIST SP 800-38D, SEC 1 and RFC 5246/5288/7627, and the messages are
parsed byte by byte. It is slow and not constant time: a test tool, never for real traffic.

    python indep_server.py --profile app|control --suite c02b|c02c [--ems] [--client-cert]
        [--hash sha1|sha224|sha256|sha384|sha512] [--split] [--extra-certs N]
        [--cert cert.pem --key key_sec1.pem] [--keylog FILE]

It listens on 127.0.0.1 on a free port, prints `PORT <n>`, serves one connection, checks every
message the client sends, echoes application data, and prints `OK` and exits 0 when everything
was as the RFCs say. Any deviation prints `FAIL <why>` and exits 1.
"""

import argparse
import base64
import hashlib
import hmac
import os
import socket
import sys

# --------------------------------------------------------------------------- AES (FIPS 197)


def _make_sbox():
    sbox = [0] * 256
    p = q = 1
    rotl = lambda x, n: ((x << n) | (x >> (8 - n))) & 0xFF
    while True:
        p = p ^ ((p << 1) & 0xFF) ^ (0x1B if p & 0x80 else 0)
        q ^= (q << 1) & 0xFF
        q ^= (q << 2) & 0xFF
        q ^= (q << 4) & 0xFF
        if q & 0x80:
            q ^= 0x09
        sbox[p] = q ^ rotl(q, 1) ^ rotl(q, 2) ^ rotl(q, 3) ^ rotl(q, 4) ^ 0x63
        if p == 1:
            break
    sbox[0] = 0x63
    return sbox


SBOX = _make_sbox()


def _xt(a):
    a <<= 1
    return (a ^ 0x11B) & 0xFF if a & 0x100 else a


def _expand_key(key):
    nk = len(key) // 4
    nr = nk + 6
    w = [list(key[4 * i : 4 * i + 4]) for i in range(nk)]
    rcon = 1
    for i in range(nk, 4 * (nr + 1)):
        t = list(w[i - 1])
        if i % nk == 0:
            t = t[1:] + t[:1]
            t = [SBOX[b] for b in t]
            t[0] ^= rcon
            rcon = _xt(rcon)
        elif nk > 6 and i % nk == 4:
            t = [SBOX[b] for b in t]
        w.append([w[i - nk][j] ^ t[j] for j in range(4)])
    return [sum(w[4 * r : 4 * r + 4], []) for r in range(nr + 1)]


def aes_block(rk, block):
    s = [b ^ k for b, k in zip(block, rk[0])]
    nr = len(rk) - 1
    for r in range(1, nr + 1):
        s = [SBOX[b] for b in s]
        s = [s[4 * ((c + row) % 4) + row] for c in range(4) for row in range(4)]
        if r != nr:
            out = []
            for c in range(4):
                a = s[4 * c : 4 * c + 4]
                out += [
                    _xt(a[0]) ^ (_xt(a[1]) ^ a[1]) ^ a[2] ^ a[3],
                    a[0] ^ _xt(a[1]) ^ (_xt(a[2]) ^ a[2]) ^ a[3],
                    a[0] ^ a[1] ^ _xt(a[2]) ^ (_xt(a[3]) ^ a[3]),
                    (_xt(a[0]) ^ a[0]) ^ a[1] ^ a[2] ^ _xt(a[3]),
                ]
            s = out
        s = [b ^ k for b, k in zip(s, rk[r])]
    return bytes(s)


# FIPS 197 appendix C known answers.
assert aes_block(_expand_key(bytes(range(16))), bytes.fromhex("00112233445566778899aabbccddeeff")).hex() == "69c4e0d86a7b0430d8cdb78070b4c55a"
assert aes_block(_expand_key(bytes(range(32))), bytes.fromhex("00112233445566778899aabbccddeeff")).hex() == "8ea2b7ca516745bfeafc49904b496089"

# ------------------------------------------------------------------ GCM (SP 800-38D)


def _gmul(x, y):
    z = 0
    v = y
    for i in range(128):
        if (x >> (127 - i)) & 1:
            z ^= v
        v = (v >> 1) ^ (0xE1 << 120) if v & 1 else v >> 1
    return z


def _ghash(h, data):
    y = 0
    for i in range(0, len(data), 16):
        y = _gmul(y ^ int.from_bytes(data[i : i + 16], "big"), h)
    return y


def _pad16(b):
    return b + b"\0" * (-len(b) % 16)


def _gcm_crypt(key, nonce, data, aad, decrypt, tag_in=None):
    rk = _expand_key(key)
    h = int.from_bytes(aes_block(rk, bytes(16)), "big")
    j0 = nonce + b"\0\0\0\1"
    out = bytearray()
    ctr = int.from_bytes(j0[12:], "big")
    for i in range(0, len(data), 16):
        ctr = (ctr + 1) & 0xFFFFFFFF
        ks = aes_block(rk, nonce + ctr.to_bytes(4, "big"))
        out += bytes(a ^ b for a, b in zip(data[i : i + 16], ks))
    ct = data if decrypt else bytes(out)
    s = _ghash(h, _pad16(aad) + _pad16(ct) + (8 * len(aad)).to_bytes(8, "big") + (8 * len(ct)).to_bytes(8, "big"))
    tag = (s ^ int.from_bytes(aes_block(rk, j0), "big")).to_bytes(16, "big")
    if decrypt:
        if not hmac.compare_digest(tag, tag_in):
            raise Fail("record tag does not verify")
        return bytes(out)
    return bytes(out) + tag


# Test case 4 of the GCM specification (McGrew and Viega), 128-bit key, with AAD.
_k = bytes.fromhex("feffe9928665731c6d6a8f9467308308")
_iv = bytes.fromhex("cafebabefacedbaddecaf888")
_p = bytes.fromhex("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39")
_a = bytes.fromhex("feedfacedeadbeeffeedfacedeadbeefabaddad2")


class Fail(Exception):
    pass


assert _gcm_crypt(_k, _iv, _p, _a, False)[-16:].hex() == "5bc94fbc3221a5db94fae95ae7121a47"

# --------------------------------------------------- elliptic curves (SEC 1), affine, slow


class Curve:
    def __init__(self, p, a, b, gx, gy, n, size):
        self.p, self.a, self.b, self.g, self.n, self.size = p, a, b, (gx, gy), n, size
        assert self.on_curve(self.g)

    def on_curve(self, pt):
        if pt is None:
            return False
        x, y = pt
        return 0 <= x < self.p and 0 <= y < self.p and (y * y - (x * x * x + self.a * x + self.b)) % self.p == 0

    def add(self, p1, p2):
        if p1 is None:
            return p2
        if p2 is None:
            return p1
        (x1, y1), (x2, y2) = p1, p2
        if x1 == x2:
            if (y1 + y2) % self.p == 0:
                return None
            l = (3 * x1 * x1 + self.a) * pow(2 * y1, -1, self.p) % self.p
        else:
            l = (y2 - y1) * pow(x2 - x1, -1, self.p) % self.p
        x3 = (l * l - x1 - x2) % self.p
        return (x3, (l * (x1 - x3) - y1) % self.p)

    def mul(self, k, pt):
        r = None
        while k:
            if k & 1:
                r = self.add(r, pt)
            pt = self.add(pt, pt)
            k >>= 1
        return r

    def encode(self, pt):
        return b"\x04" + pt[0].to_bytes(self.size, "big") + pt[1].to_bytes(self.size, "big")

    def decode(self, b):
        if len(b) != 1 + 2 * self.size or b[0] != 4:
            raise Fail("bad point encoding")
        pt = (int.from_bytes(b[1 : 1 + self.size], "big"), int.from_bytes(b[1 + self.size :], "big"))
        if not self.on_curve(pt):
            raise Fail("point is not on the curve")
        return pt

    def bits2int(self, digest):
        z = int.from_bytes(digest, "big")
        extra = 8 * len(digest) - self.n.bit_length()
        return z >> extra if extra > 0 else z

    def sign(self, d, digest):
        z = self.bits2int(digest)
        while True:
            k = int.from_bytes(os.urandom(self.size + 8), "big") % (self.n - 1) + 1
            r = self.mul(k, self.g)[0] % self.n
            s = pow(k, -1, self.n) * (z + r * d) % self.n
            if r and s:
                return der_sig(r, s)

    def verify(self, pub, digest, sig_der):
        r, s = parse_der_sig(sig_der)
        if not (0 < r < self.n and 0 < s < self.n):
            return False
        z = self.bits2int(digest)
        w = pow(s, -1, self.n)
        pt = self.add(self.mul(z * w % self.n, self.g), self.mul(r * w % self.n, pub))
        return pt is not None and pt[0] % self.n == r


def _int_der(v):
    b = v.to_bytes((v.bit_length() + 8) // 8, "big")
    return b"\x02" + _der_len(len(b)) + b


def _der_len(n):
    return bytes([n]) if n < 128 else bytes([0x81, n]) if n < 256 else bytes([0x82, n >> 8, n & 255])


def der_sig(r, s):
    body = _int_der(r) + _int_der(s)
    return b"\x30" + _der_len(len(body)) + body


def parse_der_sig(b):
    def length(i):
        if b[i] < 128:
            return b[i], i + 1
        n = b[i] & 0x7F
        return int.from_bytes(b[i + 1 : i + 1 + n], "big"), i + 1 + n

    assert b[0] == 0x30
    total, i = length(1)
    assert i + total == len(b), "trailing bytes after the signature"
    out = []
    for _ in range(2):
        assert b[i] == 2
        n, i = length(i + 1)
        out.append(int.from_bytes(b[i : i + n], "big"))
        i += n
    assert i == len(b)
    return out


P256 = Curve(
    0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF,
    0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFC,
    0x5AC635D8AA3A93E7B3EBBD55769886BC651D06B0CC53B0F63BCE3C3E27D2604B,
    0x6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296,
    0x4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5,
    0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551,
    32,
)
# From `openssl ecparam -name brainpoolP320r1 -param_enc explicit -text -noout`.
BP320 = Curve(
    int("d35e472036bc4fb7e13c785ed201e065f98fcfa6f6f40def4f92b9ec7893ec28fcd412b1f1b32e27", 16),
    int("3ee30b568fbab0f883ccebd46d3f3bb8a2a73513f5eb79da66190eb085ffa9f492f375a97d860eb4", 16),
    int("520883949dfdbc42d3ad198640688a6fe13f41349554b49acc31dccd884539816f5eb4ac8fb1f1a6", 16),
    int("43bd7e9afb53d8b85289bcc48ee5bfe6f20137d10a087eb6e7871e2a10a599c710af8d0d39e20611", 16),
    int("14fdd05545ec1cc8ab4093247f77275e0743ffed117182eaa9c77877aaac6ac7d35245d1692e8ee1", 16),
    int("d35e472036bc4fb7e13c785ed201e065f98fcfa5b68f12a32d482ec7ee8658e98691555b44c59311", 16),
    40,
)

# ---------------------------------------------------------------------------- TLS helpers


def prf(hashname, secret, label, seed, n):
    h = getattr(hashlib, hashname)
    seed = label + seed
    out, a = b"", seed
    while len(out) < n:
        a = hmac.new(secret, a, h).digest()
        out += hmac.new(secret, a + seed, h).digest()
    return out[:n]


def u16(v):
    return v.to_bytes(2, "big")


def u24(v):
    return v.to_bytes(3, "big")


def vec8(b):
    return bytes([len(b)]) + b


def vec16(b):
    return u16(len(b)) + b


def vec24(b):
    return u24(len(b)) + b


def hs(t, body):
    return bytes([t]) + u24(len(body)) + body


def pem_der(path):
    text = open(path).read()
    b64 = "".join(l for l in text.splitlines() if l and not l.startswith("-----") and ":" not in l)
    return base64.b64decode(b64)


def sec1_private_scalar(der):
    # ECPrivateKey ::= SEQUENCE { version INTEGER (1), privateKey OCTET STRING, ... }
    assert der[0] == 0x30
    i = 2 if der[1] < 128 else 2 + (der[1] & 0x7F)
    assert der[i : i + 3] == b"\x02\x01\x01" and der[i + 3] == 0x04
    n = der[i + 4]
    return int.from_bytes(der[i + 5 : i + 5 + n], "big")


class Peer:
    def __init__(self, conn):
        self.c = conn
        self.buf = b""
        self.records = []  # (type, version, length) of every record read, for the report

    def exact(self, n):
        while len(self.buf) < n:
            d = self.c.recv(65536)
            if not d:
                raise Fail("the client closed the connection")
            self.buf += d
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def record(self):
        h = self.exact(5)
        body = self.exact(int.from_bytes(h[3:5], "big"))
        self.records.append((h[0], int.from_bytes(h[1:3], "big"), len(body)))
        return h[0], int.from_bytes(h[1:3], "big"), body


class Session:
    def __init__(self, args, conn):
        self.args = args
        self.p = Peer(conn)
        self.c = conn
        self.transcript = b""
        self.hashname = "sha256" if args.suite == "c02b" else "sha384"
        self.keylen = 16 if args.suite == "c02b" else 32
        self.hs_buf = b""
        self.wkey = self.rkey = None
        self.wseq = self.rseq = 0

    # ---- plaintext handshake messages
    def next_hs(self, expect_type=None, record_version=0x0303):
        while len(self.hs_buf) < 4 or len(self.hs_buf) < 4 + int.from_bytes(self.hs_buf[1:4], "big"):
            t, v, body = self.p.record()
            if t != 22:
                raise Fail(f"expected a handshake record, got type {t}")
            if v != record_version:
                raise Fail(f"handshake record version 0x{v:04x}, wanted 0x{record_version:04x}")
            self.hs_buf += body
        n = 4 + int.from_bytes(self.hs_buf[1:4], "big")
        msg, self.hs_buf = self.hs_buf[:n], self.hs_buf[n:]
        self.transcript += msg
        if expect_type is not None and msg[0] != expect_type:
            raise Fail(f"expected handshake type {expect_type}, got {msg[0]}")
        return msg

    def send_plain(self, ctype, data):
        self.c.sendall(bytes([ctype]) + u16(0x0303) + vec16(data))

    # ---- encrypted records
    def seal(self, ctype, pt):
        explicit = self.wseq.to_bytes(8, "big")
        aad = explicit + bytes([ctype]) + u16(0x0303) + u16(len(pt))
        ct = _gcm_crypt(self.wkey, self.wiv + explicit, pt, aad, False)
        self.wseq += 1
        self.send_plain(ctype, explicit + ct)

    def open(self):
        t, v, body = self.p.record()
        if v != 0x0303:
            raise Fail(f"encrypted record with version 0x{v:04x}")
        if len(body) < 24:
            raise Fail("encrypted record too short")
        explicit = body[:8]
        if int.from_bytes(explicit, "big") != self.rseq and not self.args.any_first_version:
            raise Fail(f"explicit nonce {explicit.hex()} is not the sequence number {self.rseq}")
        ct, tag = body[8:-16], body[-16:]
        aad = self.rseq.to_bytes(8, "big") + bytes([t]) + u16(0x0303) + u16(len(ct))
        pt = _gcm_crypt(self.rkey, self.riv + explicit, ct, aad, True, tag)
        self.rseq += 1
        return t, pt

    # ---- the handshake
    def run(self):
        a = self.args
        # ClientHello
        t, v, body = self.p.record()
        want_v = 0x0301 if a.profile == "app" else 0x0303
        if t != 22 or (v != want_v and not (self.args.any_first_version and v in (0x0301, 0x0303))):
            raise Fail(f"first record type {t} version 0x{v:04x}, wanted handshake 0x{want_v:04x}")
        self.hs_buf = body
        ch = self.next_hs(1)
        if self.hs_buf:
            raise Fail("data after the ClientHello in its record")
        b = ch[4:]
        assert b[:2] == b"\x03\x03", "client_version"
        client_random = b[2:34]
        i = 34
        sid = b[i]
        i += 1 + sid
        nsuites = int.from_bytes(b[i : i + 2], "big")
        suites = [int.from_bytes(b[i + 2 + j : i + 4 + j], "big") for j in range(0, nsuites, 2)]
        i += 2 + nsuites
        assert b[i : i + 2] == b"\x01\x00", "compression"
        i += 2
        extlen = int.from_bytes(b[i : i + 2], "big")
        exts = {}
        j = i + 2
        assert j + extlen == len(b), "extension block does not end the ClientHello"
        while j < len(b):
            et, el = int.from_bytes(b[j : j + 2], "big"), int.from_bytes(b[j + 2 : j + 4], "big")
            exts[et] = b[j + 4 : j + 4 + el]
            j += 4 + el
        assert j == len(b)
        want = 0xC02B if a.suite == "c02b" else 0xC02C
        if want not in suites:
            raise Fail("suite not offered")
        print("CLIENT_HELLO_SUITES", len(suites), "EXTENSIONS", " ".join(f"{e:04x}" for e in exts), flush=True)
        print("CLIENT_HELLO", ch.hex(), flush=True)
        ems = a.ems and 0x0017 in exts

        curve = BP320 if a.profile == "app" else P256
        group = 29 if a.profile == "app" else 23
        # ServerHello
        server_random = os.urandom(32)
        sh_ext = b""
        if 0xFF01 in exts or 0x00FF in suites:
            sh_ext += u16(0xFF01) + vec16(b"\x00")
        if 0x000B in exts:
            sh_ext += u16(0x000B) + vec16(vec8(b"\x00\x01\x02"))
        if ems:
            sh_ext += u16(0x0017) + vec16(b"")
        sh = hs(2, b"\x03\x03" + server_random + b"\x00" + u16(want) + b"\x00" + vec16(sh_ext))
        # Certificate
        cert_der = pem_der(a.cert)
        certs = b"".join(vec24(cert_der) for _ in range(1 + a.extra_certs))
        cert_msg = hs(11, vec24(certs))
        # ServerKeyExchange
        eph = int.from_bytes(os.urandom(curve.size + 8), "big") % (curve.n - 1) + 1
        point = curve.encode(curve.mul(eph, curve.g))
        params = b"\x03" + u16(group) + vec8(point)
        hid = {"sha1": 2, "sha224": 3, "sha256": 4, "sha384": 5, "sha512": 6}[a.hash]
        digest = getattr(hashlib, a.hash)(client_random + server_random + params).digest()
        d = sec1_private_scalar(pem_der(a.key))
        sig = (P256 if a.sigcurve == "p256" else BP320).sign(d, digest)
        ske = hs(12, params + bytes([hid, 3]) + vec16(sig))
        msgs = [sh, cert_msg, ske]
        if a.client_cert:
            msgs.append(hs(13, vec8(b"\x40") + vec16(u16(0x0403) + u16(0x0503)) + vec16(b"")))
        msgs.append(hs(14, b""))
        self.transcript += b"".join(msgs)
        if a.split:
            for m in msgs:
                self.send_plain(22, m)
        else:
            self.send_plain(22, b"".join(msgs))

        # The client's flight
        self.records_before = len(self.p.records)
        if a.client_cert:
            m = self.next_hs(11)
            lst = m[4:]
            total = int.from_bytes(lst[:3], "big")
            assert total == len(lst) - 3
            n = int.from_bytes(lst[3:6], "big")
            assert n == total - 3, "client certificate list holds one certificate"
            client_cert = lst[6 : 6 + n]
        m = self.next_hs(16)
        cke_body = m[4:]
        assert cke_body[0] == len(cke_body) - 1, "ClientKeyExchange length byte"
        client_point = curve.decode(cke_body[1:])
        transcript_through_cke = self.transcript
        if a.client_cert:
            m = self.next_hs(15)
            cv = m[4:]
            assert cv[:2] == b"\x04\x03", f"CertificateVerify algorithm {cv[:2].hex()}"
            assert int.from_bytes(cv[2:4], "big") == len(cv) - 4, "CertificateVerify signature length"
            pat = b"\x03\x52\x00\x04"
            assert client_cert.count(pat) == 1
            at = client_cert.index(pat) + 3
            pub = BP320.decode(client_cert[at : at + 81])
            if not BP320.verify(pub, hashlib.sha256(transcript_through_cke).digest(), cv[4:]):
                raise Fail("CertificateVerify does not verify over SHA-256(transcript through ClientKeyExchange)")
            print("CERTIFICATE_VERIFY_OK", flush=True)
        if self.hs_buf:
            raise Fail("handshake bytes left after the client flight")
        flight_records = self.p.records[self.records_before :]
        pms = curve.mul(eph, client_point)[0].to_bytes(curve.size, "big")
        if ems:
            sess = getattr(hashlib, self.hashname)(transcript_through_cke).digest()
            master = prf(self.hashname, pms, b"extended master secret", sess, 48)
        else:
            master = prf(self.hashname, pms, b"master secret", client_random + server_random, 48)
        if a.keylog:
            with open(a.keylog, "a") as f:
                f.write(f"CLIENT_RANDOM {client_random.hex()} {master.hex()}\n")
        kb = prf(self.hashname, master, b"key expansion", server_random + client_random, 2 * (self.keylen + 4))
        ckey, skey = kb[: self.keylen], kb[self.keylen : 2 * self.keylen]
        civ, siv = kb[2 * self.keylen : 2 * self.keylen + 4], kb[2 * self.keylen + 4 :]
        self.rkey, self.riv, self.wkey, self.wiv = ckey, civ, skey, siv

        t, v, body = self.p.record()
        if (t, v, body) != (20, 0x0303, b"\x01"):
            raise Fail(f"ChangeCipherSpec record is {t} {v:04x} {body.hex()}")
        t, fin = self.open()
        if t != 22 or fin[0] != 20 or fin[1:4] != b"\x00\x00\x0c" or len(fin) != 16:
            raise Fail("client Finished malformed")
        want_v = prf(self.hashname, master, b"client finished", getattr(hashlib, self.hashname)(self.transcript).digest(), 12)
        if not hmac.compare_digest(fin[4:], want_v):
            raise Fail("client Finished verify_data is wrong")
        self.transcript += fin
        print("CLIENT_FINISHED_OK", flush=True)
        print("FLIGHT_RECORDS", " ".join(f"{t}/{v:04x}/{n}" for t, v, n in self.p.records[1:]), flush=True)

        self.send_plain(20, b"\x01")
        sv = prf(self.hashname, master, b"server finished", getattr(hashlib, self.hashname)(self.transcript).digest(), 12)
        self.seal(22, hs(20, sv))
        # Echo until close_notify
        while True:
            t, pt = self.open()
            if t == 23:
                for k in range(0, len(pt), 16384):
                    self.seal(23, pt[k : k + 16384])
                if self.args.any_first_version:  # openssl s_client: stop after the first line
                    break
            elif t == 21:
                if pt != b"\x01\x00":
                    raise Fail(f"alert {pt.hex()}")
                self.seal(21, b"\x01\x00")
                break
            else:
                raise Fail(f"record type {t} in the data phase")
        print("OK", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--profile", choices=["app", "control"], required=True)
    ap.add_argument("--suite", choices=["c02b", "c02c"], default="c02b")
    ap.add_argument("--ems", action="store_true")
    ap.add_argument("--client-cert", action="store_true")
    ap.add_argument("--hash", default="sha256", choices=["sha1", "sha224", "sha256", "sha384", "sha512"])
    ap.add_argument("--split", action="store_true", help="one record per server handshake message")
    ap.add_argument("--extra-certs", type=int, default=0)
    here = os.path.dirname(os.path.abspath(__file__))
    ap.add_argument("--cert", default=os.path.join(here, "..", "openssl_explicit_cert.pem"))
    ap.add_argument("--key", default=os.path.join(here, "..", "openssl_explicit_key.pem"))
    ap.add_argument("--keylog")
    ap.add_argument("--any-first-version", action="store_true", help="for openssl s_client, which sends 0x0301")
    ap.add_argument("--sigcurve", choices=["bp320", "p256"], default="bp320", help="curve of the certificate key (p256: to be used with openssl s_client)")
    args = ap.parse_args()
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    print("PORT", srv.getsockname()[1], flush=True)
    conn, _ = srv.accept()
    conn.settimeout(120)
    try:
        Session(args, conn).run()
    except (Fail, AssertionError) as e:
        print("FAIL", e, flush=True)
        sys.exit(1)


if __name__ == "__main__":
    main()
