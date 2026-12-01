use crate::{Error, Ffmpeg, ProcessOutput, Result};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::time::Duration;

/// Display versions of the configured binaries, taken from the first line of `-version`.
#[derive(Clone, Debug, Serialize)]
pub struct Versions {
    /// FFmpeg's release number, such as `7.1`, or its build token when it has no release
    /// number. `unknown` when the banner can't be read.
    pub ffmpeg: String,
    /// FFprobe's release number or build token, read like `ffmpeg`.
    pub ffprobe: String,
}

/// Protocol names from a binary's `-protocols` listing, sorted and deduplicated.
#[derive(Clone, Debug, Serialize)]
pub struct Protocols {
    /// Protocols the binary can read from, listed under `Input:`.
    pub input: Vec<String>,
    /// Protocols the binary can write to, listed under `Output:`.
    pub output: Vec<String>,
}

/// Result of the write check under the engine's temporary files root.
#[derive(Clone, Debug, Serialize)]
pub struct TemporaryRoot {
    /// Whether a test file could be written and removed. Always `true` in a returned report,
    /// because a failed check returns an error instead.
    pub writable: bool,
}

/// Explains what the hardware listings do and don't prove.
#[derive(Clone, Debug, Serialize)]
pub struct Hardware {
    /// Whether a hardware device was opened. Always `false`: the report lists compiled-in
    /// accelerators without testing a device.
    pub device_usability_tested: bool,
    /// A fixed explanation that devices, drivers and permissions need a separate check.
    pub note: &'static str,
}

/// Compiled features reported by the configured FFmpeg and FFprobe executables.
#[derive(Clone, Debug, Serialize)]
pub struct Capabilities {
    /// Display versions of both binaries.
    pub versions: Versions,
    /// Encoder names from `ffmpeg -encoders`, sorted.
    pub encoders: Vec<String>,
    /// Muxer names from `ffmpeg -muxers`, sorted, with comma-separated aliases listed separately.
    pub muxers: Vec<String>,
    /// Filter names from `ffmpeg -filters`, sorted.
    pub filters: Vec<String>,
    /// Bitstream filter names from `ffmpeg -bsfs`, sorted.
    pub bitstream_filters: Vec<String>,
    /// Hardware acceleration methods from `ffmpeg -hwaccels`, sorted. May be empty.
    pub hardware_accelerators: Vec<String>,
    /// Input and output protocols from `ffmpeg -protocols`.
    pub protocols: Protocols,
    /// Input and output protocols from `ffprobe -protocols`.
    pub ffprobe_protocols: Protocols,
    /// Result of the temporary files root write check.
    pub temporary_root: TemporaryRoot,
    /// Notes on the limits of the hardware listings.
    pub hardware: Hardware,
}

impl Ffmpeg {
    /// Inspect both tools and verify a write and removal under the configured temporary root.
    pub fn doctor(&self) -> Result<Capabilities> {
        self.capabilities()
    }

    /// Inspects both binaries and checks the temporary root, like [`Ffmpeg::doctor`]. The
    /// whole inspection runs within 120 seconds or the engine's timeout, whichever is shorter,
    /// and each listing within 15 seconds and 2 MiB of output.
    pub fn capabilities(&self) -> Result<Capabilities> {
        super::with_budget(self, Duration::from_secs(120), Capabilities::inspect)
    }
}

