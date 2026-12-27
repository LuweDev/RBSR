fn main() {
    let tp = std::path::Path::new("third_party");
    cc::Build::new()
        .cpp(true)
        .file("native/shim.cpp")
        .file("native/preview.cpp")
        .include(tp.join("nvcodec"))
        .include(tp.join("amf"))
        .include(tp.join("vpl/include"))
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .flag("/std:c++20")
        .flag("/EHsc")
        .flag("/utf-8")
        .warnings(false)
        .compile("irshim");

    println!(
        "cargo:rustc-link-search=native={}",
        tp.join("vpl/lib").display()
    );
    for lib in [
        "vpl", "d3d11", "dxgi", "ole32", "advapi32", "user32", "shlwapi", "shell32", "cfgmgr32",
        "setupapi",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
    println!("cargo:rerun-if-changed=native/shim.cpp");
    println!("cargo:rerun-if-changed=native/preview.cpp");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");

    // The version resource comes from Cargo.toml, so the exe's file version can never drift from the
    // version the updater compares against.
    let ver = env!("CARGO_PKG_VERSION");
    let mut parts: Vec<String> = ver
        .split(['.', '-'])
        .take(3)
        .map(|p| p.parse::<u16>().unwrap_or(0).to_string())
        .collect();
    parts.resize(4, "0".into());
    let assets = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets");
    let path_of = |name: &str| assets.join(name).display().to_string().replace('\\', "/");
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // The manifest's assemblyIdentity version comes from Cargo.toml as well (a generated copy in OUT_DIR).
    let manifest = out_dir.join("app.manifest");
    std::fs::write(
        &manifest,
        std::fs::read_to_string("assets/app.manifest")
            .unwrap()
            .replace("@VER_DOT@", &parts.join(".")),
    )
    .unwrap();
    let rc = std::fs::read_to_string("assets/app.rc")
        .unwrap()
        .replace("@VER_COMMA@", &parts.join(","))
        .replace("@VER@", ver)
        .replace(
            "@MANIFEST@",
            &manifest.display().to_string().replace('\\', "/"),
        )
        .replace("@ICON@", &path_of("app.ico"));
    let out = out_dir.join("app.rc");
    std::fs::write(&out, rc).unwrap();
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
