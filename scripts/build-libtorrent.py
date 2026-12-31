#!/usr/bin/env python3
"""Builds pinned static Boost headers, OpenSSL, and libtorrent-rasterbar.

Produces a self-contained static prefix at `.libtorrent-prefix/<os>-<arch>`
(or `--prefix` / `NDOWNLOADER_LIBTORRENT_PREFIX`) with zero system libtorrent
or system OpenSSL runtime dependencies.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

BUILD_SCRIPT_VERSION = 1

DEPS = {
    "boost": {
        "version": "1.90.0",
        "url": "https://github.com/boostorg/boost/releases/download/boost-1.90.0/boost-1.90.0-b2-nodocs.tar.xz",
        "sha256": "9e6bee9ab529fb2b0733049692d57d10a72202af085e553539a05b4204211a6f",
        "filename": "boost-1.90.0-b2-nodocs.tar.xz",
    },
    "openssl": {
        "version": "3.5.10",
        "url": "https://github.com/openssl/openssl/releases/download/openssl-3.5.10/openssl-3.5.10.tar.gz",
        "sha256": "809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03",
        "filename": "openssl-3.5.10.tar.gz",
    },
    "libtorrent": {
        "version": "2.1.3",
        "url": "https://github.com/arvidn/libtorrent/releases/download/v2.1.3/libtorrent-rasterbar-2.1.3.tar.gz",
        "sha256": "de05681acc564651211b4351af7d633a7a225587f0604611d657729dec299ae6",
        "filename": "libtorrent-rasterbar-2.1.3.tar.gz",
    },
}


def target_triple_tag() -> str:
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    arch = {
        "amd64": "x86_64",
        "x86_64": "x86_64",
        "arm64": "aarch64",
        "aarch64": "aarch64",
    }.get(machine, machine)
    return f"{sys_name}-{arch}"


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def fetch_verified(name: str, download_dir: Path) -> Path:
    spec = DEPS[name]
    download_dir.mkdir(parents=True, exist_ok=True)
    dest = download_dir / spec["filename"]
    if dest.exists():
        got = sha256_file(dest)
        if got == spec["sha256"]:
            print(f"[cached] {dest.name} sha256 ok", flush=True)
            return dest
        print(f"[re-downloading] {dest.name} checksum mismatch ({got})", flush=True)
        dest.unlink()

    tmp = dest.with_suffix(dest.suffix + ".part")
    print(f"[download] {spec['url']}", flush=True)
    req = urllib.request.Request(spec["url"], headers={"User-Agent": "ndownloader-build"})
    with urllib.request.urlopen(req) as resp, tmp.open("wb") as out:
        shutil.copyfileobj(resp, out, length=1024 * 1024)
    got = sha256_file(tmp)
    if got != spec["sha256"]:
        tmp.unlink(missing_ok=True)
        raise RuntimeError(
            f"SHA-256 mismatch for {dest.name}: expected {spec['sha256']}, got {got}"
        )
    tmp.replace(dest)
    return dest


def safe_extract(archive: Path, dest_dir: Path, member_filter=None) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "r:*") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError(f"Empty archive: {archive}")
        top_name = members[0].name.split("/", 1)[0]
        if member_filter is not None:
            members = [m for m in members if member_filter(m)]
        if sys.version_info >= (3, 12):
            tf.extractall(dest_dir, members=members, filter="data")
        else:
            tf.extractall(dest_dir, members=members)
    return dest_dir / top_name


def install_boost_headers(archive: Path, build_root: Path, prefix: Path) -> None:
    inc_boost = prefix / "include" / "boost"
    cmake_dir = prefix / "lib" / "cmake" / f"Boost-{DEPS['boost']['version']}"
    if inc_boost.exists() and (cmake_dir / "BoostConfig.cmake").exists():
        print("[skip] Boost headers already installed", flush=True)
        return

    src_dir = build_root / "boost-src"
    if src_dir.exists():
        shutil.rmtree(src_dir)

    def want(m: tarfile.TarInfo) -> bool:
        parts = m.name.split("/", 2)
        if len(parts) < 2:
            return True
        return parts[1] in ("boost", "LICENSE_1_0.txt")

    top = safe_extract(archive, src_dir, member_filter=want)
    (prefix / "include").mkdir(parents=True, exist_ok=True)
    if inc_boost.exists():
        shutil.rmtree(inc_boost)
    shutil.move(str(top / "boost"), str(inc_boost))

    lic_dir = prefix / "licenses"
    lic_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(top / "LICENSE_1_0.txt", lic_dir / "BOOST_LICENSE.txt")

    major, minor, patch = DEPS["boost"]["version"].split(".")
    cmake_dir.mkdir(parents=True, exist_ok=True)
    (cmake_dir / "BoostConfig.cmake").write_text(
        f"""get_filename_component(_boost_prefix "${{CMAKE_CURRENT_LIST_DIR}}/../../.." ABSOLUTE)
