pub mod desktop;
pub mod install;
pub mod lock;
pub mod session;
pub mod web;

/// Another test starting a program shares every open file for a moment, and Linux refuses to run a file that is open for writing.
/// So a separate process writes it.
#[cfg(all(test, unix))]
pub(crate) fn write_program(path: &std::path::Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let source = path.with_extension("source");
    std::fs::write(&source, text).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        std::process::Command::new("cp")
            .arg(&source)
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}
