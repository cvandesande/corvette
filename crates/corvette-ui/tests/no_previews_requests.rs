use std::fs;
use std::path::{Path, PathBuf};

/// The retired previews routes: no UI source may address or decode them.
#[test]
fn no_ui_source_addresses_the_retired_previews_routes() {
    let needles = [
        concat!("/", "corvette/api/v1/", "previews"),
        concat!("PREVIE", "WS_PATH"),
        concat!("fetch_", "preview_clips"),
        concat!("previews_", "request"),
        concat!("preview_", "clip"),
        concat!("Preview", "Clip"),
        concat!("Preview", "Entry"),
        concat!("Preview", "List"),
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rust_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no .rs files under {}", root.display());

    let mut violations = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source file");
        for (number, line) in text.lines().enumerate() {
            let offenders: Vec<&str> = needles
                .iter()
                .copied()
                .filter(|needle| line.contains(needle))
                .collect();
            if !offenders.is_empty() {
                violations.push(format!(
                    "{}:{}: {offenders:?} in {line}",
                    file.display(),
                    number + 1
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the previews routes are retired; the UI must not reference them:\n{}",
        violations.join("\n")
    );
}

fn collect_rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("read source dir entry").path();
        if path.is_dir() {
            collect_rust_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}