impl Capabilities {
    fn inspect(mut engine: Ffmpeg) -> Result<Self> {
        let (ffmpeg, ffprobe) = engine.versions().map_err(binary_error)?;
        let versions = Versions {
            ffmpeg: version_token(&ffmpeg, "ffmpeg"),
            ffprobe: version_token(&ffprobe, "ffprobe"),
        };
        let limit = Duration::from_secs(15);
        engine.config.timeout = Some(engine.config.timeout.map_or(limit, |t| t.min(limit)));
        engine.config.max_output_bytes = engine.config.max_output_bytes.min(2 * 1024 * 1024);
        let listing =
            |flag: &str| capture(engine.ffmpeg_info(&["-hide_banner".into(), flag.into()]));
        let encoders = parse_list(List::Encoders, &listing("-encoders")?)?;
        let muxers = parse_list(List::Muxers, &listing("-muxers")?)?;
        let filters = parse_list(List::Filters, &listing("-filters")?)?;
        let bitstream_filters = parse_list(List::Bsfs, &listing("-bsfs")?)?;
        let hardware_accelerators = parse_list(List::Hwaccels, &listing("-hwaccels")?)?;
        let protocols = parse_protocols(&listing("-protocols")?)?;
        let probe_listing =
            capture(engine.run_probe(&["-hide_banner".into(), "-protocols".into()]))?;
        let ffprobe_protocols = parse_protocols(&probe_listing)?;

        let check_root = || -> std::io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&engine.config.temporary_files_root)?;
            file.write_all(b"ok")?;
            file.flush()?;
            file.close()
        };
        check_root().map_err(|e| {
            std::io::Error::new(e.kind(), "Cannot write to the temporary media root")
        })?;
        Ok(Capabilities {
            versions,
            encoders,
            muxers,
            filters,
            bitstream_filters,
            hardware_accelerators,
            protocols,
            ffprobe_protocols,
            temporary_root: TemporaryRoot { writable: true },
            hardware: Hardware {
                device_usability_tested: false,
                note: "The listings describe compiled-in support. Device, driver, permission and runtime availability require a separate check.",
            },
        })
    }

    /// Display versions of FFmpeg and FFprobe.
    pub fn versions(&self) -> &Versions {
        &self.versions
    }

    /// Lists the names in one category: `encoders`, `muxers`, `filters`, `bitstream_filters`,
    /// `hardware_accelerators`, `input_protocols`, `output_protocols`,
    /// `ffprobe_input_protocols` or `ffprobe_output_protocols`. Fails for any other category.
    pub fn available(&self, category: &str) -> Result<&[String]> {
        Ok(match category {
            "encoders" => &self.encoders,
            "muxers" => &self.muxers,
            "filters" => &self.filters,
            "bitstream_filters" => &self.bitstream_filters,
            "hardware_accelerators" => &self.hardware_accelerators,
            "input_protocols" => &self.protocols.input,
            "output_protocols" => &self.protocols.output,
            "ffprobe_input_protocols" => &self.ffprobe_protocols.input,
            "ffprobe_output_protocols" => &self.ffprobe_protocols.output,
            _ => return Err(Error::invalid("Unknown capability category")),
        })
    }

    /// Whether the category lists exactly this name. `false` for an unknown category, which
    /// [`Capabilities::available`] describes.
    pub fn has(&self, category: &str, name: &str) -> bool {
        self.available(category)
            .is_ok_and(|list| list.iter().any(|n| n == name))
    }

    /// Returns the required names each category lacks, keyed by category. Satisfied categories
    /// are omitted, so an empty map means everything is available. Fails for an unknown
    /// category or a name that isn't 1 to 128 ASCII letters, digits, `_`, `.` or `-`.
    pub fn missing<K, V, S>(
        &self,
        requirements: impl IntoIterator<Item = (K, V)>,
    ) -> Result<BTreeMap<String, Vec<String>>>
    where
        K: AsRef<str>,
        V: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut missing = BTreeMap::<String, Vec<String>>::new();
        for (category, names) in requirements {
            let category = category.as_ref();
            let available = self.available(category)?;
            for name in names {
                let name = name.as_ref();
                if !(1..=128).contains(&name.len())
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
                {
                    return Err(Error::invalid("Invalid capability requirement name"));
                }
                if !available.iter().any(|n| n == name) {
                    missing
                        .entry(category.into())
                        .or_default()
                        .push(name.into());
                }
            }
        }
        Ok(missing)
    }

    /// Returns `self` when every required name is available, and an error otherwise. Takes
    /// the same requirements as [`Capabilities::missing`].
    pub fn require<K, V, S>(&self, requirements: impl IntoIterator<Item = (K, V)>) -> Result<&Self>
    where
        K: AsRef<str>,
        V: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if self.missing(requirements)?.is_empty() {
            Ok(self)
        } else {
            Err(Error::invalid(
                "Required compiled-in media capabilities are missing",
            ))
        }
    }
}

fn binary_error(error: Error) -> Error {
    match error {
        Error::Process { .. } => Error::invalid("Cannot inspect media binary capabilities"),
        Error::Io(e) => {
            std::io::Error::new(e.kind(), "Cannot inspect configured media binary").into()
        }
        other => other,
    }
}

