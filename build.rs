fn main() {
    let tp = std::path::Path::new("third_party");
    cc::Build::new()
        .cpp(true)
        .file("native/shim.cpp")
        .include(tp.join("nvcodec"))
        .include(tp.join("amf"))
        .include(tp.join("vpl/include"))
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .flag("/std:c++20")
        .flag("/EHsc")
        .flag("/utf-8")
        .flag("/W3")
        .warnings(false)
        .compile("irshim");

    println!("cargo:rustc-link-search=native={}", tp.join("vpl/lib").display());
    for lib in ["vpl", "d3d11", "dxgi", "ole32", "advapi32", "user32", "shlwapi", "shell32", "cfgmgr32", "setupapi"] {
        println!("cargo:rustc-link-lib={lib}");
    }
    println!("cargo:rerun-if-changed=native/shim.cpp");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/app.ico");
    embed_resource::compile("assets/app.rc", embed_resource::NONE).manifest_optional().unwrap();
}
