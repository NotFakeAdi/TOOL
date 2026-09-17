//! Host-disk guard.
//!
//! The development host has a hard storage ceiling that the WSL filesystem
//! hides: WSL reports roughly 950 GB free, but its virtual disk lives on the
//! Windows C: drive, which had about 22 GB free at the end of Phase 1
//! (`docs/18-environment.md` §2.1). Anything that writes large artefacts —
//! build output, program dumps, fixture corpora — must measure the *host*
//! drive and refuse to continue below a floor, rather than silently filling
//! it.
//!
//! The measurement shells out to `df` and `du`, which exist on the WSL and CI
//! hosts this workspace supports. Parsing is pure and tested separately from
//! the process calls.

use std::fmt;
use std::path::Path;
use std::process::Command;

use thiserror::Error;

/// One gibibyte, in bytes.
pub const GIB: u64 = 1024 * 1024 * 1024;

/// Default warning floor for free space on the host drive.
pub const DEFAULT_WARN_BYTES: u64 = 15 * GIB;

/// Default refusal floor. Below this, writers must stop.
pub const DEFAULT_FAIL_BYTES: u64 = 8 * GIB;

/// Why a measurement failed.
#[derive(Debug, Error)]
pub enum StorageError {
    /// The measuring command could not be run.
    #[error("could not run `{command}`: {source}")]
    Spawn {
        /// The command.
        command: &'static str,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The command ran but failed.
    #[error("`{command}` failed: {stderr}")]
    Failed {
        /// The command.
        command: &'static str,
        /// What it printed.
        stderr: String,
    },
    /// The output was not in the expected shape.
    #[error("could not parse `{command}` output: {output:?}")]
    Parse {
        /// The command.
        command: &'static str,
        /// The unparseable output.
        output: String,
    },
    /// Free space is below the refusal floor.
    #[error(
        "refusing to continue: {free} free on {path}, below the floor of {floor} (docs/18-environment.md §2.1)"
    )]
    BelowFloor {
        /// The measured path.
        path: String,
        /// Free bytes, formatted.
        free: Bytes,
        /// The floor, formatted.
        floor: Bytes,
    },
}

/// A byte count that formats as GiB/MiB for humans.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bytes(pub u64);

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MIB: u64 = 1024 * 1024;
        // Integer formatting only: tenths of a unit, rounded down.
        if self.0 >= GIB {
            write!(f, "{}.{} GiB", self.0 / GIB, (self.0 % GIB) * 10 / GIB)
        } else if self.0 >= MIB {
            write!(f, "{}.{} MiB", self.0 / MIB, (self.0 % MIB) * 10 / MIB)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}

/// Free and total space of the filesystem holding a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    /// Bytes available to an unprivileged writer.
    pub available: u64,
    /// Filesystem size.
    pub size: u64,
}

/// How free space compares with the floors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Comfortably above the warning floor.
    Ok,
    /// Below the warning floor, above the refusal floor.
    Low,
    /// Below the refusal floor.
    Critical,
}

/// Warning and refusal floors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Floors {
    /// Warn below this many free bytes.
    pub warn: u64,
    /// Refuse below this many free bytes.
    pub fail: u64,
}

impl Default for Floors {
    fn default() -> Self {
        Self {
            warn: DEFAULT_WARN_BYTES,
            fail: DEFAULT_FAIL_BYTES,
        }
    }
}

impl Floors {
    /// Classify a measurement.
    #[must_use]
    pub const fn classify(&self, space: DiskSpace) -> Verdict {
        if space.available < self.fail {
            Verdict::Critical
        } else if space.available < self.warn {
            Verdict::Low
        } else {
            Verdict::Ok
        }
    }
}

/// Parse `df -B1 --output=avail,size <path>` output.
///
/// # Errors
/// [`StorageError::Parse`] if the second line does not hold two integers.
pub fn parse_df(output: &str) -> Result<DiskSpace, StorageError> {
    let parse_error = || StorageError::Parse {
        command: "df",
        output: output.to_owned(),
    };
    let line = output.lines().nth(1).ok_or_else(parse_error)?;
    let mut fields = line.split_whitespace();
    let available = fields
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(parse_error)?;
    let size = fields
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(parse_error)?;
    Ok(DiskSpace { available, size })
}

