//! Compare two independently collected evidence files without network access.
use fulling_api::health::valid_revision;
use serde::Deserialize;
use std::{env, fs, io::Read, path::Path, process::ExitCode};

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u8,
    revision: String,
    platform: String,
    manifest_digest: String,
}

fn parse(bytes: &[u8]) -> Option<Record> {
    // Serde's derived struct also accepts positional arrays.
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let r: Record = serde_json::from_slice(bytes).ok()?;
    let hash = r.manifest_digest.strip_prefix("sha256:")?;
    (r.schema_version == 1
        && valid_revision(&r.revision)
        && matches!(r.platform.as_str(), "linux/amd64" | "linux/arm64")
        && hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && hash.bytes().any(|b| b != b'0'))
    .then_some(r)
}

fn read(path: &Path) -> Option<Record> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(16385)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 16384 {
        return None;
    }
    parse(&bytes)
}

/// Two spellings of one file are one piece of evidence, not two
/// independent ones, so an alias must not be compared with itself.
fn same_file(release: &Path, running: &Path) -> bool {
    if let (Ok(release), Ok(running)) = (fs::canonicalize(release), fs::canonicalize(running))
        && release == running
    {
        return true;
    }
    same_inode(release, running)
}

#[cfg(unix)]
fn same_inode(release: &Path, running: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(release), fs::metadata(running)) {
        (Ok(release), Ok(running)) => {
            release.dev() == running.dev() && release.ino() == running.ino()
        }
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_inode(_release: &Path, _running: &Path) -> bool {
    false
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let pair = match args.as_slice() {
        [release, running] if !same_file(Path::new(release), Path::new(running)) => {
            read(Path::new(release)).zip(read(Path::new(running)))
        }
        _ => None,
    };
    let (label, code) = match pair {
        Some((a, b)) if a == b => ("match", 0),
        Some(_) => ("mismatch", 1),
        None => ("unknown", 2),
    };
    println!("{label}");
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_catches_path_aliases() {
        let dir = env::temp_dir().join(format!("fulling-compare-release-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let release = dir.join("release.json");
        let running = dir.join("running.json");
        fs::write(&release, b"{}").unwrap();
        fs::write(&running, b"{}").unwrap();
        assert!(same_file(&release, &release));
        assert!(same_file(&release, &dir.join("./release.json")));
        assert!(!same_file(&release, &running));
        let hard = dir.join("hard.json");
        fs::hard_link(&release, &hard).unwrap();
        assert!(same_file(&release, &hard));
        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&release, &link).unwrap();
            assert!(same_file(&release, &link));
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
