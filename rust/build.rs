//! Build script: compiles the vendored Xiph libparanoia C sources
//! (`vendor/cdparanoia/{interface,paranoia}`) into a static library so the
//! `lib` ripper backend can call libparanoia in-process (no cdparanoia
//! subprocess). Mirrors the upstream Makefile flags: `-O2 -fsigned-char
//! -D_REENTRANT`, linking `-lm -lrt`.
fn main() {
    println!("cargo:rerun-if-changed=vendor/cdparanoia");
    cc::Build::new()
        .files([
            // interface layer (drive access: SCSI/SG_IO + cooked ioctl)
            "vendor/cdparanoia/interface/scan_devices.c",
            "vendor/cdparanoia/interface/common_interface.c",
            "vendor/cdparanoia/interface/cooked_interface.c",
            "vendor/cdparanoia/interface/interface.c",
            "vendor/cdparanoia/interface/scsi_interface.c",
            "vendor/cdparanoia/interface/smallft.c",
            "vendor/cdparanoia/interface/toc.c",
            "vendor/cdparanoia/interface/test_interface.c",
            // paranoia layer (error correction / sync)
            "vendor/cdparanoia/paranoia/paranoia.c",
            "vendor/cdparanoia/paranoia/p_block.c",
            "vendor/cdparanoia/paranoia/overlap.c",
            "vendor/cdparanoia/paranoia/gap.c",
            "vendor/cdparanoia/paranoia/isort.c",
        ])
        .include("vendor/cdparanoia")
        .include("vendor/cdparanoia/interface")
        .include("vendor/cdparanoia/paranoia")
        .define("_REENTRANT", None)
        .define("CDDA_TEST", None)
        .flag("-fsigned-char")
        .compile("cdda_paranoia");

    // libparanoia needs libm (FFT for endianness detection) and librt
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=rt");
}