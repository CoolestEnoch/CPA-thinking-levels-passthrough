use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=compat/glibc_compat.c");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    if target_os != "linux" || target_env != "gnu" || target_arch != "x86_64" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let obj_path = out_dir.join("glibc_compat.o");
    let lib_path = out_dir.join("libglibc_compat.a");

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let status = Command::new(&cc)
        .args([
            "-O2",
            "-fPIC",
            "-march=x86-64",
            "-c",
            "compat/glibc_compat.c",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke C compiler for glibc_compat.c");
    assert!(status.success(), "compiling compat/glibc_compat.c failed");

    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_string());
    let status = Command::new(&ar)
        .args(["crs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar for libglibc_compat.a");
    assert!(status.success(), "archiving libglibc_compat.a failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=glibc_compat");

    for sym in [
        "stat64",
        "fstat64",
        "pthread_key_create",
        "pthread_key_delete",
        "pthread_setspecific",
        "pthread_create",
        "pthread_join",
        "pthread_detach",
        "pthread_getattr_np",
        "pthread_attr_setstacksize",
        "pthread_attr_getstack",
        "pthread_attr_getguardsize",
        "pthread_setname_np",
        "dlsym",
    ] {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--wrap={sym}");
    }
    println!("cargo:rustc-cdylib-link-arg=-Wl,--no-as-needed");
    println!("cargo:rustc-cdylib-link-arg=-lpthread");
    println!("cargo:rustc-cdylib-link-arg=-ldl");
}
