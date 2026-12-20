#!/usr/bin/env python3
"""Creates tests/fixtures/curve_oracle.json: OpenSSL as an independent oracle for the curve code.

Run from the crate folder (crates/danfoss-link):  python tests/fixtures/make_curve_oracle.py
Needs: the `openssl` command line tool (3.x), cargo. Uses no network and no Python packages.
The keys are throwaway test keys, generated here; they protect nothing.

What it does (every step is an openssl command line, shown in tests/fixtures/README.md):
  1. makes 6 key pairs                 (openssl ecparam -genkey, openssl ec -text)
  2. makes 7 ECDH results              (openssl pkeyutl -derive)
  3. makes 12 signatures with openssl  (openssl dgst -sha256/-sha384 -sign)
  4. makes 6 signatures with OUR code  (cargo run --example sign_fixture), and
       - lets openssl verify each one  (openssl dgst -verify)
       - recomputes each one with a separate pure-Python RFC 6979 implementation below, and
         refuses to continue unless all three agree.
"""
import hashlib, hmac, json, os, subprocess, sys, tempfile, random

HERE = os.path.dirname(os.path.abspath(__file__))
CRATE = os.path.dirname(os.path.dirname(HERE))
P = 0xd35e472036bc4fb7e13c785ed201e065f98fcfa6f6f40def4f92b9ec7893ec28fcd412b1f1b32e27
A = 0x3ee30b568fbab0f883ccebd46d3f3bb8a2a73513f5eb79da66190eb085ffa9f492f375a97d860eb4
B = 0x520883949dfdbc42d3ad198640688a6fe13f41349554b49acc31dccd884539816f5eb4ac8fb1f1a6
GX = 0x43bd7e9afb53d8b85289bcc48ee5bfe6f20137d10a087eb6e7871e2a10a599c710af8d0d39e20611
GY = 0x14fdd05545ec1cc8ab4093247f77275e0743ffed117182eaa9c77877aaac6ac7d35245d1692e8ee1
N = 0xd35e472036bc4fb7e13c785ed201e065f98fcfa5b68f12a32d482ec7ee8658e98691555b44c59311

def run(*args, **kw):
    return subprocess.run(args, check=True, capture_output=True, **kw).stdout

# ---- a small independent implementation (affine points, slow but simple) ----
def padd(p, q):
    if p is None: return q
    if q is None: return p
    if p[0] == q[0] and (p[1] + q[1]) % P == 0: return None
    if p == q: l = (3 * p[0] * p[0] + A) * pow(2 * p[1], -1, P) % P
    else: l = (q[1] - p[1]) * pow(q[0] - p[0], -1, P) % P
    x = (l * l - p[0] - q[0]) % P
    return (x, (l * (p[0] - x) - p[1]) % P)

def pmul(k, p):
    r = None
    while k:
        if k & 1: r = padd(r, p)
        p = padd(p, p); k >>= 1
    return r

G = (GX, GY)
assert (GY * GY - (GX ** 3 + A * GX + B)) % P == 0 and pmul(N, G) is None

