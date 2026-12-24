#!/usr/bin/env python3
"""Package release assets without changing the source checkout."""

import argparse
import json
import platform
import re
import tarfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
VERSION = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+\Z")


def require_tag(tag: str) -> str:
    if not VERSION.fullmatch(tag):
        raise ValueError(f"expected a vMAJOR.MINOR.PATCH tag, got {tag!r}")
    return tag


def archive_name(tag: str, linkage: str, expected_arch: str | None = None) -> str:
    system = {"Linux": "linux", "Darwin": "macos", "Windows": "windows"}[
        platform.system()
    ]
    machine = platform.machine().lower()
    arch = {"x86_64": "x64", "amd64": "x64", "aarch64": "arm64", "arm64": "arm64"}.get(
        machine, machine
    )
    if expected_arch is not None and arch != expected_arch:
        raise ValueError(
            f"runner architecture {arch} does not match requested {expected_arch}"
        )
    return f"gotel-{tag}-{system}-{arch}-{linkage}"


def add_file(archive: zipfile.ZipFile, source: Path, destination: str) -> None:
    if not source.is_file():
        raise FileNotFoundError(source)
    archive.write(source, destination)


def add_release_metadata(
    archive: zipfile.ZipFile, name: str, linkage: str, system: str
) -> None:
    """Write package metadata that resolves paths relative to the extracted ZIP."""
    if system == "Windows":
        library = "gotel.lib" if linkage == "static" else "gotel.dll"
        cxx_library = "gotel_cxx.lib" if linkage == "static" else "gotel_cxx.dll"
    elif system == "Darwin":
        library = "libgotel.a" if linkage == "static" else "libgotel.dylib"
        cxx_library = "libgotel_cxx.a" if linkage == "static" else "libgotel_cxx.dylib"
    else:
        library = "libgotel.a" if linkage == "static" else "libgotel.so"
        cxx_library = "libgotel_cxx.a" if linkage == "static" else "libgotel_cxx.so"
    imported_kind = "STATIC" if linkage == "static" else "SHARED"
    cmake = f'''# Self-contained gotel release package.
get_filename_component(_gotel_root "${{CMAKE_CURRENT_LIST_DIR}}/../../.." ABSOLUTE)
if(NOT TARGET gotel::gotel)
  add_library(gotel::gotel {imported_kind} IMPORTED GLOBAL)
  set_target_properties(gotel::gotel PROPERTIES
    IMPORTED_LOCATION "${{_gotel_root}}/lib/{library}"
    INTERFACE_INCLUDE_DIRECTORIES "${{_gotel_root}}/include")
endif()
set(gotel_FOUND TRUE)
if(NOT TARGET gotel::cxx)
  add_library(gotel::cxx {imported_kind} IMPORTED GLOBAL)
  set_target_properties(gotel::cxx PROPERTIES
    IMPORTED_LOCATION "${{_gotel_root}}/lib/{cxx_library}"
    INTERFACE_INCLUDE_DIRECTORIES "${{_gotel_root}}/include")
  target_link_libraries(gotel::cxx INTERFACE gotel::gotel)
  if("{linkage}" STREQUAL "static")
    target_compile_definitions(gotel::gotel INTERFACE GOTEL_STATIC)
    target_compile_definitions(gotel::cxx INTERFACE GOTEL_CXX_STATIC)
    foreach(dep IN ITEMS otlp_c nghttp2 sequel sequel_utf8proc)
      target_link_libraries(gotel::gotel INTERFACE
        "${{_gotel_root}}/lib/${{CMAKE_STATIC_LIBRARY_PREFIX}}${{dep}}${{CMAKE_STATIC_LIBRARY_SUFFIX}}")
    endforeach()
  elseif(WIN32)
    set_property(TARGET gotel::gotel PROPERTY IMPORTED_IMPLIB "${{_gotel_root}}/lib/gotel.lib")
    set_property(TARGET gotel::cxx PROPERTY IMPORTED_IMPLIB "${{_gotel_root}}/lib/gotel_cxx.lib")
  endif()
endif()
'''
    version_match = re.search(
        r"project\(gotel VERSION ([0-9]+\.[0-9]+\.[0-9]+)",
        (ROOT / "c" / "CMakeLists.txt").read_text(encoding="utf-8"),
    )
    if version_match is None:
        raise ValueError("unable to determine gotel C version")
    version = version_match.group(1)
    pc = f"""prefix=${{pcfiledir}}/../..
libdir=${{prefix}}/lib
includedir=${{prefix}}/include

Name: gotel
Description: OpenTelemetry C library
Version: {version}
Libs: -L${{libdir}} -lgotel
Cflags: -I${{includedir}}
"""
    archive.writestr(f"{name}/lib/cmake/gotel/gotelConfig.cmake", cmake)
    archive.writestr(f"{name}/lib/pkgconfig/gotel.pc", pc)
    archive.writestr(
        f"{name}/lib/pkgconfig/gotel-cxx.pc",
        pc.replace("Name: gotel", "Name: gotel-cxx", 1).replace(
            "-lgotel\n", "-lgotel_cxx -lgotel\n", 1
        ),
    )


