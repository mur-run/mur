#[path = "build/bundle_scan.rs"]
mod bundle_scan;

fn main() {
    web_dist();
    skill_bundles();
}

fn web_dist() {
    // The directory RustEmbed (`#[folder = "$MUR_WEB_DIST"]` in server/mod.rs)
    // embeds: the caller's MUR_WEB_DIST, else the in-tree placeholder.
    let web_dist = match std::env::var("MUR_WEB_DIST") {
        Ok(dir) => std::path::PathBuf::from(dir),
        Err(_) => {
            // Read CARGO_MANIFEST_DIR at *run* time, not compile time: `env!`
            // would bake in the path of whatever checkout built this script,
            // which goes stale the moment that worktree is removed.
            let manifest_dir =
                std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo");
            let fallback = std::path::Path::new(&manifest_dir).join("web-fallback");
            println!("cargo:rustc-env=MUR_WEB_DIST={}", fallback.display());
            fallback
        }
    };
    // Re-run when the variable changes, and when the directory it resolves to
    // changes or disappears. Without the second line a cached run keeps
    // pointing RustEmbed at a removed worktree's path until build.rs is touched.
    println!("cargo:rerun-if-env-changed=MUR_WEB_DIST");
    println!("cargo:rerun-if-changed={}", web_dist.display());
}

/// Builtin skill bundles (spec 2026-12-11 §4). CARGO_MANIFEST_DIR is read at
/// run time for the same reason as above.
fn skill_bundles() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo");
    let manifest_dir = std::path::Path::new(&manifest_dir);
    let workspace = manifest_dir
        .parent()
        .expect("mur-core sits in the workspace root");
    let skills_dir = manifest_dir.join("src").join("skills");
    let extra: Vec<(std::path::PathBuf, String)> = bundle_scan::EXTRA_SKILL_ROOTS
        .iter()
        .map(|(dir, skill)| (workspace.join(dir), skill.to_string()))
        .collect();
    // One line per root (assumption A4); cargo scans directories recursively.
    println!("cargo:rerun-if-changed={}", skills_dir.display());
    for (root, _) in &extra {
        println!("cargo:rerun-if-changed={}", root.display());
    }
    let table = bundle_scan::scan(&skills_dir, &extra)
        .and_then(|entries| bundle_scan::generate(&entries))
        .unwrap_or_else(|e| panic!("builtin skill bundles: {e}"));
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"))
        .join(bundle_scan::GENERATED_FILE);
    std::fs::write(&out, table).unwrap_or_else(|e| panic!("write {}: {e}", out.display()));
}
