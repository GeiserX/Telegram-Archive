//! Text the build embeds stays LF on every checkout.
//!
//! A Windows checkout converts LF to CRLF unless `.gitattributes` says
//! otherwise. The binary then embeds `\r` in its SQL, HTML and CSS, and the
//! tests that compare bytes fail. This test fails on such a checkout.

use std::fs;
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                walk(&path, found);
            }
        } else {
            found.push(path);
        }
    }
}

#[test]
fn embedded_text_has_no_carriage_returns() {
    let root = repo();
    let mut files = Vec::new();
    walk(&root.join("rust/crates"), &mut files);
    walk(&root.join("tests/fixtures"), &mut files);
    files.push(root.join("telegram_archive/web/static/export/style.css"));
    files.push(root.join("pyproject.toml"));
    assert!(files.len() > 100, "found only {} files", files.len());
    let with_cr: Vec<_> = files
        .iter()
        .filter(|path| fs::read(path).unwrap().contains(&b'\r'))
        .map(|path| {
            path.strip_prefix(&root)
                .unwrap_or(path)
                .display()
                .to_string()
        })
        .collect();
    assert!(with_cr.is_empty(), "files with \\r: {with_cr:?}");
}
