#!/usr/bin/env bash
# Signs an APK: sign.sh KEY.pem IN.apk OUT.apk
#
# Android takes an update only from the key that signed the installed app. That
# key comes from the release signing key (key.py), so there is no second secret
# to keep: the same KEY.pem always gives the same app key.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
sdk=${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}
tools=$(printf '%s\n' "$sdk"/build-tools/[0-9]* | sort -V | tail -1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
umask 077
openssl pkey -in "$1" -outform DER | python3 -I "$here/key.py" "$work/key.pk8" "$work/cert.der"
openssl x509 -inform DER -in "$work/cert.der" -out "$work/cert.pem"
"$tools/apksigner" sign --key "$work/key.pk8" --cert "$work/cert.pem" --out "$3" "$2"
rm -f "$3.idsig"
"$tools/apksigner" verify --verbose --print-certs "$3" | grep -E 'Verified using v[23]|certificate (DN|SHA-256)'
