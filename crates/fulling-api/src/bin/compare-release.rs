//! Compare two independently collected evidence files without network access.
use fulling_api::health::valid_revision;
use serde::Deserialize;
use std::{env, fs::File, io::Read, path::Path, process::ExitCode};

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
    File::open(path)
        .ok()?
        .take(16385)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 16384 {
        return None;
    }
    parse(&bytes)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let pair = match args.as_slice() {
        [release, running] if release != running => {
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
