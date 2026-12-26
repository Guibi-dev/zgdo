use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-env-changed=ZGDO_OTA_VERSION");
    println!("cargo:rustc-check-cfg=cfg(zgdo_ota)");
    let (origin, length) = match env::var("ZGDO_OTA_VERSION") {
        Ok(value) => {
            let version: u32 = value
                .parse()
                .expect("ZGDO_OTA_VERSION must be a decimal u32");
            assert!(version != 0 && version != u32::MAX, "reserved OTA version");
            println!("cargo:rustc-cfg=zgdo_ota");
            println!("cargo:rustc-env=ZGDO_OTA_VERSION={version}");
            (0x10800, 0xe4000 - 0x4000 - 0x800)
        }
        Err(env::VarError::NotPresent) => (0, 0x1d9000),
        Err(error) => panic!("ZGDO_OTA_VERSION: {error}"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(
        out.join("zgdo_image.x"),
        format!("ZGDO_FLASH_ORIGIN = {origin};\nZGDO_FLASH_LENGTH = {length};\n"),
    )
    .unwrap();
    println!("cargo:rustc-link-search={}", out.display());
}