/// Parse `du -sb <path>` output.
///
/// # Errors
/// [`StorageError::Parse`] if the first field is not an integer.
pub fn parse_du(output: &str) -> Result<u64, StorageError> {
    output
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| StorageError::Parse {
            command: "du",
            output: output.to_owned(),
        })
}

fn run(command: &'static str, args: &[&str], path: &Path) -> Result<String, StorageError> {
    let output = Command::new(command)
        .args(args)
        .arg(path)
        .output()
        .map_err(|source| StorageError::Spawn { command, source })?;
    if !output.status.success() {
        return Err(StorageError::Failed {
            command,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Measure the filesystem holding `path`.
///
/// # Errors
/// If `df` cannot be run or its output cannot be parsed.
pub fn disk_space(path: &Path) -> Result<DiskSpace, StorageError> {
    parse_df(&run("df", &["-B1", "--output=avail,size"], path)?)
}

/// Total size of a directory tree, in bytes.
///
/// # Errors
/// If `du` cannot be run or its output cannot be parsed.
pub fn tree_size(path: &Path) -> Result<u64, StorageError> {
    parse_du(&run("du", &["-sb"], path)?)
}

/// Refuse to continue when the filesystem holding `path` is below `floor`.
///
/// Writers call this before each batch of writes, so a long-running job stops
/// at the floor instead of consuming the last of the host drive.
///
/// # Errors
/// [`StorageError::BelowFloor`], or a measurement error. A measurement error
/// is also a refusal: not knowing is not permission.
pub fn ensure_above(path: &Path, floor: u64) -> Result<DiskSpace, StorageError> {
    let space = disk_space(path)?;
    if space.available < floor {
        return Err(StorageError::BelowFloor {
            path: path.display().to_string(),
            free: Bytes(space.available),
            floor: Bytes(floor),
        });
    }
    Ok(space)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn df_output_is_parsed() {
        let out = "     Avail        1B-blocks\n33810284544 391016296448\n";
        assert_eq!(
            parse_df(out).unwrap(),
            DiskSpace {
                available: 33_810_284_544,
                size: 391_016_296_448
            }
        );
    }

    #[test]
    fn malformed_df_output_is_an_error_not_a_zero() {
        for bad in [
            "",
            "Avail 1B-blocks\n",
            "Avail 1B-blocks\nabc 123\n",
            "h\n12\n",
        ] {
            assert!(
                matches!(parse_df(bad), Err(StorageError::Parse { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn du_output_is_parsed() {
        assert_eq!(
            parse_du("2362232012\t/home/x/target\n").unwrap(),
            2_362_232_012
        );
        assert!(parse_du("du: cannot access").is_err());
    }

    #[test]
    fn floors_classify_in_order() {
        let floors = Floors {
            warn: 15 * GIB,
            fail: 8 * GIB,
        };
        let at = |gib: u64| DiskSpace {
            available: gib * GIB,
            size: 400 * GIB,
        };
        assert_eq!(floors.classify(at(32)), Verdict::Ok);
        assert_eq!(floors.classify(at(15)), Verdict::Ok);
        assert_eq!(floors.classify(at(14)), Verdict::Low);
        assert_eq!(floors.classify(at(8)), Verdict::Low);
        assert_eq!(floors.classify(at(7)), Verdict::Critical);
    }

    #[test]
    fn bytes_format_without_floats() {
        assert_eq!(Bytes(33_810_284_544).to_string(), "31.4 GiB");
        assert_eq!(Bytes(5 * 1024 * 1024 + 512 * 1024).to_string(), "5.5 MiB");
        assert_eq!(Bytes(12).to_string(), "12 B");
    }

    #[test]
    fn the_real_filesystem_can_be_measured() {
        // Runs on the supported hosts (WSL, CI). A failure here means the
        // guard cannot protect anything, which must be loud.
        let space = disk_space(Path::new(".")).expect("df must work on a supported host");
        assert!(space.size > 0);
        assert!(space.available <= space.size);
    }

    #[test]
    fn an_impossible_floor_refuses() {
        let err = ensure_above(Path::new("."), u64::MAX).unwrap_err();
        assert!(matches!(err, StorageError::BelowFloor { .. }), "{err}");
    }
}
