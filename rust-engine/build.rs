use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=src/cuda.cu");
    println!("cargo:rerun-if-env-changed=CUDA_HOME");
    println!("cargo:rerun-if-env-changed=NVCC");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let cuda = env::var_os("CUDA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/cuda"));
    let compiler = env::var_os("NVCC").map(PathBuf::from).unwrap_or_else(|| {
        let compiler = cuda.join("bin/nvcc");
        if compiler.is_file() {
            compiler
        } else {
            PathBuf::from("nvcc")
        }
    });
    let status = Command::new(&compiler)
        .args([
            "--lib",
            "-O3",
            "-std=c++17",
            "-Xcompiler",
            "-fPIC",
            "-gencode=arch=compute_86,code=[sm_86,compute_86]",
            "src/cuda.cu",
            "-o",
        ])
        .arg(out.join("libroute_cuda.a"))
        .status()
        .unwrap_or_else(|e| panic!("cannot run {} for --features cuda: {e}", compiler.display()));
    assert!(status.success(), "nvcc failed to build routing kernels");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!(
        "cargo:rustc-link-search=native={}",
        cuda.join("lib64").display()
    );
    println!("cargo:rustc-link-lib=static=route_cuda");
    println!("cargo:rustc-link-lib=static=cudart_static");
    println!("cargo:rustc-link-lib=stdc++");
}
