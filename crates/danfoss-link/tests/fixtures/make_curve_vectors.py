#!/usr/bin/env python3
"""Creates tests/fixtures/curve_vectors.json: more independent answers for the curve code
(the first oracle file is make_curve_oracle.py).

Run from the crate folder (crates/danfoss-link):  python tests/fixtures/make_curve_vectors.py
Needs: the `openssl` command line tool (3.2 or newer, for deterministic ECDSA) and Python 3. No
network, no Python packages. The result does not depend on random numbers except for the three
throwaway signing keys, which are made by openssl and stored in the file.

Every expected value is computed by a small affine-coordinate implementation written here with
Python integers (nothing shared with the Rust code), and where openssl can compute the same
thing it is made to, and the script stops if the two disagree:

  mul_g      k*G for edge and random k (k may be 0, n, above n: the Rust side reduces first)
             public keys of the same k (< n) are also taken from `openssl ec -text`
  mul_p      k*(m*G) for edge and random k, m
  add        P+Q, P+P, P+(-P), for P=a*G, Q=b*G
  ecdh       d and peer m: x of d*(m*G), checked with `openssl pkeyutl -derive`
  reduce     big-endian inputs of 1..40 bytes and their value modulo n
  det_sigs   deterministic (RFC 6979) ECDSA signatures with SHA-256/SHA-384, made by
             `openssl dgst -sign -sigopt nonce-type:1`; the retry case of RFC 6979 (a first
             candidate k that is zero or not below n, which happens for about 17 percent of
             messages on this curve) is included on purpose
  hash_sigs  signatures openssl made over SHA-1, SHA-224, SHA-256, SHA-384, SHA-512 digests, and
             over raw digests of 7, 20, 40, 41 and 64 bytes (`openssl pkeyutl -sign`)
  prehash_sigs  RFC 6979 signatures over digests of lengths 7..64 with a SHA-256 / SHA-384
             nonce, from the Python reference implementation below (openssl cannot do this
             combination); openssl verifies each of them before they are written
"""
import hashlib, hmac, json, os, random, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
P = 0xd35e472036bc4fb7e13c785ed201e065f98fcfa6f6f40def4f92b9ec7893ec28fcd412b1f1b32e27
A = 0x3ee30b568fbab0f883ccebd46d3f3bb8a2a73513f5eb79da66190eb085ffa9f492f375a97d860eb4
B = 0x520883949dfdbc42d3ad198640688a6fe13f41349554b49acc31dccd884539816f5eb4ac8fb1f1a6
GX = 0x43bd7e9afb53d8b85289bcc48ee5bfe6f20137d10a087eb6e7871e2a10a599c710af8d0d39e20611
GY = 0x14fdd05545ec1cc8ab4093247f77275e0743ffed117182eaa9c77877aaac6ac7d35245d1692e8ee1
N = 0xd35e472036bc4fb7e13c785ed201e065f98fcfa5b68f12a32d482ec7ee8658e98691555b44c59311
G = (GX, GY)
OID_DER = bytes.fromhex('06092b240303020801010' + '9')  # 1.3.36.3.3.2.8.1.1.9


def run(*args, check=True):
    r = subprocess.run(args, capture_output=True)
    if check and r.returncode != 0:
        sys.exit(f'{args} failed: {r.stderr.decode()}')
    return r.stdout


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


def neg(p): return None if p is None else (p[0], (-p[1]) % P)
def enc(p): return None if p is None else '04%080x%080x' % p


assert (GY * GY - (GX ** 3 + A * GX + B)) % P == 0 and pmul(N, G) is None
assert pmul(N - 1, G) == neg(G)


def der_len(n):
    return bytes([n]) if n < 128 else bytes([0x81, n])


def tlv(tag, body): return bytes([tag]) + der_len(len(body)) + body


def sec1_der(d):
    """ECPrivateKey with the named curve and no public key (openssl derives it)."""
    return tlv(0x30, tlv(2, b'\x01') + tlv(4, d.to_bytes(40, 'big')) + tlv(0xa0, OID_DER))


