//! Gzip packing of the report logs TeReGen's artifact cap would refuse, and
//! the reader that undoes it.
//!
//! [`pack_oversized`] replaces every `.log` over [`MAX_API_BODY`] in the
//! install-log directory and `results/` with `<name>.log.gz`, so `commit` can
//! upload it; [`maybe_gunzip`] lets a reader take either form.

use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::bufread::MultiGzDecoder;
use flate2::write::GzEncoder;
use mtui_datasources::MAX_API_BODY;
use thiserror::Error;

use crate::commit_upload::{CHECKERS_LOG, RESULTS_DIR};

/// The suffix a packed log gains.
pub const GZ_SUFFIX: &str = ".gz";

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// A filesystem failure while packing `path`.
#[derive(Debug, Error)]
#[error("packing {}: {source}", path.display())]
pub struct PackError {
    /// The file being packed or removed.
    pub path: PathBuf,
    /// The underlying failure.
    #[source]
    pub source: io::Error,
}

/// Packs every `.log` over [`MAX_API_BODY`] directly under
/// `<report_wd>/<install_logs>/` and `<report_wd>/results/` into
/// `<name>.log.gz`, replacing a stale one, and removes the plain file.
/// `checkers.log` is never packed. A `.log.gz` beside a `.log` within the cap
/// is removed: the plain file was written after it. Returns the packed files.
/// Blocking; rerunning it is a no-op.
///
/// # Errors
///
/// The first [`PackError`]; files packed before it stay packed.
pub fn pack_oversized(report_wd: &Path, install_logs: &Path) -> Result<Vec<PathBuf>, PackError> {
    pack_over(report_wd, install_logs, MAX_API_BODY as u64)
}

pub(crate) fn pack_over(
    report_wd: &Path,
    install_logs: &Path,
    cap: u64,
) -> Result<Vec<PathBuf>, PackError> {
    let mut packed = Vec::new();
    for dir in [report_wd.join(install_logs), report_wd.join(RESULTS_DIR)] {
        if !dir.is_dir() {
            continue;
        }
        let failed = |source| PackError {
            path: dir.clone(),
            source,
        };
        for entry in std::fs::read_dir(&dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let plain = entry.path();
            let at = |source| PackError {
                path: plain.clone(),
                source,
            };
            if !entry.file_type().map_err(at)?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_pack_leftover(&name) {
                std::fs::remove_file(&plain).map_err(at)?;
                continue;
            }
            if !name.ends_with(".log") || name == CHECKERS_LOG {
                continue;
            }
            let gz = dir.join(format!("{name}{GZ_SUFFIX}"));
            if entry.metadata().map_err(at)?.len() > cap {
                gzip_file(&plain, &gz).map_err(|source| PackError {
                    path: gz.clone(),
                    source,
                })?;
                std::fs::remove_file(&plain).map_err(at)?;
                packed.push(gz);
            } else if std::fs::symlink_metadata(&gz).is_ok_and(|m| m.is_file()) {
                std::fs::remove_file(&gz).map_err(|source| PackError { path: gz, source })?;
            }
        }
    }
    Ok(packed)
}

/// A temp file [`gzip_file`] left behind when killed mid-write: `collect_artifacts`
/// refuses its name, so it would fail every later `commit`.
fn is_pack_leftover(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")) else {
        return false;
    };
    let mut parts = rest.rsplitn(4, '.');
    let numeric = parts
        .by_ref()
        .take(3)
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .count()
        == 3;
    numeric && parts.next().is_some_and(|base| base.ends_with(".log.gz"))
}

/// Streams `plain` gzipped into `gz` through a temp sibling renamed into place.
fn gzip_file(plain: &Path, gz: &Path) -> io::Result<()> {
    let mut source = BufReader::new(std::fs::File::open(plain)?);
    mtui_config::atomic::write_with(gz, |file| {
        let mut encoder = GzEncoder::new(file, Compression::default());
        io::copy(&mut source, &mut encoder)?;
        encoder.finish().map(drop)
    })
}

/// `reader`, decompressed when its content starts with the gzip magic
/// whatever its name, else as it is.
///
/// # Errors
///
/// The error of the first read.
pub fn maybe_gunzip<'a, R: BufRead + 'a>(mut reader: R) -> io::Result<Box<dyn BufRead + 'a>> {
    let gzipped = loop {
        match reader.fill_buf() {
            Ok(head) => break head.starts_with(&GZIP_MAGIC),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    };
    Ok(if gzipped {
        Box::new(BufReader::new(MultiGzDecoder::new(reader)))
    } else {
        Box::new(reader)
    })
}

