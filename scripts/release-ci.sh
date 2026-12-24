#!/usr/bin/env bash
set -euo pipefail
while (($#)); do
  case "$1" in
    --os) os=$2; shift 2 ;;
    --arch) arch=$2; shift 2 ;;
    --output) output=$2; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done
: "${os:?}" "${arch:?}" "${output:?}" "${RELEASE_TAG:?}"
pkg_arch=$arch
[[ "$arch" == x86_64 ]] && pkg_arch=x64
mkdir -p "$output"
if [[ "$os" == windows ]]; then
  export PACKAGE_ARCH="$pkg_arch" PACKAGE_OUTPUT="$(cygpath -w "$output")"
  if [[ "$arch" == arm64 ]]; then export VCPKG_TRIPLET=arm64-windows; else export VCPKG_TRIPLET=x64-windows; fi
  pwsh -File scripts/release-ci-windows.ps1
  exit $?
fi
osx_args=()
compiler=clang-23
cxx_compiler=clang++-23
if [[ "$os" == macos ]]; then
  compiler="$(brew --prefix llvm)/bin/clang"
  cxx_compiler="$(brew --prefix llvm)/bin/clang++"
  export SQLite3_ROOT="$(brew --prefix sqlite)"
  export OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"
  osx_args=(-DCMAKE_OSX_DEPLOYMENT_TARGET=14.0)
fi
for linkage in static shared; do
  shared=OFF
  if [[ "$linkage" == shared ]]; then shared=ON; fi
  cmake -S c -B "c/build-$linkage" -G Ninja \
    -DCMAKE_C_COMPILER="$compiler" -DCMAKE_CXX_COMPILER="$cxx_compiler" -DCMAKE_BUILD_TYPE=Release \
    -DPython3_EXECUTABLE="$(command -v python)" \
    -DCMAKE_C_EXTENSIONS=OFF -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DBUILD_SHARED_LIBS="$shared" \
    -DGOTEL_BUILD_TESTS=ON -DGOTEL_WITH_SQLITE=ON -DGOTEL_WITH_GRPC=ON -DSEQUEL_BUILD_CXX=OFF "${osx_args[@]}"
  cmake --build "c/build-$linkage" --parallel 4
  ctest --test-dir "c/build-$linkage" --output-on-failure --parallel 4
  python scripts/package_release.py c \
    --tag "$RELEASE_TAG" \
    --build "c/build-$linkage" \
    --otlp-source "c/build-$linkage/.deps-cache/otlp_c-src" \
    --nghttp2-source "c/build-$linkage/.deps-cache/gotel_nghttp2-src" \
    --expected-arch "$pkg_arch" \
    --linkage "$linkage" --output "$output"
done
