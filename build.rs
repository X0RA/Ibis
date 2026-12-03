fn main() {
    println!("cargo:rerun-if-env-changed=IBIS_RELEASE_VERSION");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        println!("cargo:rerun-if-env-changed=MPV_DEV_DIR");
        let mpv = std::env::var_os("MPV_DEV_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| root.join("deps"));
        println!("cargo:rustc-link-search=native={}", mpv.display());
    }
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config)
        .expect("Failed to compile the Slint UI");
    println!("cargo:rerun-if-env-changed=CHECK_UI_PREVIEWS");
    if std::env::var_os("CHECK_UI_PREVIEWS").is_some() {
        let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        let previews_dir = root.join("ui/previews");
        println!("cargo:rerun-if-changed={}", previews_dir.display());
        let mut previews: Vec<_> = std::fs::read_dir(&previews_dir)
            .expect("Failed to read ui/previews")
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let name = path.file_name()?.to_str()?;
                name.ends_with("-preview.slint").then_some(path)
            })
            .collect();
        previews.sort();
        assert!(!previews.is_empty(), "No UI previews found in ui/previews");
        for path in previews {
            let stem = path.file_stem().unwrap().to_str().unwrap();
            println!("cargo:rerun-if-changed={}", path.display());
            slint_build::compile_with_output_path(
                &path,
                out.join(format!("{stem}.rs")),
                slint_build::CompilerConfiguration::new().with_style("fluent".into()),
            )
            .unwrap_or_else(|e| panic!("Failed to compile UI preview {}: {e}", path.display()));
        }
    }
    // libmpv2-sys supplies bindings; pkg-config supplies nonstandard library paths
    // (notably Homebrew on macOS) as well as a clear missing-dependency error.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        pkg_config::Config::new()
            .atleast_version("2.2")
            .probe("mpv")
            .expect("Install libmpv development files (mpv / libmpv-dev)");
    }
    println!("cargo:rerun-if-changed=src/native/raw.cpp");
    println!("cargo:rerun-if-changed=src/native/jpeg.cpp");
    println!("cargo:rerun-if-changed=src/native/jxl.cpp");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .file("src/native/raw.cpp")
        .file("src/native/jpeg.cpp")
        .file("src/native/jxl.cpp");
    if !msvc {
        build.std("c++11");
    }
    if msvc {
        let lib = vcpkg::find_package("libraw").expect("Install LibRaw 0.22+ using vcpkg");
        for path in lib.include_paths {
            build.include(path);
        }
    } else {
        let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
        let lib = pkg_config::Config::new()
            .atleast_version("0.22")
            .cargo_metadata(!macos)
            .probe("libraw")
            .expect("Install LibRaw 0.22+ development files (libraw / libraw-dev)");
        if macos {
            // LibRaw's .pc file can request GNU's stdc++ even on macOS.
            // Preserve its other linker settings; cc links Apple's libc++ below.
            for path in &lib.link_paths {
                println!("cargo:rustc-link-search=native={}", path.display());
            }
            for name in &lib.libs {
                if name != "stdc++" {
                    println!("cargo:rustc-link-lib={name}");
                }
            }
            for path in &lib.framework_paths {
                println!("cargo:rustc-link-search=framework={}", path.display());
            }
            for name in &lib.frameworks {
                println!("cargo:rustc-link-lib=framework={name}");
            }
            for path in &lib.link_files {
                println!("cargo:rustc-link-arg={}", path.display());
            }
            for args in &lib.ld_args {
                println!("cargo:rustc-link-arg=-Wl,{}", args.join(","));
            }
        }
        for path in lib.include_paths {
            build.include(path);
        }
    }
    let jpeg_paths = if msvc {
        let lib = vcpkg::find_package("libjpeg-turbo")
            .expect("Install libjpeg-turbo[turbojpeg] using vcpkg");
        assert!(
            lib.include_paths
                .iter()
                .any(|path| path.join("turbojpeg.h").is_file()),
            "libjpeg-turbo is installed without turbojpeg.h; install libjpeg-turbo[turbojpeg] using vcpkg"
        );
        lib.include_paths
    } else {
        pkg_config::Config::new()
            .probe("libturbojpeg")
            .expect("Install libjpeg-turbo development files")
            .include_paths
    };
    for path in jpeg_paths {
        build.include(path);
    }
    if msvc {
        let lib = vcpkg::find_package("libjxl").expect("Install libjxl using vcpkg");
        for path in lib.include_paths {
            build.include(path);
        }
    } else {
        let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
        for pkg in ["libjxl", "libjxl_threads"] {
            let lib = pkg_config::Config::new()
                .cargo_metadata(!macos)
                .probe(pkg)
                .unwrap_or_else(|e| {
                    panic!("Install libjxl development files (jpeg-xl / libjxl-dev) for {pkg}: {e}")
                });
            if macos {
                for path in &lib.link_paths {
                    println!("cargo:rustc-link-search=native={}", path.display());
                }
                for name in &lib.libs {
                    if name != "stdc++" {
                        println!("cargo:rustc-link-lib={name}");
                    }
                }
                for path in &lib.framework_paths {
                    println!("cargo:rustc-link-search=framework={}", path.display());
                }
                for name in &lib.frameworks {
                    println!("cargo:rustc-link-lib=framework={name}");
                }
                for path in &lib.link_files {
                    println!("cargo:rustc-link-arg={}", path.display());
                }
                for args in &lib.ld_args {
                    println!("cargo:rustc-link-arg=-Wl,{}", args.join(","));
                }
            }
            for path in lib.include_paths {
                build.include(path);
            }
        }
    }
    build.compile("photo_decoders");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/native/macos_afc.c");
        let afc_lib = pkg_config::Config::new()
            .probe("libimobiledevice-1.0")
            .expect("Install libimobiledevice development files (brew install libimobiledevice)");
        let mut afc_build = cc::Build::new();
        afc_build.file("src/native/macos_afc.c");
        for path in afc_lib.include_paths {
            afc_build.include(path);
        }
        afc_build.compile("macos_afc");

        println!("cargo:rerun-if-changed=src/native/macos_image_capture.m");
        let mut ic_build = cc::Build::new();
        ic_build
            .file("src/native/macos_image_capture.m")
            .flag("-fobjc-arc");
        ic_build.compile("macos_image_capture");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=ImageCaptureCore");
        println!("cargo:rustc-link-lib=framework=UniformTypeIdentifiers");
    }
}