/// Deterministic incompressible bytes, for tests that need gzip to fail.
#[cfg(test)]
pub(crate) fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    const CAP: u64 = 64;

    fn write(dir: &Path, rel: &str, content: &[u8]) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        maybe_gunzip(bytes).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    /// Mutation caught: keeping the plain file after packing.
    #[test]
    fn an_oversized_log_round_trips_and_the_plain_file_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let body = b"zypper -n in foo\n".repeat(20);
        write(wd, "install_logs/h1.log", &body);
        write(wd, "results/r.log", &body);
        write(wd, "results/notes.txt", &body);

        let mut packed = pack_over(wd, Path::new("install_logs"), CAP).unwrap();
        packed.sort();
        assert_eq!(
            packed,
            [
                wd.join("install_logs/h1.log.gz"),
                wd.join("results/r.log.gz")
            ]
        );
        for gz in &packed {
            let stored = std::fs::read(gz).unwrap();
            assert!(stored.starts_with(&GZIP_MAGIC));
            assert_eq!(gunzip(&stored), body);
        }
        assert!(!wd.join("install_logs/h1.log").exists());
        assert!(!wd.join("results/r.log").exists());
        assert!(wd.join("results/notes.txt").exists(), "only .log is packed");
        assert!(
            pack_over(wd, Path::new("install_logs"), CAP)
                .unwrap()
                .is_empty()
        );
    }

    /// Mutation caught: `>` relaxed to `>=`.
    #[test]
    fn a_log_of_exactly_the_cap_is_not_packed() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/h1.log", &[b'a'; 64]);
        assert!(
            pack_over(wd, Path::new("install_logs"), CAP)
                .unwrap()
                .is_empty()
        );
        assert!(wd.join("install_logs/h1.log").exists());
    }

    /// Mutation caught: dropping the `checkers.log` exclusion.
    #[test]
    fn checkers_log_is_never_packed() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, CHECKERS_LOG, &[b'c'; 200]);
        write(wd, "results/checkers.log", &[b'c'; 200]);
        assert!(
            pack_over(wd, Path::new("install_logs"), CAP)
                .unwrap()
                .is_empty()
        );
        assert!(wd.join(CHECKERS_LOG).exists());
        assert!(wd.join("results/checkers.log").exists());
    }

    /// Mutation caught: dropping the stale-sibling removal.
    #[test]
    fn a_fresh_plain_log_replaces_a_stale_packed_one() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/h1.log", &[b'a'; 200]);
        pack_over(wd, Path::new("install_logs"), CAP).unwrap();
        write(wd, "install_logs/h1.log", b"small");

        pack_over(wd, Path::new("install_logs"), CAP).unwrap();
        assert!(!wd.join("install_logs/h1.log.gz").exists());
        assert_eq!(
            std::fs::read(wd.join("install_logs/h1.log")).unwrap(),
            b"small"
        );
    }

    #[test]
    fn a_stale_packed_log_is_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/h1.log.gz", b"stale");
        write(wd, "install_logs/h1.log", &[b'b'; 200]);
        pack_over(wd, Path::new("install_logs"), CAP).unwrap();
        let stored = std::fs::read(wd.join("install_logs/h1.log.gz")).unwrap();
        assert_eq!(gunzip(&stored), [b'b'; 200]);
    }

    /// Mutation caught: dropping the leftover removal.
    #[test]
    fn a_killed_packs_temp_file_does_not_block_collection() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let leftovers = [
            write(
                wd,
                "install_logs/.h1.log.gz.4242.1700000000123.0.tmp",
                b"torn",
            ),
            write(wd, "results/.r.log.gz.4242.1700000000456.1.tmp", b"torn"),
        ];
        write(wd, "install_logs/h1.log", &[b'a'; 200]);

        pack_over(wd, Path::new("install_logs"), CAP).unwrap();
        let collected =
            crate::commit_upload::collect_artifacts(wd, Path::new("install_logs")).unwrap();
        let names: Vec<_> = collected.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["h1.log.gz"]);
        for leftover in leftovers {
            assert!(!leftover.exists(), "{}", leftover.display());
        }
    }

    #[test]
    fn only_the_packs_own_temp_names_count_as_leftovers() {
        assert!(is_pack_leftover(".h1.log.gz.1.2.3.tmp"));
        assert!(!is_pack_leftover(".notes.tmp"));
        assert!(!is_pack_leftover(".h1.log.1.2.3.tmp"));
        assert!(!is_pack_leftover(".h1.log.gz.1.x.3.tmp"));
        assert!(!is_pack_leftover("h1.log.gz.1.2.3.tmp"));
    }

    #[test]
    fn plain_bytes_read_unchanged() {
        assert_eq!(gunzip(b"plain\n"), b"plain\n");
        assert_eq!(gunzip(b""), b"");
    }

    #[test]
    fn noise_does_not_compress() {
        let data = noise(7, 4096);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        io::Write::write_all(&mut enc, &data).unwrap();
        assert!(enc.finish().unwrap().len() > data.len());
    }
}