def pem_from_scalar(work, name, d):
    open(os.path.join(work, name + '.der'), 'wb').write(sec1_der(d))
    run('openssl', 'ec', '-inform', 'DER', '-in', os.path.join(work, name + '.der'),
        '-out', os.path.join(work, name + '.pem'))
    run('openssl', 'ec', '-in', os.path.join(work, name + '.pem'), '-pubout',
        '-out', os.path.join(work, name + '.pub.pem'))
    text = run('openssl', 'ec', '-in', os.path.join(work, name + '.pem'), '-text', '-noout').decode()
    pub, cur = '', False
    for line in text.splitlines():
        if line.startswith('pub:'): cur = True
        elif line.startswith(' ') and cur: pub += line.strip()
        else: cur = False
    return bytes.fromhex(pub.replace(':', ''))


def der_int(v):
    b = v.to_bytes((v.bit_length() + 8) // 8, 'big')
    return tlv(2, b)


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
    retries = 0
    while True:
        T = b''
        while len(T) * 8 < qlen:
            V = mac(K, V); T += V
        k = bits2int(T)
        if 1 <= k < N: return k, retries
        retries += 1
        K = mac(K, V + b'\x00'); V = mac(K, V)


def py_sign_prehash(x, nonce_hash, h1):
    k, retries = rfc6979_k(x, h1, nonce_hash)
    r = pmul(k, G)[0] % N
    qlen = N.bit_length()
    z = int.from_bytes(h1, 'big'); z = z >> (len(h1) * 8 - qlen) if len(h1) * 8 > qlen else z
    s = pow(k, -1, N) * (z + r * x) % N
    return tlv(0x30, der_int(r) + der_int(s)), retries


def main():
    rnd = random.Random(20261216)
    work = tempfile.mkdtemp(prefix='bp320-vectors-')
    p = lambda n: os.path.join(work, n)
    half = (N - 1) // 2
    edge = [1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 255, 256, 257, 2**64, 2**64 - 1, 2**128 + 1,
            half, half + 1, N - 3, N - 2, N - 1, 2**319, 2**319 - 1, 2**319 + 1, 2**255 + 12345,
            0xd35e472036bc4fb7, int('f' * 80, 16) % N, int('5a' * 40, 16) % N, int('a5' * 40, 16) % N]
    edge = [k for k in edge if 0 < k < N]
    rand = [rnd.randrange(1, N) for _ in range(30)]
    ks = edge + rand

    # ---- mul_g: includes inputs that are 0, n, n+1, 2^320-1 (the Rust side must reduce them)
    mul_g = []
    for k in ks + [0, N, N + 1, 2 * N - 1 if 2 * N - 1 < 2**320 else 2**320 - 1, 2**320 - 1, 2**320 - N]:
        assert k < 2**320
        mul_g.append({'k': '%080x' % k, 'point': enc(pmul(k % N, G))})
    # openssl computes the same public keys (only for 1 <= k < N, which it accepts as keys)
    for k in ks[:40]:
        got = pem_from_scalar(work, 'k', k)
        assert got.hex() == enc(pmul(k, G)), f'openssl and python disagree on k*G for k={k:x}'

    # ---- mul_p
    mul_p = []
    pairs = [(m, k) for m in (1, 2, N - 1, half, 2**319, rnd.randrange(1, N)) for k in (1, 2, 3, N - 1, N - 2, half, rnd.randrange(1, N))]
    pairs += [(rnd.randrange(1, N), rnd.randrange(1, N)) for _ in range(20)]
    for m, k in pairs:
        mul_p.append({'m': '%080x' % m, 'k': '%080x' % k, 'point': enc(pmul(k, pmul(m, G)))})

    # ---- add
    add = []
    mults = [1, 2, 3, N - 1, N - 2, half, half + 1] + [rnd.randrange(1, N) for _ in range(8)]
    for a in mults:
        for b in (1, 2, N - a if a != N else 1, a, rnd.randrange(1, N)):
            b %= N
            if b == 0: b = 1
            P1, Q1 = pmul(a, G), pmul(b, G)
            add.append({'a': '%080x' % a, 'b': '%080x' % b, 'sum': enc(padd(P1, Q1))})
    assert any(x['sum'] is None for x in add), 'the identity case must be present (a + (n-a))'

    # ---- ecdh, with openssl as the second opinion
    ecdh = []
    for d, m in [(1, 1), (1, 2), (2, 1), (N - 1, 5), (7, N - 1), (N - 1, N - 1), (half, half + 1),
                 (2**319, 3), (rnd.randrange(1, N), rnd.randrange(1, N)), (rnd.randrange(1, N), rnd.randrange(1, N)),
                 (rnd.randrange(1, N), rnd.randrange(1, N)), (rnd.randrange(1, N), rnd.randrange(1, N))]:
        pem_from_scalar(work, 'a', d); pem_from_scalar(work, 'b', m)
        shared = run('openssl', 'pkeyutl', '-derive', '-inkey', p('a.pem'), '-peerkey', p('b.pub.pem'))
        expected = pmul(d, pmul(m, G))[0].to_bytes(40, 'big')
        assert shared == expected, f'openssl and python disagree on ecdh d={d:x} m={m:x}'
        ecdh.append({'d': '%080x' % d, 'peer_m': '%080x' % m, 'shared': shared.hex()})

    # ---- reduce
    reduce = []
    specials = [0, 1, N - 1, N, N + 1, N + 12345, 2**320 - 1, 2**320 - N, 2**320 - N - 1, 2**319, 2**319 + N % 2**100]
    for v in specials + [rnd.randrange(0, 2**320) for _ in range(20)]:
        assert v < 2**320
        reduce.append({'input': '%080x' % v, 'expected': '%080x' % (v % N)})
    for nbytes in (1, 2, 8, 20, 32, 39):
        for _ in range(3):
            v = rnd.randrange(0, 2**(8 * nbytes))
            reduce.append({'input': ('%0' + str(2 * nbytes) + 'x') % v, 'expected': '%080x' % (v % N)})

    # ---- signing keys and openssl signatures
    keys = []
    for i in range(3):
        run('openssl', 'ecparam', '-name', 'brainpoolP320r1', '-genkey', '-noout', '-out', p(f's{i}.pem'))
        run('openssl', 'ec', '-in', p(f's{i}.pem'), '-pubout', '-out', p(f's{i}.pub.pem'))
        text = run('openssl', 'ec', '-in', p(f's{i}.pem'), '-text', '-noout').decode()
        priv, pub, cur = '', '', None
        for line in text.splitlines():
            if line.startswith('priv:'): cur = 'priv'
            elif line.startswith('pub:'): cur = 'pub'
            elif line.startswith(' ') and cur:
                if cur == 'priv': priv += line.strip()
                else: pub += line.strip()
            else: cur = None
        d = int.from_bytes(bytes.fromhex(priv.replace(':', '')), 'big')
        q = bytes.fromhex(pub.replace(':', ''))
        assert q.hex() == enc(pmul(d, G))
        keys.append({'private': '%080x' % d, 'public': q.hex()})

    # det_sigs: openssl's deterministic ECDSA, which must equal ours byte for byte
    det_sigs, retry_cases = [], 0
    for i in range(80):
        ki = i % 3
        name = ('sha256', 'sha384')[(i // 3) % 2]
        msg = bytes(rnd.randrange(256) for _ in range(rnd.choice([0, 1, 3, 17, 64, 200])))
        open(p('m'), 'wb').write(msg)
        sig = run('openssl', 'dgst', f'-{name}', '-sign', p(f's{ki}.pem'), '-sigopt', 'nonce-type:1', '-out', p('sig'), p('m'))
        sig = open(p('sig'), 'rb').read()
        py, retries = py_sign_prehash(int(keys[ki]['private'], 16), getattr(hashlib, name), getattr(hashlib, name)(msg).digest())
        assert py == sig, f'openssl RFC 6979 and the Python reference differ (message {msg.hex()}, {name})'
        retry_cases += retries > 0
        det_sigs.append({'key': ki, 'hash': name, 'message': msg.hex(), 'signature': sig.hex(), 'nonce_retries': retries})
    assert retry_cases >= 5, retry_cases

    # hash_sigs: openssl over named digests, and over raw digests of odd lengths
    hash_sigs = []
    for name in ('sha1', 'sha224', 'sha256', 'sha384', 'sha512'):
        for j in range(2):
            ki = (j + len(name)) % 3
            msg = f'message for {name} number {j}'.encode()
            open(p('m'), 'wb').write(msg)
            run('openssl', 'dgst', f'-{name}', '-sign', p(f's{ki}.pem'), '-out', p('sig'), p('m'))
            sig = open(p('sig'), 'rb').read()
            run('openssl', 'dgst', f'-{name}', '-verify', p(f's{ki}.pub.pem'), '-signature', p('sig'), p('m'))
            hash_sigs.append({'key': ki, 'digest': getattr(hashlib, name)(msg).hexdigest(), 'signature': sig.hex(), 'via': name})
    for length in (7, 20, 39, 40, 41, 48, 64):
        for j in range(2):
            ki = (length + j) % 3
            digest = bytes(rnd.randrange(256) for _ in range(length))
            open(p('dg'), 'wb').write(digest)
            run('openssl', 'pkeyutl', '-sign', '-inkey', p(f's{ki}.pem'), '-in', p('dg'), '-out', p('sig'))
            sig = open(p('sig'), 'rb').read()
            hash_sigs.append({'key': ki, 'digest': digest.hex(), 'signature': sig.hex(), 'via': f'raw {length} bytes'})
    # a digest that is all zero and one that is all ones (z = 0; z above n after truncation)
    for digest in (bytes(40), bytes([0xff]) * 40, bytes([0xff]) * 64):
        open(p('dg'), 'wb').write(digest)
        run('openssl', 'pkeyutl', '-sign', '-inkey', p('s0.pem'), '-in', p('dg'), '-out', p('sig'))
        hash_sigs.append({'key': 0, 'digest': digest.hex(), 'signature': open(p('sig'), 'rb').read().hex(), 'via': 'raw edge'})

    # prehash_sigs: Python RFC 6979, openssl verifies (digest lengths the TLS code may meet)
    prehash_sigs = []
    for length in (20, 28, 32, 40, 48, 64):
        for nonce in ('sha256', 'sha384'):
            for j in range(2):
                ki = (length + j) % 3
                digest = bytes(rnd.randrange(256) for _ in range(length))
                sig, _ = py_sign_prehash(int(keys[ki]['private'], 16), getattr(hashlib, nonce), digest)
                open(p('dg'), 'wb').write(digest); open(p('sig'), 'wb').write(sig)
                run('openssl', 'pkeyutl', '-verify', '-pubin', '-inkey', p(f's{ki}.pub.pem'), '-in', p('dg'), '-sigfile', p('sig'))
                prehash_sigs.append({'key': ki, 'nonce_hash': nonce, 'digest': digest.hex(), 'signature': sig.hex()})

    doc = {'note': 'Made by make_curve_vectors.py; expected values from a Python big-integer implementation and OpenSSL. Throwaway test keys.',
           'openssl_version': run('openssl', 'version').decode().strip(),
           'mul_g': mul_g, 'mul_p': mul_p, 'add': add, 'ecdh': ecdh, 'reduce': reduce, 'keys': keys,
           'det_sigs': det_sigs, 'hash_sigs': hash_sigs, 'prehash_sigs': prehash_sigs}
    with open(os.path.join(HERE, 'curve_vectors.json'), 'w', newline='\n') as f:
        json.dump(doc, f, indent=1); f.write('\n')
    print('wrote curve_vectors.json:', {k: len(v) for k, v in doc.items() if isinstance(v, list)}, 'retry cases:', retry_cases)


main()
