use std::{env, path::PathBuf, process::Command};
fn main() {
    let dts = "src/hardware/bison/bison.dts";
    println!("cargo:rerun-if-changed={dts}");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bison.dtb");
    assert!(
        Command::new("dtc")
            .args(["-I", "dts", "-O", "dtb", "-o"])
            .arg(out)
            .arg(dts)
            .status()
            .expect("install device-tree-compiler to build the Bison device tree")
            .success()
    );
}