set(Boost_FOUND TRUE)
set(Boost_VERSION "{DEPS['boost']['version']}")
set(Boost_MAJOR_VERSION {major})
set(Boost_MINOR_VERSION {minor})
set(Boost_PATCH_VERSION {patch})
set(Boost_INCLUDE_DIRS "${{_boost_prefix}}/include")
if(NOT TARGET Boost::headers)
  add_library(Boost::headers INTERFACE IMPORTED)
  set_target_properties(Boost::headers PROPERTIES
    INTERFACE_INCLUDE_DIRECTORIES "${{_boost_prefix}}/include"
  )
endif()
if(NOT TARGET Boost::boost)
  add_library(Boost::boost INTERFACE IMPORTED)
  target_link_libraries(Boost::boost INTERFACE Boost::headers)
endif()
""",
        encoding="utf-8",
    )
    (cmake_dir / "BoostConfigVersion.cmake").write_text(
        f"""set(PACKAGE_VERSION "{DEPS['boost']['version']}")
if(PACKAGE_FIND_VERSION VERSION_GREATER PACKAGE_VERSION)
  set(PACKAGE_VERSION_COMPATIBLE FALSE)
else()
  set(PACKAGE_VERSION_COMPATIBLE TRUE)
  if(PACKAGE_FIND_VERSION VERSION_EQUAL PACKAGE_VERSION)
    set(PACKAGE_VERSION_EXACT TRUE)
  endif()
