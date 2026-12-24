$ErrorActionPreference = 'Stop'
foreach ($linkage in @('static', 'shared')) {
  $shared = if ($linkage -eq 'shared') { 'ON' } else { 'OFF' }
  $build = "c/build-$linkage"
  cmake -S c -B $build -G Ninja `
    -DCMAKE_BUILD_TYPE=Release `
    -DPython3_EXECUTABLE="$((Get-Command python).Source)" `
    -DCMAKE_TOOLCHAIN_FILE="$env:VCPKG_INSTALLATION_ROOT/scripts/buildsystems/vcpkg.cmake" `
    "-DVCPKG_TARGET_TRIPLET=$env:VCPKG_TRIPLET" `
    "-DBUILD_SHARED_LIBS=$shared" -DGOTEL_BUILD_TESTS=ON -DGOTEL_WITH_SQLITE=ON -DGOTEL_WITH_GRPC=ON -DSEQUEL_BUILD_CXX=OFF
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  cmake --build $build --parallel 4
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  ctest --test-dir $build --output-on-failure --parallel 4
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  python scripts/package_release.py c `
    --tag $env:RELEASE_TAG `
    --build $build `
    --otlp-source "$build/.deps-cache/otlp_c-src" `
    --nghttp2-source "$build/.deps-cache/gotel_nghttp2-src" `
    --expected-arch $env:PACKAGE_ARCH `
    --linkage $linkage --output $env:PACKAGE_OUTPUT
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
