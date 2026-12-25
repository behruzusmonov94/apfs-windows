//! The macOS-made test image, shared by the tests of several crates.

use std::{fs, path::PathBuf, process::Command, sync::Mutex};

use sha2::{Digest, Sha256};

static BUILD: Mutex<()> = Mutex::new(());

pub fn image(case_sensitive: bool) -> PathBuf {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/make-test-image.sh");
    let name = if case_sensitive { "Case-sensitive APFS" } else { "APFS" };
    // Rebuild whenever the script changes.
    let version = format!("{:x}", Sha256::digest(fs::read(script).unwrap()));
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{case_sensitive}-{}", &version[..12]));
    let _guard = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    if !dir.join("manifest.txt").exists() {
        let _ = fs::remove_dir_all(&dir);
        let status = Command::new(script).arg(&dir).arg(name).status().unwrap();
        assert!(status.success(), "could not build the test image");
    }
    dir
}
