use std::{env, fs, path::PathBuf};

/// The replacement shaders are not in this repository: the launcher downloads
/// VODKA v0.5.5's compiled ones from VODKA's own release and checks each file
/// against scripts/shader-pack.sha256 (`<sha256>  <name>` lines). From that
/// list: the names the launcher expects in shader-replace/, and the runtime
/// package's members.
fn emit_shipped_shaders() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let list = manifest_dir.join("../../scripts/shader-pack.sha256");
    println!("cargo:rerun-if-changed={}", list.display());
    let text = fs::read_to_string(&list).unwrap_or_else(|e| panic!("{}: {e}", list.display()));
    let mut pack: Vec<(String, String)> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (sha, name) = line.split_once(char::is_whitespace).expect("a <sha256>  <name> line");
        let (sha, name) = (sha.trim(), name.trim().trim_start_matches('*'));
        assert!(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()), "bad SHA-256 for {name}");
        assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'),
            "bad shader file name {name:?}"
        );
        pack.push((sha.to_ascii_lowercase(), name.to_ascii_lowercase()));
    }
    pack.sort_by(|a, b| a.1.cmp(&b.1));
    pack.dedup_by(|a, b| a.1 == b.1);
    assert!(!pack.is_empty(), "{} lists no shaders", list.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let mut names = String::from("pub(crate) const SHIPPED_SHADERS: &[&str] = &[\n");
    let mut members = String::from("&[\n");
    for (sha, name) in &pack {
        names.push_str(&format!("    {name:?},\n"));
        members.push_str(&format!(
            "    Member::new({name:?}, {:?}, {sha:?}),\n",
            format!("shader-replace/{name}")
        ));
    }
    names.push_str("];\n");
    members.push_str("]\n");
    fs::write(out_dir.join("shipped_shaders.rs"), names).unwrap();
    fs::write(out_dir.join("shader_pack.rs"), members).unwrap();
}

fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    // Release identity checked by scripts/build-release.ps1 (see apps/larp/build.rs).
    println!("cargo:rerun-if-env-changed=VODKA_BUILD_ID");
    let id = env::var("VODKA_BUILD_ID").ok().filter(|v| !v.is_empty());
    println!("cargo:rustc-env=VODKA_BUILD_ID={}", id.as_deref().unwrap_or("dev"));
    emit_shipped_shaders();
    tauri_build::build();
}
