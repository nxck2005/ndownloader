use std::env;
use std::path::PathBuf;

fn target_prefix_tag() -> String {
    let raw_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| std::env::consts::OS.into());
    let os = if raw_os == "macos" {
        "darwin"
    } else {
        raw_os.as_str()
    };
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| std::env::consts::ARCH.into());
    format!("{os}-{arch}")
}

fn find_prefix() -> PathBuf {
    println!("cargo:rerun-if-env-changed=NDOWNLOADER_LIBTORRENT_PREFIX");
    if let Ok(explicit) = env::var("NDOWNLOADER_LIBTORRENT_PREFIX")
        && !explicit.is_empty()
    {
        return PathBuf::from(explicit);
    }
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    workspace_root
        .join(".libtorrent-prefix")
        .join(target_prefix_tag())
}

fn main() {
    let prefix = find_prefix();
    let include_dir = prefix.join("include");
    let lib_dir = prefix.join("lib");
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS");
    let is_windows = target_os == "windows";

    let expected_lt = lib_dir.join(if is_windows {
        "torrent-rasterbar.lib"
    } else {
        "libtorrent-rasterbar.a"
    });
    if !expected_lt.exists() {
        panic!(
            "Static libtorrent-rasterbar not found at {}.\n\
             Run `python3 scripts/build-libtorrent.py` first (or set NDOWNLOADER_LIBTORRENT_PREFIX).",
            expected_lt.display()
        );
    }

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cpp/bridge.hpp");
    println!("cargo:rerun-if-changed=cpp/bridge.cpp");
    println!(
        "cargo:rerun-if-changed={}",
        prefix.join("ndownloader-libtorrent-stamp.json").display()
    );

    let mut build = cxx_build::bridge("src/ffi.rs");
    build
        .file("cpp/bridge.cpp")
        .include(&include_dir)
        .include("cpp")
        .define("BOOST_ASIO_NO_DEPRECATED", None)
        .define("BOOST_SYSTEM_USE_UTF8", None)
        .define("BOOST_ALL_NO_LIB", None)
        .define("TORRENT_ABI_VERSION", "100")
        .define("TORRENT_USE_RTC", "0")
        .define("TORRENT_USE_OPENSSL", None)
        .define("TORRENT_USE_LIBCRYPTO", None)
        .define("TORRENT_SSL_PEERS", None)
        .define("OPENSSL_NO_SSL2", None)
        .define("OPENSSL_NO_SSL3", None)
        .define("OPENSSL_NO_TLS1", None)
        .define("OPENSSL_NO_TLS1_1", None)
        .define("OPENSSL_NO_DTLS1", None);

    if is_windows {
        build
            .flag("/std:c++17")
            .flag("/EHsc")
            .define("_WIN32_WINNT", "0x0A00")
            .define("WIN32_LEAN_AND_MEAN", None)
            .define("NOMINMAX", None);
    } else {
        build
            .flag("-std=c++17")
            .flag("-fexceptions")
            .flag_if_supported("-Wno-maybe-uninitialized")
            .pic(true);
    }

    if target_os == "linux" {
        // Link libstdc++ statically on Linux so release archives do not depend
        // on the CI runner's newer GLIBCXX_3.4.xx symbol versions.
        build.cpp_link_stdlib(None);
    }

    build.compile("ndownloader_torrent_bridge");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=torrent-rasterbar");
    if is_windows {
        println!("cargo:rustc-link-lib=static=libssl");
        println!("cargo:rustc-link-lib=static=libcrypto");
        for sys in [
            "ws2_32", "mswsock", "iphlpapi", "crypt32", "bcrypt", "dbghelp", "user32", "advapi32",
        ] {
            println!("cargo:rustc-link-lib=dylib={sys}");
        }
    } else {
        println!("cargo:rustc-link-lib=static=ssl");
        println!("cargo:rustc-link-lib=static=crypto");
        if target_os == "macos" {
            println!("cargo:rustc-link-lib=framework=CoreFoundation");
            println!("cargo:rustc-link-lib=framework=SystemConfiguration");
        } else {
            if let Some(dir) = linux_static_libstdcxx_dir() {
                println!("cargo:rustc-link-search=native={}", dir.display());
                println!("cargo:rustc-link-lib=static=stdc++");
            } else {
                println!("cargo:rustc-link-lib=dylib=stdc++");
            }
            println!("cargo:rustc-link-lib=dylib=pthread");
        }
    }
}

fn linux_static_libstdcxx_dir() -> Option<PathBuf> {
    let cxx = env::var("CXX").unwrap_or_else(|_| "c++".into());
    let output = std::process::Command::new(cxx)
        .arg("-print-file-name=libstdc++.a")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if path.is_file() {
        path.parent().map(PathBuf::from)
    } else {
        None
    }
}
