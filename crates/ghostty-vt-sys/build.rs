use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=DORAT_GHOSTTY_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=DORAT_VT_SKIP_LINK");
    println!("cargo:rerun-if-env-changed=DORAT_VT_LINK_DYNAMIC");

    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let build_id = format!("vt-1.1.0-{target}-nokitty");
    println!("cargo:rustc-env=DORAT_VT_BUILD_ID={build_id}");

    if env::var("DORAT_VT_SKIP_LINK").as_deref() == Ok("1") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");

    let lib_dir = find_lib_dir(workspace_root, &target).unwrap_or_else(|| {
        panic!(
            "Could not find prebuilt libghostty-vt for target `{target}`. \
             Run `./scripts/build-libghostty-vt.sh` or set DORAT_GHOSTTY_VT_LIB_DIR."
        )
    });

    let use_dynamic = env::var("DORAT_VT_LINK_DYNAMIC").as_deref() == Ok("1");
    let is_windows = target.contains("windows");

    if use_dynamic {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=dylib=ghostty-vt");
        if target.contains("apple") {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
            println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        }
    } else {
        // Isolate the static archive in OUT_DIR/static-lib so macOS ld64 never picks up a sibling .dylib.
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let static_dir = out_dir.join("static-lib");
        let _ = std::fs::create_dir_all(&static_dir);
        let (src_name, link_name) = if is_windows {
            ("ghostty-vt-static.lib", "ghostty-vt-static")
        } else {
            ("libghostty-vt.a", "ghostty-vt")
        };
        let src = lib_dir.join(src_name);
        let dst = static_dir.join(src_name);
        std::fs::copy(&src, &dst).unwrap_or_else(|e| {
            panic!("Failed to stage static archive {} -> {}: {e}", src.display(), dst.display())
        });
        println!("cargo:rustc-link-search=native={}", static_dir.display());
        println!("cargo:rustc-link-lib=static={link_name}");
        if is_windows {
            println!("cargo:rustc-link-lib=ntdll");
            println!("cargo:rustc-link-lib=kernel32");
        }
    }
}

fn find_lib_dir(workspace_root: &std::path::Path, target: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(dir) = env::var("DORAT_GHOSTTY_VT_LIB_DIR") {
        let p = PathBuf::from(dir);
        candidates.push(p.join("lib"));
        candidates.push(p);
    }
    candidates.push(workspace_root.join("target-macos").join("ghostty-vt").join(target).join("lib"));
    candidates.push(workspace_root.join("target").join("ghostty-vt").join(target).join("lib"));

    let expected_lib = if target.contains("windows") {
        "ghostty-vt-static.lib"
    } else {
        "libghostty-vt.a"
    };

    for dir in candidates {
        if dir.join(expected_lib).exists() || dir.join("libghostty-vt.dylib").exists() {
            return Some(dir);
        }
    }
    None
}
