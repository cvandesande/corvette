use std::fs;
use std::path::{Path, PathBuf};

const API_NEEDLE: &str = concat!("/", "api/");
const RESERVED_ROUTE_CONST: &str = "RESERVED_NGINX_PREFIXES";
const MEDIA_NEEDLES: &[&str] = &[
    concat!("\"", "/cli", "ps/"),
    concat!("\"", "/vo", "d/"),
    concat!("\"", "/exp", "orts/"),
];

fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("read source dir entry").path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

fn reserved_block(lines: &[&str]) -> Option<(usize, usize)> {
    let open = lines
        .iter()
        .position(|line| line.contains(RESERVED_ROUTE_CONST))?;
    let close = (open..lines.len()).find(|&i| lines[i].trim() == "];")?;
    Some((open, close))
}

/// UI addresses are Corvette contracts: no Frigate route literal may appear in
/// UI source outside the nginx-parity test data in `lib.rs`.
#[test]
fn ui_source_emits_only_corvette_addresses() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no .rs files under {}", root.display());

    let mut violations = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source file");
        let lines: Vec<&str> = text.lines().collect();
        let skip = reserved_block(&lines);
        for (number, line) in lines.iter().copied().enumerate() {
            if skip.is_some_and(|(open, close)| (open..=close).contains(&number)) {
                continue;
            }
            let mut offenders = Vec::new();
            let mut cursor = 0;
            while let Some(found) = line[cursor..].find(API_NEEDLE) {
                let at = cursor + found;
                cursor = at + API_NEEDLE.len();
                if !line[..at].ends_with("corvette") {
                    offenders.push(API_NEEDLE);
                }
            }
            offenders.extend(
                MEDIA_NEEDLES
                    .iter()
                    .copied()
                    .filter(|needle| line.contains(needle)),
            );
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
        "UI addresses are Corvette contracts; found Frigate literals:\n{}",
        violations.join("\n")
    );
}