def package_c(
    tag: str,
    build: Path,
    otlp_source: Path,
    output: Path,
    linkage: str,
    expected_arch: str | None = None,
    nghttp2_source: Path | None = None,
) -> Path:
    if "GOTEL_WITH_GRPC:BOOL=ON" not in (build / "CMakeCache.txt").read_text(
        encoding="utf-8"
    ):
        raise ValueError("C release libraries must be built with GOTEL_WITH_GRPC=ON")
    cache = {}
    for line in (build / "CMakeCache.txt").read_text(encoding="utf-8").splitlines():
        if "=" in line and not line.startswith(("#", "//")):
            key, value = line.split("=", 1)
            cache[key.split(":", 1)[0]] = value
    dependency_cache = Path(
        cache.get("FETCHCONTENT_BASE_DIR", str(build / ".deps-cache"))
    )
    nghttp2_source = nghttp2_source or dependency_cache / "gotel_nghttp2-src"
    sequel_source = Path(
        cache.get("sequel_SOURCE_DIR", str(dependency_cache / "sequel-src"))
    )
    sequel_build = Path(
        cache.get("sequel_BINARY_DIR", str(dependency_cache / "sequel-build"))
    )
    name = archive_name(tag, linkage, expected_arch)
    path = output / f"{name}.zip"
    system = platform.system()
    readme = ROOT / "RELEASE.md"
    if linkage == "static":
        gotel_libs = [
            build / "src" / ("gotel.lib" if system == "Windows" else "libgotel.a")
        ]
        gotel_libs.append(
            build
            / "src"
            / ("gotel_cxx.lib" if system == "Windows" else "libgotel_cxx.a")
        )
        gotel_libs.append(
            dependency_cache
            / "otlp_c-build"
            / ("otlp_c.lib" if system == "Windows" else "libotlp_c.a")
        )
        gotel_libs.append(
            dependency_cache
            / "gotel_nghttp2-build"
            / "lib"
            / ("nghttp2.lib" if system == "Windows" else "libnghttp2.a")
        )
        gotel_libs.extend(
            sequel_build / name
            for name in (
                ("sequel.lib", "sequel_utf8proc.lib")
                if system == "Windows"
                else ("libsequel.a", "libsequel_utf8proc.a")
            )
        )
    elif system == "Windows":
        gotel_libs = [
            build / "src" / "gotel.dll",
            build / "src" / "gotel.lib",
            build / "src" / "gotel_cxx.dll",
            build / "src" / "gotel_cxx.lib",
        ]
        gotel_libs.extend(sequel_build / name for name in ("sequel.dll", "sequel.lib"))
    else:
        extension = ".dylib" if system == "Darwin" else ".so"
        pattern = "libgotel.*dylib" if system == "Darwin" else "libgotel.so*"
        gotel_libs = sorted((build / "src").glob(pattern))
        if not gotel_libs:
            raise FileNotFoundError(build / "src" / f"libgotel{extension}")
        sequel_pattern = "libsequel*.dylib" if system == "Darwin" else "libsequel.so*"
        sequel_libs = sorted(sequel_build.glob(sequel_pattern))
        if not sequel_libs:
            raise FileNotFoundError(sequel_build / f"libsequel{extension}")
        gotel_libs.extend(sequel_libs)
        gotel_libs.extend(
            sorted(
                (build / "src").glob(
                    "libgotel_cxx*.dylib" if system == "Darwin" else "libgotel_cxx.so*"
                )
            )
        )
    if linkage == "shared":
        for directory, stem in (
            (dependency_cache / "otlp_c-build", "otlp_c"),
            (build / "vendor" / "utf8proc", "utf8proc"),
        ):
            if system == "Windows":
                gotel_libs.append(directory / f"{stem}.dll")
            else:
                pattern = (
                    f"lib{stem}.*dylib" if system == "Darwin" else f"lib{stem}.so*"
                )
                gotel_libs.extend(sorted(directory.glob(pattern)))
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        for source, destination in (
            (ROOT / "LICENSE", "LICENSE"),
            (readme, "README.md"),
            (ROOT / "c" / "README.md", "API.md"),
            (otlp_source / "LICENSE", "third-party/otlp-c-LICENSE"),
            (nghttp2_source / "COPYING", "third-party/nghttp2-COPYING"),
            (sequel_source / "LICENSE", "third-party/sequel-LICENSE"),
            (
                sequel_source / "third_party" / "UTF8PROC_LICENSE.md",
                "third-party/sequel-utf8proc-LICENSE.md",
            ),
            (sequel_source / "include" / "sequel.h", "include/sequel.h"),
        ):
            add_file(archive, source, f"{name}/{destination}")
        add_release_metadata(archive, name, linkage, system)
        for source in gotel_libs:
            if not source.is_file():
                # Multi-configuration generators put artifacts below the configuration.
                source = next(
                    (
                        source.parent / config / source.name
                        for config in ("Release", "Debug")
                        if (source.parent / config / source.name).is_file()
                    ),
                    source,
                )
            add_file(archive, source, f"{name}/lib/{source.name}")
        for prefix, directory, pattern in (
            ("include/gotel", ROOT / "c" / "include" / "gotel", "*.h"),
            (
                "include/gotel",
                ROOT / "c" / "src" / "cxx" / "include" / "gotel",
                "*.hpp",
            ),
            ("include/otlp-c", otlp_source / "include" / "otlp-c", "*.h"),
        ):
            headers = sorted(directory.rglob(pattern))
            if not headers:
                raise FileNotFoundError(f"no headers in {directory}")
            for source in headers:
                if prefix == "include/gotel" and source.name == "testing.h":
                    continue  # The optional gotel::testing library is not in release archives.
                add_file(
                    archive,
                    source,
                    f"{name}/{prefix}/{source.relative_to(directory).as_posix()}",
                )
    return path


