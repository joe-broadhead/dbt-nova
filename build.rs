use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use schemars_0_8::schema::RootSchema;
use typify::{TypeSpace, TypeSpaceSettings};

fn main() {
    // Re-run the build script when schemas change.
    println!("cargo:rerun-if-changed=schemas/");

    link_macos_clang_rt();

    let strict = strict_schema();

    // Load dbt + Nova JSON Schemas used for the public `dbt_nova::dbt_types`
    // compatibility module. Runtime manifest loading uses the streaming parser
    // instead of these generated types.
    let dbt_schema = read_schema("schemas/dbt/manifest_v12.json", strict);
    let nova_schema = read_schema("schemas/nova/v0.json", strict);

    // Generate Rust types from the schemas with typify.
    let settings = TypeSpaceSettings::default();

    let mut type_space = TypeSpace::new(&settings);
    match serde_json::from_str::<RootSchema>(&dbt_schema) {
        Ok(root) => {
            let _ = type_space.add_root_schema(root);
        }
        Err(err) => {
            if strict {
                panic!("Failed to parse dbt schema: {err}");
            }
            println!("cargo:warning=Failed to parse dbt schema: {err}");
        }
    }
    match serde_json::from_str::<RootSchema>(&nova_schema) {
        Ok(root) => {
            let _ = type_space.add_root_schema(root);
        }
        Err(err) => {
            if strict {
                panic!("Failed to parse nova schema: {err}");
            }
            println!("cargo:warning=Failed to parse nova schema: {err}");
        }
    }

    // Emit generated types into Cargo's build output directory.
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR missing");
    let generated = type_space.to_stream().to_string();
    let out_path = Path::new(&out_dir).join("dbt_types.rs");
    let _ = fs::write(out_path, generated);
}

fn read_schema(path: &str, strict: bool) -> String {
    match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            // Warn but continue; missing schemas are handled gracefully to avoid blocking builds.
            if strict {
                panic!("Schema file not found: {path} ({err})");
            }
            println!("cargo:warning=Schema file not found: {path} ({err})");
            "{}".to_string()
        }
    }
}

fn strict_schema() -> bool {
    let strict_env = std::env::var("DBT_NOVA_STRICT_SCHEMA")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    if strict_env {
        return true;
    }
    std::env::var("CI")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Links Apple's `clang_rt.osx` static archive on macOS targets.
///
/// Prebuilt CoreML objects inside `ort-sys` reference `___isPlatformVersionAtLeast`
/// via Objective-C `@available(...)` checks. Under `[profile.release]` LTO on recent
/// Rust toolchains (rust-lang/rust#164915), `std`'s copy of that symbol is dropped
/// before native `.rlib` objects are linked. Linking `clang_rt.osx` provides the
/// runtime archive only for still-undefined symbols.
fn link_macos_clang_rt() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");

    if let Some(darwin_dir) = find_macos_clang_rt_dir() {
        println!("cargo:rustc-link-search=native={}", darwin_dir.display());
        println!("cargo:rustc-link-lib=clang_rt.osx");
    } else {
        println!(
            "cargo:warning=Could not locate libclang_rt.osx.a; macOS LTO builds with native @available checks may fail to link ___isPlatformVersionAtLeast"
        );
    }
}

fn find_macos_clang_rt_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cc) = std::env::var("CC") {
        let trimmed = cc.trim();
        if !trimmed.is_empty() {
            candidates.push(trimmed.to_string());
        }
    }
    for fallback in ["clang", "cc"] {
        if !candidates.iter().any(|c| c == fallback) {
            candidates.push(fallback.to_string());
        }
    }

    for compiler in candidates {
        if let Some(dir) = probe_clang_resource_dir(&compiler) {
            return Some(dir);
        }
        if let Some(dir) = probe_clang_search_dirs(&compiler) {
            return Some(dir);
        }
    }

    None
}

fn probe_clang_resource_dir(compiler: &str) -> Option<PathBuf> {
    let output = Command::new(compiler)
        .arg("--print-resource-dir")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let resource_dir = String::from_utf8(output.stdout).ok()?;
    let trimmed = resource_dir.trim();
    if trimmed.is_empty() {
        return None;
    }
    darwin_rt_dir(Path::new(trimmed))
}

fn probe_clang_search_dirs(compiler: &str) -> Option<PathBuf> {
    let output = Command::new(compiler)
        .arg("--print-search-dirs")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("libraries: =") {
            for entry in rest.split(':') {
                let trimmed = entry.trim();
                if !trimmed.is_empty()
                    && let Some(dir) = darwin_rt_dir(Path::new(trimmed))
                {
                    return Some(dir);
                }
            }
        }
    }
    None
}

fn darwin_rt_dir(base: &Path) -> Option<PathBuf> {
    let darwin_dir = base.join("lib").join("darwin");
    if darwin_dir.join("libclang_rt.osx.a").is_file() {
        Some(darwin_dir)
    } else {
        None
    }
}
