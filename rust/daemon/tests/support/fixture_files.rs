use std::path::Path;

/// Uses Windows directory junctions without requiring privilege to create file symlinks.
#[cfg(windows)]
pub fn link_directory(link: &Path, destination: &Path) {
    let output = std::process::Command::new("node")
        .args([
            "-e",
            "require('node:fs').symlinkSync(process.argv[2], process.argv[1], 'junction')",
        ])
        .arg(link)
        .arg(destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Creates the same external directory alias on POSIX test systems.
#[cfg(unix)]
pub fn link_directory(link: &Path, destination: &Path) {
    std::os::unix::fs::symlink(destination, link).unwrap();
}