def package_typescript(tag: str, tarball: Path, output: Path) -> Path:
    name = f"gotel-typescript-{tag}"
    path = output / f"{name}.zip"
    with (
        tarfile.open(tarball, "r:gz") as package,
        zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive,
    ):
        members = [member for member in package.getmembers() if member.isfile()]
        metadata = next(
            (member for member in members if member.name == "package/package.json"),
            None,
        )
        if metadata is None:
            raise ValueError("npm tarball is missing package.json")
        metadata_file = package.extractfile(metadata)
        if metadata_file is None:
            raise ValueError("npm metadata is not a regular file")
        package_json = json.load(metadata_file)
        if package_json["version"] != tag[1:]:
            raise ValueError(
                f"package version {package_json['version']} does not match {tag}"
            )
        if not any(member.name.startswith("package/dist/") for member in members):
            raise ValueError("npm tarball is missing compiled dist files")
        for member in members:
            relative = Path(member.name)
            if relative.parts[0] != "package" or ".." in relative.parts:
                raise ValueError(f"unexpected npm tarball path: {member.name}")
            contents = package.extractfile(member)
            if contents is None:
                raise ValueError(f"npm member is not a regular file: {member.name}")
            data = contents.read()
            destination = (
                "PROJECT.md"
                if relative.as_posix() == "package/README.md"
                else "/".join(relative.parts[1:])
            )
            archive.writestr(f"{name}/{destination}", data)
        add_file(archive, ROOT / "typescript" / "RELEASE.md", f"{name}/README.md")
    return path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("c", "typescript", "rust"))
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--build", type=Path)
    parser.add_argument("--otlp-source", type=Path)
    parser.add_argument("--nghttp2-source", type=Path)
    parser.add_argument("--tarball", type=Path)
    parser.add_argument("--expected-arch", choices=("x64", "arm64"))
    parser.add_argument("--linkage", choices=("static", "shared"), default="static")
    args = parser.parse_args()
    tag = require_tag(args.tag)
    args.output.mkdir(parents=True, exist_ok=True)
    if args.kind == "c":
        if not args.build or not args.otlp_source:
            parser.error("C packaging needs --build and --otlp-source")
        path = package_c(
            tag,
            args.build,
            args.otlp_source,
            args.output,
            args.linkage,
            args.expected_arch,
            args.nghttp2_source,
        )
    elif args.kind == "rust":
        manifest = tomllib.loads((ROOT / "rust/Cargo.toml").read_text(encoding="utf-8"))
        if manifest["package"]["version"] != tag[1:]:
            raise ValueError("Rust package version does not match tag")
        name = f"gotel-rust-{tag}"
        path = args.output / f"{name}.zip"
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
            for source in sorted((ROOT / "rust/src").rglob("*.rs")):
                add_file(
                    archive,
                    source,
                    f"{name}/src/{source.relative_to(ROOT / 'rust/src').as_posix()}",
                )
            for file in ("Cargo.toml", "Cargo.lock", "README.md", "ADAPTERS.md"):
                add_file(archive, ROOT / "rust" / file, f"{name}/{file}")
            add_file(archive, ROOT / "LICENSE", f"{name}/LICENSE")
    else:
        if not args.tarball:
            parser.error("TypeScript packaging needs --tarball")
        path = package_typescript(tag, args.tarball, args.output)
    print(path)


if __name__ == "__main__":
    main()
