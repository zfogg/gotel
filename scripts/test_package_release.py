"""Check the real C release ZIP contract using an existing native build."""

import json
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

from package_release import ROOT, package_c

SUBPROCESS_TIMEOUT_S = 180
CTEST_TIMEOUT_S = 60


def _read_pe_imports(binary: Path) -> list[str]:
    """Return DLL names imported by a Windows PE binary."""
    dumpbin = shutil.which("dumpbin")
    if dumpbin:
        proc = subprocess.run(
            [dumpbin, "/nologo", "/dependents", str(binary)],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        imports: list[str] = []
        in_deps = False
        for line in proc.stdout.splitlines():
            stripped = line.strip()
            if stripped == "Image has the following dependencies:":
                in_deps = True
                continue
            if in_deps:
                if not stripped:
                    if imports:
                        break
                    continue
                if stripped.lower().endswith(".dll"):
                    imports.append(stripped)
        return imports

    readobj = shutil.which("llvm-readobj")
    if readobj:
        proc = subprocess.run(
            [readobj, "--coff-imports", str(binary)],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        return re.findall(r"^\s*Name:\s*(\S+\.dll)\s*$", proc.stdout, re.MULTILINE | re.IGNORECASE)

    objdump = shutil.which("objdump")
    if objdump:
        proc = subprocess.run(
            [objdump, "-p", str(binary)],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        return re.findall(r"^\s*DLL Name:\s*(\S+)\s*$", proc.stdout, re.MULTILINE)

    return ["<no PE inspector available>"]


def _inspect_windows_binaries(consumer: Path, package_root: Path, linkage: str, log_dir: Path) -> None:
    """Print and retain PE DLL import tables for consumer.exe and packaged DLLs."""
    binaries: list[Path] = []
    for candidate in (
        consumer / "consumer.exe",
        consumer / "Debug" / "consumer.exe",
        consumer / "Release" / "consumer.exe",
    ):
        if candidate.is_file():
            binaries.append(candidate)
            break
    if linkage == "shared":
        binaries.extend(sorted((package_root / "lib").glob("*.dll")))

    lines = [
        f"Windows PE import report ({linkage}):",
        f"  consumer dir DLLs: {[p.name for p in sorted(consumer.glob('*.dll'))]}",
        f"  package lib DLLs:  {[p.name for p in sorted((package_root / 'lib').glob('*.dll'))]}",
    ]
    for binary in binaries:
        deps = _read_pe_imports(binary)
        lines.append(f"  {binary.name}: {', '.join(deps)}")

    report = "\n".join(lines) + "\n"
    print(report, end="", flush=True)
    log_dir.mkdir(parents=True, exist_ok=True)
    (log_dir / f"{linkage}-dll-imports.txt").write_text(report, encoding="utf-8")


def check(build: Path, linkage: str) -> None:
    cache = {}
    for line in (build / "CMakeCache.txt").read_text(encoding="utf-8").splitlines():
        if "=" in line and not line.startswith(("#", "//")):
            key, value = line.split("=", 1)
            cache[key.split(":", 1)[0]] = value
    tag = "v" + json.loads((ROOT / "package.json").read_text(encoding="utf-8"))["version"]
    log_dir = build / "package-test-logs"
    with tempfile.TemporaryDirectory(prefix="gotel-package-", ignore_cleanup_errors=True) as directory:
        path = package_c(
            tag,
            build,
            Path(cache["otlp-c_SOURCE_DIR"]),
            Path(directory),
            linkage,
            nghttp2_source=Path(cache["nghttp2_SOURCE_DIR"]),
        )
        with zipfile.ZipFile(path) as archive:
            names = archive.namelist()
            assert any(n.endswith("/third-party/nghttp2-COPYING") for n in names), names
            assert any(n.endswith("/include/gotel/gotel.h") for n in names), names
            assert any(n.endswith("/include/sequel.h") for n in names), names
            assert any(n.endswith("/third-party/sequel-LICENSE") for n in names), names
            assert not any(n.endswith("/testing.h") for n in names), names
            if linkage == "static":
                assert sum(n.endswith((".a", ".lib")) for n in names) == 6, names
                assert any(n.endswith(("/lib/libsequel.a", "/lib/sequel.lib")) for n in names), names
                assert any(n.endswith(("/lib/libnghttp2.a", "/lib/nghttp2.lib")) for n in names), names
            else:
                assert not any(n.endswith(("/lib/libnghttp2.a", "/lib/nghttp2.lib")) for n in names), names
                if platform.system() == "Windows":
                    for expected_dll in (
                        "gotel.dll",
                        "gotel_cxx.dll",
                        "otlp_c.dll",
                        "sequel.dll",
                        "utf8proc.dll",
                    ):
                        assert any(n.endswith(f"/lib/{expected_dll}") for n in names), (
                            f"missing {expected_dll} in {names}"
                        )
            assert archive.testzip() is None
            archive.extractall(directory)
        root = path.with_suffix("")
        assert (root / "include/gotel/gotel.hpp").is_file()
        consumer = Path(directory) / "consumer"
        options = [
            f"-D{key}={cache[key]}"
            for key in (
                "CMAKE_CXX_COMPILER",
                "CMAKE_BUILD_TYPE",
                "CMAKE_TOOLCHAIN_FILE",
                "VCPKG_TARGET_TRIPLET",
            )
            if cache.get(key)
        ]
        if cache.get("GOTEL_LIBCXX", "").endswith((".so", ".a", ".dylib", ".tbd")):
            options.append("-DCMAKE_CXX_FLAGS=-stdlib=libc++")
        subprocess.run(
            [
                "cmake",
                "-S",
                ROOT / "c/tests/package",
                "-B",
                consumer,
                "-G",
                "Ninja",
                f"-DPACKAGE_ROOT={root.as_posix()}",
                *options,
            ],
            check=True,
            timeout=SUBPROCESS_TIMEOUT_S,
        )
        subprocess.run(
            ["cmake", "--build", consumer],
            check=True,
            timeout=SUBPROCESS_TIMEOUT_S,
        )
        if platform.system() == "Windows":
            _inspect_windows_binaries(consumer, root, linkage, log_dir)
        last_test_log = consumer / "Testing" / "Temporary" / "LastTest.log"
        retained_log = log_dir / f"{linkage}-LastTest.log"
        try:
            subprocess.run(
                [
                    "ctest",
                    "--test-dir",
                    consumer,
                    "-V",
                    "--output-on-failure",
                    "--timeout",
                    str(CTEST_TIMEOUT_S),
                    "--interactive-debug-mode",
                    "0",
                ],
                check=True,
                timeout=SUBPROCESS_TIMEOUT_S,
            )
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            if last_test_log.is_file():
                log_dir.mkdir(parents=True, exist_ok=True)
                shutil.copy2(last_test_log, retained_log)
                print(
                    f"\n--- Retained CTest log ({retained_log}) ---\n"
                    + last_test_log.read_text(encoding="utf-8", errors="replace"),
                    file=sys.stderr,
                    flush=True,
                )
            raise
        else:
            if last_test_log.is_file():
                log_dir.mkdir(parents=True, exist_ok=True)
                shutil.copy2(last_test_log, retained_log)
    print(f"{linkage} release ZIP: libraries, headers, and nghttp2 license passed")


if __name__ == "__main__":
    check(Path(sys.argv[1]), sys.argv[2])
