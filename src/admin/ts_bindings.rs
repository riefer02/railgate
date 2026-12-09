//! Test-only helpers for the checked-in TypeScript bindings.
//!
//! Generation writes the source tree only through the explicit
//! `write_typescript_bindings` tests. The normal `cargo test` path exports into
//! a temporary directory and compares it with the checked-in tree, so a test
//! run never edits the working copy.

use std::path::{Path, PathBuf};

use ts_rs::{Config, ExportError, TS};

pub(crate) fn assert_current(
    expected: &Path,
    export: impl FnOnce(&Config) -> Result<(), ExportError>,
) {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let config = Config::default()
        .with_out_dir(temporary.path())
        .with_large_int("number");

    export(&config).expect("export bindings");

    let expected_files = files(expected);
    let actual_files = files(temporary.path());
    assert_eq!(
        expected_files, actual_files,
        "generated file set differs; run `just js-types`"
    );

    for relative in expected_files {
        let expected = std::fs::read(expected.join(&relative)).expect("read checked-in binding");
        let actual =
            std::fs::read(temporary.path().join(&relative)).expect("read temporary binding");

        assert_eq!(
            String::from_utf8_lossy(&expected),
            String::from_utf8_lossy(&actual),
            "{} is stale; run `just js-types`",
            relative.display()
        );
    }
}

pub(crate) fn write(directory: &Path, export: impl FnOnce(&Config) -> Result<(), ExportError>) {
    let _ = std::fs::remove_dir_all(directory);
    std::fs::create_dir_all(directory).expect("create binding directory");

    export(
        &Config::default()
            .with_out_dir(directory)
            .with_large_int("number"),
    )
    .expect("export bindings");
}

pub(crate) fn export_all<T: TS + 'static>(config: &Config) -> Result<(), ExportError> {
    T::export_all(config)
}

fn files(root: &Path) -> Vec<PathBuf> {
    fn walk(base: &Path, directory: &Path, files: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, files);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "ts")
                && let Ok(relative) = path.strip_prefix(base)
            {
                files.push(relative.to_path_buf());
            }
        }
    }

    let mut files = Vec::new();
    walk(root, root, &mut files);
    files.sort();
    files
}
