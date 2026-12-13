use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

const FILE_LIMIT: u64 = 1024 * 1024;
const MAX_FILES: usize = 1024;

pub(in crate::core) struct Trust<'a> {
    bundle: &'a Path,
    indexed: Option<&'a Path>,
}

impl<'a> Trust<'a> {
    pub(in crate::core) fn system(bundle: &'a Path) -> Self {
        Self {
            bundle,
            indexed: indexed(bundle),
        }
    }

    pub(super) fn configure(&self, command: &mut Command) {
        match self.indexed {
            Some(directory) => command.args(["-no-CAfile", "-CApath"]).arg(directory),
            None => command.arg("-CAfile").arg(self.bundle),
        };
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    pub(super) fn bundle(&self) -> &Path {
        self.bundle
    }
}

fn indexed(bundle: &Path) -> Option<&Path> {
    let directory = bundle.parent()?;
    let mut indexed = HashSet::new();
    let mut count = 0;
    for entry in fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        if !index_name(entry.file_name().as_encoded_bytes()) {
            continue;
        }
        count += 1;
        if count > MAX_FILES {
            return None;
        }
        certificates(&entry.path(), &mut indexed)?;
    }
    let mut bundled = HashSet::new();
    if indexed.is_empty() {
        return None;
    }
    certificates(bundle, &mut bundled)?;
    // The indexed directory is optional. Select it only if it supplies the
    // same trust anchors as the configured system bundle.
    (indexed == bundled).then_some(directory)
}

fn index_name(name: &[u8]) -> bool {
    name.len() >= 10
        && name[..8].iter().all(u8::is_ascii_hexdigit)
        && name[8] == b'.'
        && name[9..].iter().all(u8::is_ascii_digit)
}

fn certificates(path: &Path, set: &mut HashSet<[u8; 32]>) -> Option<()> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > FILE_LIMIT {
        return None;
    }
    let mut reader = BufReader::with_capacity(4096, File::open(path).ok()?.take(FILE_LIMIT + 1));
    let mut cert: Option<Sha256> = None;
    let mut found = false;
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).ok()? != 0 {
        match line.trim_ascii() {
            b"-----BEGIN CERTIFICATE-----" if cert.is_none() => cert = Some(Sha256::new()),
            b"-----END CERTIFICATE-----" => {
                set.insert(cert.take()?.finalize().into());
                found = true;
            }
            bytes => {
                if let Some(digest) = &mut cert {
                    digest.update(bytes);
                }
            }
        }
        line.clear();
    }
    (found && cert.is_none() && reader.get_ref().limit() > 0).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_different_index_falls_back_to_the_bundle() {
        let dir = std::env::temp_dir().join(format!("wrt-trust-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let bundle = dir.join("system.pem");
        let index = dir.join("1abc1234.0");
        let pem = "-----BEGIN CERTIFICATE-----\nABCD\n-----END CERTIFICATE-----\n";
        fs::write(&bundle, pem).unwrap();
        assert_eq!(Trust::system(&bundle).indexed, None);

        fs::write(&index, pem.replace("ABCD", "BBBB")).unwrap();
        assert_eq!(Trust::system(&bundle).indexed, None);

        fs::write(&index, pem.replace("ABCD", "AB\nCD")).unwrap();
        assert_eq!(Trust::system(&bundle).indexed, Some(dir.as_path()));
        fs::remove_dir_all(dir).unwrap();
    }
}
