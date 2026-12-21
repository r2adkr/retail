#!/bin/sh
# Makes the Ed25519 key pair that signs releases (needs OpenSSL 3, not LibreSSL):
#
#   scripts/release-key.sh release-signing.pem
#
# Then:
#   1. put the printed public key into RELEASE_KEYS in crates/retail-proto/src/lib.rs
#   2. store the whole PEM file as the repository secret RELEASE_SIGNING_KEY
#      (gh secret set RELEASE_SIGNING_KEY < release-signing.pem)
#   3. keep the PEM file offline (a password manager), and delete this copy
#
# The release workflow signs SHA256SUMS with it (SHA256SUMS.sig, 64 raw
# bytes), and daemons install only releases signed by a key they have built in.
set -eu

OUT=${1:?usage: $0 <private key file to write>}
[ -e "$OUT" ] && { echo "$OUT exists; not overwriting it" >&2; exit 1; }
openssl version | grep -q '^OpenSSL [3-9]' || { echo "OpenSSL 3 is needed (found: $(openssl version))" >&2; exit 1; }

umask 077
openssl genpkey -algorithm ed25519 -out "$OUT"
# The DER public key ends with the 32 raw key bytes
PUB=$(openssl pkey -in "$OUT" -pubout -outform DER | tail -c 32 | base64)
echo "private key: $OUT (keep it secret)"
echo "public key:  $PUB"
