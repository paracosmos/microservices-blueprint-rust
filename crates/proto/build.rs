//! Generates Rust code from `proto/**/*.proto` at build time.
//!
//! `protoc-bin-vendored` ships a `protoc` binary for common platforms, so
//! learners do not have to install protobuf themselves. A `PROTOC` variable
//! that is already set wins, for platforms the vendored crate does not cover.

const PROTOS: &[&str] = &["proto/blueprint/user/v1/member_directory.proto"];
const INCLUDES: &[&str] = &["proto"];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cfg = tonic_prost_build::Config::new();
    if std::env::var_os("PROTOC").is_none() {
        cfg.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    }
    tonic_prost_build::configure().compile_with_config(cfg, PROTOS, INCLUDES)?;
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-env-changed=PROTOC");
    Ok(())
}
