use std::path::PathBuf;
use std::{env, fs, process::Command};

fn main() {
    let source = "src/runner/checkpoint_gate.c";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-env-changed=CC");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("checkpoint_gate.so");
    let target = env::var_os("TARGET");
    if target == env::var_os("HOST")
        && target.as_deref() == Some("x86_64-unknown-linux-gnu".as_ref())
    {
        let compiler = env::var_os("CC").unwrap_or_else(|| "cc".into());
        if Command::new(compiler)
            .args(["-O2", "-Wall", "-Wextra", "-Werror", "-fPIC", "-shared"])
            .arg("-o")
            .arg(&output)
            .args([source, "-ldl"])
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        println!(
            "cargo:warning=Checkpoint helper unavailable. Live preview will use disposable jobs."
        );
    }
    fs::write(output, []).expect("write disabled checkpoint helper");
}