endif()
""",
        encoding="utf-8",
    )
    shutil.rmtree(src_dir, ignore_errors=True)


def windows_perl() -> str:
    for candidate in (
        r"C:\Strawberry\perl\bin\perl.exe",
        r"C:\Perl64\bin\perl.exe",
    ):
        if Path(candidate).is_file():
            return candidate
    return shutil.which("perl") or "perl"


def windows_tool_env() -> dict[str, str]:
    env = os.environ.copy()
    extra_dirs = [
        r"C:\Strawberry\perl\bin",
        r"C:\Program Files\NASM",
    ]
    existing = [d for d in extra_dirs if Path(d).is_dir()]
    if existing:
        env["PATH"] = os.pathsep.join(existing) + os.pathsep + env.get("PATH", "")
    return env


def build_openssl(archive: Path, build_root: Path, prefix: Path, jobs: int) -> None:
    is_win = platform.system() == "Windows"
    crypto_lib = prefix / "lib" / ("libcrypto.lib" if is_win else "libcrypto.a")
    ssl_lib = prefix / "lib" / ("libssl.lib" if is_win else "libssl.a")
    if crypto_lib.exists() and ssl_lib.exists():
        print("[skip] OpenSSL already built", flush=True)
        return

    src_dir = build_root / "openssl-src"
    if src_dir.exists():
        shutil.rmtree(src_dir)
    top = safe_extract(archive, src_dir)

    lic_dir = prefix / "licenses"
    lic_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(top / "LICENSE.txt", lic_dir / "OPENSSL_LICENSE.txt")

    sys_name = platform.system()
    machine = platform.machine().lower()
    common = [
        "no-shared",
        "no-tests",
        "no-docs",
        "no-apps",
        "no-module",
        "no-dso",
        f"--prefix={prefix}",
        "--libdir=lib",
    ]

    if sys_name == "Windows":
        win_env = windows_tool_env()
        perl_exe = windows_perl()
        target = "VC-WIN64A"
        extra = [] if shutil.which("nasm", path=win_env.get("PATH")) else ["no-asm"]
        run([perl_exe, "Configure", target, *common, *extra], cwd=top, env=win_env)
        make_tool = shutil.which("jom", path=win_env.get("PATH")) or "nmake"
        if Path(make_tool).stem.lower() == "jom":
            run([make_tool, f"-j{jobs}", "build_libs"], cwd=top, env=win_env)
        else:
            run([make_tool, "build_libs"], cwd=top, env=win_env)
        run(["nmake", "install_dev"], cwd=top, env=win_env)
    elif sys_name == "Darwin":
        target = "darwin64-arm64-cc" if machine in ("arm64", "aarch64") else "darwin64-x86_64-cc"
        run(["perl", "Configure", target, *common], cwd=top)
        run(["make", f"-j{jobs}", "build_libs"], cwd=top)
        run(["make", "install_dev"], cwd=top)
    else:
        target = "linux-aarch64" if machine in ("arm64", "aarch64") else "linux-x86_64"
        run(["perl", "Configure", target, *common, "-fPIC"], cwd=top)
        run(["make", f"-j{jobs}", "build_libs"], cwd=top)
        run(["make", "install_dev"], cwd=top)

    shutil.rmtree(src_dir, ignore_errors=True)


def build_libtorrent(archive: Path, build_root: Path, prefix: Path, jobs: int) -> None:
    is_win = platform.system() == "Windows"
    lt_lib = prefix / "lib" / ("torrent-rasterbar.lib" if is_win else "libtorrent-rasterbar.a")
    if lt_lib.exists():
        print("[skip] libtorrent-rasterbar already built", flush=True)
        return

    src_dir = build_root / "libtorrent-src"
    bld_dir = build_root / "libtorrent-build"
    for d in (src_dir, bld_dir):
        if d.exists():
            shutil.rmtree(d)
    top = safe_extract(archive, src_dir)

    lic_dir = prefix / "licenses"
    lic_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(top / "COPYING", lic_dir / "LIBTORRENT_LICENSE.txt")

    boost_dir = prefix / "lib" / "cmake" / f"Boost-{DEPS['boost']['version']}"
    prefix_cmake = prefix.as_posix()
    boost_cmake = boost_dir.as_posix()
    cmake_args = [
        "cmake",
        "-S",
        str(top),
        "-B",
        str(bld_dir),
        "-G",
        "Ninja",
        "-DCMAKE_BUILD_TYPE=Release",
        f"-DCMAKE_INSTALL_PREFIX={prefix_cmake}",
        f"-DCMAKE_PREFIX_PATH={prefix_cmake}",
        "-DCMAKE_INSTALL_LIBDIR=lib",
        "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
        "-DBUILD_SHARED_LIBS=OFF",
        "-Dstatic_runtime=OFF",
        "-Ddeprecated-functions=OFF",
        "-Dwebtorrent=OFF",
        "-Dencryption=ON",
        "-Ddht=ON",
        "-Dbuild_tests=OFF",
        "-Dbuild_examples=OFF",
        "-Dbuild_tools=OFF",
        "-Dpython-bindings=OFF",
        f"-DOPENSSL_ROOT_DIR={prefix_cmake}",
        "-DOPENSSL_USE_STATIC_LIBS=ON",
        f"-DBoost_DIR={boost_cmake}",
    ]
    if is_win:
        cmake_args.extend(
            [
                "-DCMAKE_C_COMPILER=cl",
                "-DCMAKE_CXX_COMPILER=cl",
                "-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL",
            ]
        )

    run(cmake_args)
    run(["cmake", "--build", str(bld_dir), "--parallel", str(jobs)])
    run(["cmake", "--install", str(bld_dir)])
    shutil.rmtree(src_dir, ignore_errors=True)
    shutil.rmtree(bld_dir, ignore_errors=True)


def expected_stamp() -> dict:
    return {
        "script_version": BUILD_SCRIPT_VERSION,
        "target": target_triple_tag(),
        "deps": {k: {"version": v["version"], "sha256": v["sha256"]} for k, v in DEPS.items()},
    }


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    default_prefix = (
        Path(os.environ["NDOWNLOADER_LIBTORRENT_PREFIX"])
        if os.environ.get("NDOWNLOADER_LIBTORRENT_PREFIX")
        else repo_root / ".libtorrent-prefix" / target_triple_tag()
    )

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, default=default_prefix)
    parser.add_argument("--build-root", type=Path, default=repo_root / ".libtorrent-build")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    prefix = args.prefix.resolve()
    build_root = args.build_root.resolve()
    stamp_path = prefix / "ndownloader-libtorrent-stamp.json"

    want = expected_stamp()
    if stamp_path.exists():
        try:
            got = json.loads(stamp_path.read_text(encoding="utf-8"))
            if got == want:
                print(f"[ready] {prefix} matches pinned manifest", flush=True)
                return 0
        except Exception:
            pass
        print(f"[rebuild] {prefix} stamp changed; wiping prefix", flush=True)
        shutil.rmtree(prefix, ignore_errors=True)

    prefix.mkdir(parents=True, exist_ok=True)
    download_dir = build_root / "downloads"

    boost_tar = fetch_verified("boost", download_dir)
    openssl_tar = fetch_verified("openssl", download_dir)
    lt_tar = fetch_verified("libtorrent", download_dir)

    install_boost_headers(boost_tar, build_root, prefix)
    build_openssl(openssl_tar, build_root, prefix, args.jobs)
    build_libtorrent(lt_tar, build_root, prefix, args.jobs)

    stamp_path.write_text(json.dumps(want, indent=2) + "\n", encoding="utf-8")
    print(f"[done] installed static libtorrent prefix at {prefix}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