def der_int(v):
    b = v.to_bytes((v.bit_length() + 8) // 8, 'big')
    return b'\x02' + bytes([len(b)]) + b

def der_sig(r, s):
    body = der_int(r) + der_int(s)
    assert len(body) < 128
    return b'\x30' + bytes([len(body)]) + body

def rfc6979_k(x, h1, hashfn):
    qlen, rlen, hlen = N.bit_length(), (N.bit_length() + 7) // 8, hashfn().digest_size
    def bits2int(b):
        i = int.from_bytes(b, 'big'); blen = len(b) * 8
        return i >> (blen - qlen) if blen > qlen else i
    xo = x.to_bytes(rlen, 'big'); ho = (bits2int(h1) % N).to_bytes(rlen, 'big')
    V, K = b'\x01' * hlen, b'\x00' * hlen
    mac = lambda k, d: hmac.new(k, d, hashfn).digest()
    K = mac(K, V + b'\x00' + xo + ho); V = mac(K, V)
    K = mac(K, V + b'\x01' + xo + ho); V = mac(K, V)
    while True:
        T = b''
        while len(T) * 8 < qlen:
            V = mac(K, V); T += V
        k = bits2int(T)
        if 1 <= k < N: return k
        K = mac(K, V + b'\x00'); V = mac(K, V)

def py_sign(x, hashfn, msg):
    h1 = hashfn(msg).digest()
    k = rfc6979_k(x, h1, hashfn)
    r = pmul(k, G)[0] % N
    qlen = N.bit_length()
    z = int.from_bytes(h1, 'big'); z = z >> (len(h1) * 8 - qlen) if len(h1) * 8 > qlen else z
    s = pow(k, -1, N) * (z + r * x) % N
    return der_sig(r, s)

# ---- openssl helpers ----
def hexbytes(block):
    return bytes.fromhex(''.join(block.split()).replace(':', ''))

def parse_ec_text(text):
    priv, pub, cur = '', '', None
    for line in text.splitlines():
        if line.startswith('priv:'): cur = 'priv'
        elif line.startswith('pub:'): cur = 'pub'
        elif line.startswith(' ') and cur: 
            if cur == 'priv': priv += line.strip()
            else: pub += line.strip()
        else: cur = None
    return int.from_bytes(hexbytes(priv), 'big'), hexbytes(pub)

def main():
    rnd = random.Random(20260101)   # only for choosing test messages
    work = tempfile.mkdtemp(prefix='bp320-oracle-')
    p = lambda name: os.path.join(work, name)
    keys = []
    for i in range(6):
        run('openssl', 'ecparam', '-name', 'brainpoolP320r1', '-genkey', '-noout', '-out', p(f'k{i}.pem'))
        run('openssl', 'ec', '-in', p(f'k{i}.pem'), '-pubout', '-out', p(f'pub{i}.pem'))
        d, q = parse_ec_text(run('openssl', 'ec', '-in', p(f'k{i}.pem'), '-text', '-noout').decode())
        assert len(q) == 81 and q[0] == 4
        assert pmul(d, G) == (int.from_bytes(q[1:41], 'big'), int.from_bytes(q[41:], 'big'))
        keys.append({'private': f'{d:080x}', 'public': q.hex()})
    ecdh = []
    for i, j in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 0), (0, 2)]:
        out = run('openssl', 'pkeyutl', '-derive', '-inkey', p(f'k{i}.pem'), '-peerkey', p(f'pub{j}.pem'))
        assert len(out) == 40
        ecdh.append({'private_of': i, 'public_of': j, 'shared': out.hex()})
    openssl_sigs = []
    for n in range(12):
        i, alg = n % 6, ('sha256', 'sha384')[n // 6]
        msg = bytes(rnd.randrange(256) for _ in range(rnd.choice([0, 1, 5, 32, 100, 300])))
        open(p('msg'), 'wb').write(msg)
        run('openssl', 'dgst', f'-{alg}', '-sign', p(f'k{i}.pem'), '-out', p('sig'), p('msg'))
        sig = open(p('sig'), 'rb').read()
        openssl_sigs.append({'key': i, 'hash': alg, 'message': msg.hex(), 'signature': sig.hex()})
    our_sigs = []
    for n in range(6):
        i, alg = (n * 5) % 6, ('sha256', 'sha384')[n % 2]
        msg = f'our deterministic signature number {n}'.encode()
        d = int(keys[i]['private'], 16)
        ours = run('cargo', 'run', '-q', '--example', 'sign_fixture', '--manifest-path', os.path.join(CRATE, 'Cargo.toml'),
                   '--', keys[i]['private'], alg, msg.hex()).decode().strip()
        py = py_sign(d, getattr(hashlib, alg), msg).hex()
        assert ours == py, f'our code and the independent RFC 6979 implementation disagree for #{n}:\n{ours}\n{py}'
        open(p('msg'), 'wb').write(msg); open(p('osig'), 'wb').write(bytes.fromhex(ours))
        out = run('openssl', 'dgst', f'-{alg}', '-verify', p(f'pub{i}.pem'), '-signature', p('osig'), p('msg'))
        assert b'Verified OK' in out, out
        our_sigs.append({'key': i, 'hash': alg, 'message': msg.hex(), 'signature': ours})
    doc = {'note': 'Made by make_curve_oracle.py with OpenSSL; throwaway test keys.',
           'openssl_version': run('openssl', 'version').decode().strip(),
           'keys': keys, 'ecdh': ecdh, 'openssl_signatures': openssl_sigs, 'our_signatures': our_sigs}
    with open(os.path.join(HERE, 'curve_oracle.json'), 'w') as f:
        json.dump(doc, f, indent=1); f.write('\n')
    print('wrote curve_oracle.json:', len(keys), 'keys,', len(ecdh), 'ecdh,', len(openssl_sigs), 'openssl sigs,', len(our_sigs), 'our sigs')

main()
