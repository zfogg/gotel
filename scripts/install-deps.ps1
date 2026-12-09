$ErrorActionPreference = 'Stop'

foreach ($tool in @('cmake', 'ninja', 'python')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "Required Windows build tool not found: $tool"
    }
}

Write-Host 'CMake, Ninja, and Python are available.'

python -m pip install -r c/tests/requirements-grpc.txt
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$triplet = if ($env:RELEASE_ARCH -eq 'arm64') { 'arm64-windows' } else { 'x64-windows' }
vcpkg install "openssl:$triplet" "sqlite3:$triplet" "pcre2:$triplet" "utf8proc:$triplet"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