pub(super) fn require_input_protocols(engine: &Ffmpeg, whitelist: &str) -> Result<()> {
    if whitelist == "file" {
        return Ok(());
    }
    let mut engine = engine.clone();
    engine.config.max_output_bytes = engine.config.max_output_bytes.min(65536);
    let output = capture(engine.run_probe(&["-hide_banner".into(), "-protocols".into()]))?;
    let (input, _) = protocol_directions(&output)?;
    if whitelist
        .split(',')
        .all(|required| input.split_whitespace().any(|name| name == required))
    {
        Ok(())
    } else {
        Err(Error::invalid("FFprobe lacks a required input protocol"))
    }
}

fn capture(result: Result<ProcessOutput>) -> Result<String> {
    let output = result.map_err(binary_error)?;
    String::from_utf8(output.stdout).map_err(|_| Error::invalid("Invalid media capability listing"))
}

// Validation belongs to the engine. Only the display token belongs in the report.
fn version_token(text: &str, tool: &str) -> String {
    let mut words = text.split_whitespace();
    if words.next() != Some(tool) || words.next() != Some("version") {
        return "unknown".into();
    }
    let Some(token) = words.next() else {
        return "unknown".into();
    };
    let release = token
        .strip_prefix('n')
        .unwrap_or(token)
        .split('-')
        .next()
        .unwrap_or("");
    let parts: Vec<_> = release.split('.').collect();
    if (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return release.into();
    }
    if token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+~-".contains(&b))
    {
        return token.into();
    }
    "unknown".into()
}

#[derive(Clone, Copy, PartialEq)]
enum List {
    Encoders,
    Muxers,
    Filters,
    Bsfs,
    Hwaccels,
}

fn parse_list(kind: List, output: &str) -> Result<Vec<String>> {
    let mut lines = output.trim_start().lines();
    let header = lines.next().unwrap_or_default().trim_end();
    let (headers, row): (&[&str], &str) = match kind {
        List::Encoders => (
            &["Encoders:"],
            r"^\s*[VAS][A-Z.]{5}\s+([A-Za-z0-9_,-]+)\s+\S",
        ),
        List::Muxers => (
            &["Formats:", "File formats:", "Muxers:"],
            r"^\s*D?Ed?\s+([A-Za-z0-9_,-]+)\s+\S",
        ),
        List::Filters => (
            &["Filters:"],
            r"^\s*[TSC.]{2,3}\s+([A-Za-z0-9_]+)\s+\S+\s+\S",
        ),
        List::Bsfs => (&["Bitstream filters:"], r"^\s*([A-Za-z0-9_]+)\s*$"),
        List::Hwaccels => (
            &["Hardware acceleration methods:"],
            r"^\s*([A-Za-z0-9_]+)\s*$",
        ),
    };
    if !headers.contains(&header) {
        return Err(Error::invalid("Invalid media capability listing"));
    }

    let row = Regex::new(row).expect("static FFmpeg listing expression");
    let mut names = BTreeSet::new();
    for line in lines {
        if let Some(fields) = row.captures(line) {
            names.extend(
                fields[1]
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    if names.is_empty() && kind != List::Hwaccels {
        return Err(Error::invalid("Empty media capability listing"));
    }
    Ok(names.into_iter().collect())
}

fn protocol_directions(output: &str) -> Result<(&str, &str)> {
    let invalid = || Error::invalid("Invalid media protocol listing");
    let (_, directions) = output.split_once("Input:").ok_or_else(invalid)?;
    directions.split_once("Output:").ok_or_else(invalid)
}

fn parse_protocols(output: &str) -> Result<Protocols> {
    let invalid = || Error::invalid("Invalid media protocol listing");
    let (input, output) = protocol_directions(output)?;
    let names = |section: &str| -> Result<Vec<String>> {
        let mut set = BTreeSet::new();
        for name in section.split_whitespace() {
            if !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                return Err(invalid());
            }
            set.insert(name.to_owned());
        }
        if set.is_empty() {
            return Err(invalid());
        }
        Ok(set.into_iter().collect())
    };
    Ok(Protocols {
        input: names(input)?,
        output: names(output)?,
    })
}
