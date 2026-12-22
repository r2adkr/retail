#!/usr/bin/env bash
# Builds the Android app, unsigned: build.sh OUT.apk
#
# Needs the Android SDK (ANDROID_HOME) with a platform, build-tools and an NDK,
# a JDK, and the Rust targets below. No Gradle: the app is a few Java files on
# the system's own classes, so the SDK's programs are enough. sign.sh signs it.
set -euo pipefail

out=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
cd "$(dirname "$0")"
here=$PWD
root=$(cd ../.. && pwd)
abis=${ABIS:-arm64-v8a x86_64}
min=29
target=35

newest() { printf '%s\n' "$@" | sort -V | tail -1; }
sdk=${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}
tools=$(newest "$sdk"/build-tools/[0-9]*)
ndk=${ANDROID_NDK_HOME:-$(newest "$sdk"/ndk/*)}
jar=$sdk/platforms/android-$target/android.jar
[ -f "$jar" ] || jar=$(newest "$sdk"/platforms/android-*/android.jar)
bin=$(echo "$ndk"/toolchains/llvm/prebuilt/*/bin)
echo "SDK $tools, $jar, NDK $ndk"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
IFS=. read -r major minor patch <<< "${version%%-*}"
code=$((major * 1000000 + minor * 1000 + patch))

work=$root/target/android
rm -rf "$work"
mkdir -p "$work/classes" "$work/gen" "$work/dex" "$work/apk/lib"

for abi in $abis; do
  case $abi in
    arm64-v8a) triple=aarch64-linux-android ;;
    x86_64) triple=x86_64-linux-android ;;
    *) echo "unknown ABI $abi"; exit 1 ;;
  esac
  name=${triple//-/_}
  upper=$(echo "$name" | tr '[:lower:]' '[:upper:]')
  export "CC_$name=$bin/${triple}${min}-clang" "AR_$name=$bin/llvm-ar"
  export "CARGO_TARGET_${upper}_LINKER=$bin/${triple}${min}-clang"
  # Newer phones have 16 KiB memory pages
  export "CARGO_TARGET_${upper}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384"
  (cd "$root" && cargo rustc --release --locked -p retail-android --lib --crate-type cdylib --target "$triple")
  mkdir -p "$work/apk/lib/$abi"
  "$bin/llvm-strip" --strip-unneeded -o "$work/apk/lib/$abi/libretail.so" \
    "$root/target/$triple/release/libretail.so"
done

"$tools/aapt2" compile --dir app/res -o "$work/res.zip"
"$tools/aapt2" link -o "$work/app.apk" -I "$jar" --manifest app/AndroidManifest.xml \
  --java "$work/gen" --min-sdk-version $min --target-sdk-version $target \
  --version-code "$code" --version-name "$version" "$work/res.zip"
find app/java "$work/gen" -name '*.java' -print0 |
  xargs -0 javac -Xlint:all,-deprecation,-options,-serial,-processing -Werror \
    -source 17 -target 17 -encoding UTF-8 -classpath "$jar" -d "$work/classes"
find "$work/classes" -name '*.class' -print0 |
  xargs -0 "$tools/d8" --release --min-api $min --lib "$jar" --output "$work/dex"

cp "$work/dex/classes.dex" "$work/apk/"
(cd "$work/apk" && zip -qr -X "$work/app.apk" classes.dex lib)
"$tools/zipalign" -f -p 4 "$work/app.apk" "$out"
ls -l "$out"
cd "$here"
