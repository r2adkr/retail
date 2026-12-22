"""The app's signing key and certificate, made from the release signing key.

usage: key.py KEY.pk8 CERT.der < ed25519-private-key.der

Android wants an EC or RSA key and compares the whole certificate with the
installed app's, so both must come out the same every time. The key is the
release key's seed through HKDF-SHA256: one-way, so the app's key says nothing
about the release key. The certificate is signed as RFC 6979 says (no random
number), with fixed dates and serial.
"""

import hashlib
import hmac
import sys

# NIST P-256
P = 0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF
N = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551
A = P - 3
G = (
    0x6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296,
    0x4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5,
)


def add(p, q):
    if p is None or q is None:
        return p or q
    (x1, y1), (x2, y2) = p, q
    if x1 == x2:
        if (y1 + y2) % P == 0:
            return None
        s = (3 * x1 * x1 + A) * pow(2 * y1, P - 2, P)
    else:
        s = (y2 - y1) * pow(x2 - x1, P - 2, P)
    x = (s * s - x1 - x2) % P
    return x, (s * (x1 - x) - y1) % P


def mul(k, p):
    r = None
    while k:
        if k & 1:
            r = add(r, p)
        p = add(p, p)
        k >>= 1
    return r


def mac(key, *parts):
    return hmac.new(key, b"".join(parts), hashlib.sha256).digest()


def nonce(d, digest):
    """RFC 6979, 3.2"""
    seed = d.to_bytes(32, "big") + (int.from_bytes(digest, "big") % N).to_bytes(32, "big")
    k, v = b"\0" * 32, b"\1" * 32
    for step in (b"\0", b"\1"):
        k = mac(k, v, step, seed)
        v = mac(k, v)
    while True:
        v = mac(k, v)
        n = int.from_bytes(v, "big")
        if 0 < n < N:
            return n
        k = mac(k, v, b"\0")
        v = mac(k, v)


def sign(d, message):
    digest = hashlib.sha256(message).digest()
    k = nonce(d, digest)
    r = mul(k, G)[0] % N
    s = pow(k, N - 2, N) * (int.from_bytes(digest, "big") + r * d) % N
    return seq(integer(r), integer(s))


def tlv(tag, *parts):
    body = b"".join(parts)
    n = len(body)
    size = bytes([n]) if n < 128 else bytes([0x80 + (n.bit_length() + 7) // 8]) + n.to_bytes(
        (n.bit_length() + 7) // 8, "big"
    )
    return bytes([tag]) + size + body


def seq(*parts):
    return tlv(0x30, *parts)


def integer(n):
    return tlv(0x02, n.to_bytes(n.bit_length() // 8 + 1, "big"))


def bits(b):
    return tlv(0x03, b"\0", b)


EC_KEY = bytes.fromhex("06072a8648ce3d0201")
P256 = bytes.fromhex("06082a8648ce3d030107")
ECDSA_SHA256 = seq(bytes.fromhex("06082a8648ce3d040302"))
COMMON_NAME = bytes.fromhex("0603550403")


def make(seed):
    prk = mac(b"retail android app key v1", seed)
    okm = mac(prk, b"p256\1")
    okm += mac(prk, okm, b"p256\2")
    d = int.from_bytes(okm, "big") % (N - 1) + 1
    x, y = mul(d, G)
    point = b"\4" + x.to_bytes(32, "big") + y.to_bytes(32, "big")
    algorithm = seq(EC_KEY, P256)
    private = seq(
        integer(1), tlv(0x04, d.to_bytes(32, "big")), tlv(0xA1, bits(point))
    )
    key = seq(integer(0), algorithm, tlv(0x04, private))
    name = seq(tlv(0x31, seq(COMMON_NAME, tlv(0x0C, b"retail"))))
    dates = seq(tlv(0x17, b"260101000000Z"), tlv(0x18, b"20760101000000Z"))
    body = seq(
        tlv(0xA0, integer(2)),
        integer(1),
        ECDSA_SHA256,
        name,
        dates,
        name,
        seq(algorithm, bits(point)),
    )
    return key, seq(body, ECDSA_SHA256, bits(sign(d, body)))


def main():
    der = sys.stdin.buffer.read()
    # PKCS#8 of an Ed25519 key: a fixed start, then the 32-byte seed
    start = bytes.fromhex("302e020100300506032b657004220420")
    if len(der) != 48 or not der.startswith(start):
        sys.exit("not an Ed25519 private key")
    key, cert = make(der[len(start) :])
    for path, data in zip(sys.argv[1:3], (key, cert)):
        with open(path, "wb") as f:
            f.write(data)


if __name__ == "__main__":
    main()
