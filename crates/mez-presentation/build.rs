//! Package-local source contribution to the product's projection fingerprint.

use sha2::{Digest, Sha256};

fn main() -> std::io::Result<()> {
    let mut digest = Sha256::new();
    for path in [
        "build.rs",
        "src/detached.rs",
        "src/source_copy.rs",
        "src/style.rs",
        "src/terminal_feed.rs",
    ] {
        println!("cargo:rerun-if-changed={path}");
        let bytes = std::fs::read(path)?;
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    let hex = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    println!("cargo::metadata=sha256={hex}");
    Ok(())
}
