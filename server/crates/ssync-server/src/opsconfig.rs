//! Operational limits configuration: a small validated TOML file that turns
//! request-budget and in-flight-upload admission on for a process. Enabling
//! never changes status codes for requests within budget; refusals use the
//! standard error envelope with dedicated codes and `Retry-After`.
//!
//! File format (≤16 KiB, optional `[limits]` table; omitted keys use defaults):
//!
//! ```toml
//! [limits]
//! requests_per_second = 20
//! request_burst = 40
//! global_requests_per_second = 200
//! global_request_burst = 400
//! auth_denials_per_second = 10
//! auth_denial_burst = 20
//! uploads_per_credential = 2
//! uploads_global = 8
//! ```
//!
//! The whole file must parse: an unknown key, a duplicate key,
//! or a non-integral value is a startup error, never a partial
//! load. A parse failure never leaves limits partially configured.

use std::path::Path;

pub(crate) const MAX_OPS_CONFIG_BYTES: usize = 16 * 1024;

/// Budget defaults and clamping ranges from the operations roadmap.
pub(crate) const REQUESTS_PER_SECOND_DEFAULT: u64 = 20;
pub(crate) const REQUEST_BURST_DEFAULT: u64 = 40;
pub(crate) const GLOBAL_REQUESTS_PER_SECOND_DEFAULT: u64 = 200;
pub(crate) const GLOBAL_REQUEST_BURST_DEFAULT: u64 = 400;
pub(crate) const AUTH_DENIALS_PER_SECOND_DEFAULT: u64 = 10;
pub(crate) const AUTH_DENIAL_BURST_DEFAULT: u64 = 20;
pub(crate) const UPLOADS_PER_CREDENTIAL_DEFAULT: u64 = 2;
pub(crate) const UPLOADS_GLOBAL_DEFAULT: u64 = 8;
const RATE_MIN: u64 = 1;
const RATE_MAX: u64 = 10_000;
const UPLOAD_MIN: u64 = 1;
const UPLOAD_MAX: u64 = 128;

/// Validated operational limits. Omitted fields use their defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub requests_per_second: u64,
    pub request_burst: u64,
    pub global_requests_per_second: u64,
    pub global_request_burst: u64,
    pub auth_denials_per_second: u64,
    pub auth_denial_burst: u64,
    pub uploads_per_credential: u64,
    pub uploads_global: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            requests_per_second: REQUESTS_PER_SECOND_DEFAULT,
            request_burst: REQUEST_BURST_DEFAULT,
            global_requests_per_second: GLOBAL_REQUESTS_PER_SECOND_DEFAULT,
            global_request_burst: GLOBAL_REQUEST_BURST_DEFAULT,
            auth_denials_per_second: AUTH_DENIALS_PER_SECOND_DEFAULT,
            auth_denial_burst: AUTH_DENIAL_BURST_DEFAULT,
            uploads_per_credential: UPLOADS_PER_CREDENTIAL_DEFAULT,
            uploads_global: UPLOADS_GLOBAL_DEFAULT,
        }
    }
}

fn clamp(value: u64, min: u64, max: u64, key: &str) -> Result<u64, String> {
    if value < min || value > max {
        return Err(format!("[limits] {key} = {value} outside {min}..={max}"));
    }
    Ok(value)
}

impl Limits {
    /// Validate ranges and invariants (each per-credential setting must not
    /// exceed its global counterpart).
    pub fn validate(self) -> Result<Self, String> {
        let l = Self {
            requests_per_second: clamp(
                self.requests_per_second,
                RATE_MIN,
                RATE_MAX,
                "requests_per_second",
            )?,
            request_burst: clamp(self.request_burst, RATE_MIN, RATE_MAX, "request_burst")?,
            global_requests_per_second: clamp(
                self.global_requests_per_second,
                RATE_MIN,
                RATE_MAX,
                "global_requests_per_second",
            )?,
            global_request_burst: clamp(
                self.global_request_burst,
                RATE_MIN,
                RATE_MAX,
                "global_request_burst",
            )?,
            auth_denials_per_second: clamp(
                self.auth_denials_per_second,
                RATE_MIN,
                RATE_MAX,
                "auth_denials_per_second",
            )?,
            auth_denial_burst: clamp(
                self.auth_denial_burst,
                RATE_MIN,
                RATE_MAX,
                "auth_denial_burst",
            )?,
            uploads_per_credential: clamp(
                self.uploads_per_credential,
                UPLOAD_MIN,
                UPLOAD_MAX,
                "uploads_per_credential",
            )?,
            uploads_global: clamp(
                self.uploads_global,
                UPLOAD_MIN,
                UPLOAD_MAX,
                "uploads_global",
            )?,
        };
        if l.requests_per_second > l.global_requests_per_second
            || l.request_burst > l.global_request_burst
            || l.uploads_per_credential > l.uploads_global
        {
            return Err(
                "[limits] each per-credential setting must not exceed its global counterpart"
                    .to_owned(),
            );
        }
        Ok(l)
    }
}

const KEYS: [&str; 8] = [
    "requests_per_second",
    "request_burst",
    "global_requests_per_second",
    "global_request_burst",
    "auth_denials_per_second",
    "auth_denial_burst",
    "uploads_per_credential",
    "uploads_global",
];

fn parse_table(content: &str) -> Result<[Option<u64>; 8], String> {
    let mut out = [None; 8];
    for (index, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |what: &str| format!("[limits] line {}: {what}", index + 1);
        let Some((key, value)) = line.split_once('=') else {
            return Err(bad("expected `key = value`"));
        };
        let key = key.trim();
        let value = value
            .split('#')
            .next()
            .expect("split always yields one item")
            .trim();
        let Some(slot) = KEYS.iter().position(|k| *k == key) else {
            return Err(bad(&format!("unknown key `{key}`")));
        };
        if out[slot].is_some() {
            return Err(bad(&format!("duplicate key `{key}`")));
        }
        if value.starts_with('+')
            || value.starts_with('-')
            || value.contains('.')
            || value.contains('e')
            || value.contains('E')
        {
            return Err(bad(&format!("`{key}` must be a positive integer")));
        }
        let parsed: u64 = value
            .parse()
            .map_err(|_| bad(&format!("`{key}` must be a positive integer")))?;
        if parsed == 0 {
            return Err(bad(&format!("`{key}` must be a positive integer")));
        }
        out[slot] = Some(parsed);
    }
    Ok(out)
}

fn parse_table_limits(content: &str) -> Result<Limits, String> {
    let values = parse_table(content)?;
    let d = Limits::default();
    Limits {
        requests_per_second: values[0].unwrap_or(d.requests_per_second),
        request_burst: values[1].unwrap_or(d.request_burst),
        global_requests_per_second: values[2].unwrap_or(d.global_requests_per_second),
        global_request_burst: values[3].unwrap_or(d.global_request_burst),
        auth_denials_per_second: values[4].unwrap_or(d.auth_denials_per_second),
        auth_denial_burst: values[5].unwrap_or(d.auth_denial_burst),
        uploads_per_credential: values[6].unwrap_or(d.uploads_per_credential),
        uploads_global: values[7].unwrap_or(d.uploads_global),
    }
    .validate()
}

// ---------------------------------------------------------------- [disk]

/// The `[disk]` table: a single disk-low warning threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk {
    /// `disk_warning_bytes`: 0 disables sampling and notices; nonzero values
    /// must exceed the existing 256 MiB hard floor.
    pub warning_bytes: u64,
}

/// Default threshold when operational telemetry (audit or extended stats) is
/// enabled and the `[disk]` table omits the key.
pub const DISK_WARNING_DEFAULT: u64 = 1_073_741_824;
/// The existing hard floor; a nonzero threshold must exceed it.
pub const DISK_HARD_FLOOR: u64 = 268_435_456;
/// Hysteresis margin: low clears only at threshold + this many bytes.
pub const WATERMARK_CLEAR: u64 = 128 * 1_048_576;

// ---------------------------------------------------------------- [scrub]

/// The `[scrub]` table: the periodic slice pacing for the opt-in bounded
/// live integrity engine. `interval_seconds = 0` (the default) schedules no
/// automatic work; enabling the scrub without this table leaves the periodic
/// driver off, so only explicit local control commands do work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubFile {
    /// `scrub_interval_seconds`: 0 disables the periodic driver; a nonzero
    /// value is clamped by the engine to 1..=86400 seconds.
    pub interval_seconds: u64,
}

/// Periodic pacing bounds (mirrored by the engine).
pub const SCRUB_INTERVAL_MAX: u64 = 86_400;

fn parse_scrub(content: &str) -> Result<ScrubFile, String> {
    let mut interval: Option<u64> = None;
    for (index, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |what: &str| format!("[scrub] line {}: {what}", index + 1);
        let Some((key, value)) = line.split_once('=') else {
            return Err(bad("expected `key = value`"));
        };
        let key = key.trim();
        let value = value
            .split('#')
            .next()
            .expect("split always yields one item")
            .trim();
        if key != "scrub_interval_seconds" {
            return Err(bad(&format!("unknown key `{key}`")));
        }
        if interval.is_some() {
            return Err(bad("duplicate key `scrub_interval_seconds`"));
        }
        if value.starts_with('+')
            || value.starts_with('-')
            || value.contains('.')
            || value.contains('e')
            || value.contains('E')
        {
            return Err(bad(
                "`scrub_interval_seconds` must be a non-negative integer",
            ));
        }
        let parsed: u64 = value
            .parse()
            .map_err(|_| bad("`scrub_interval_seconds` must be a non-negative integer"))?;
        if parsed > SCRUB_INTERVAL_MAX {
            return Err(bad(&format!(
                "`scrub_interval_seconds` must be 0 or at most {SCRUB_INTERVAL_MAX}"
            )));
        }
        interval = Some(parsed);
    }
    Ok(ScrubFile {
        interval_seconds: interval.unwrap_or(0),
    })
}

impl Default for Disk {
    fn default() -> Self {
        Self {
            warning_bytes: DISK_WARNING_DEFAULT,
        }
    }
}

/// A parsed ops config file: the optional `[limits]`, `[disk]` and
/// `[scrub]` tables. The whole file must be valid; any unknown section, key,
/// duplicate or non-integral value is a startup error, never a partial load.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpsFile {
    /// `None` when the file has no `[limits]` section (defaults apply).
    pub limits: Option<Limits>,
    pub disk: Disk,
    pub scrub: ScrubFile,
}

fn parse_disk(content: &str) -> Result<Disk, String> {
    let mut warning: Option<u64> = None;
    for (index, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |what: &str| format!("[disk] line {}: {what}", index + 1);
        let Some((key, value)) = line.split_once('=') else {
            return Err(bad("expected `key = value`"));
        };
        let key = key.trim();
        let value = value
            .split('#')
            .next()
            .expect("split always yields one item")
            .trim();
        if key != "disk_warning_bytes" {
            return Err(bad(&format!("unknown key `{key}`")));
        }
        if warning.is_some() {
            return Err(bad("duplicate key `disk_warning_bytes`"));
        }
        if value.starts_with('+')
            || value.starts_with('-')
            || value.contains('.')
            || value.contains('e')
            || value.contains('E')
        {
            return Err(bad("`disk_warning_bytes` must be a non-negative integer"));
        }
        let parsed: u64 = value
            .parse()
            .map_err(|_| bad("`disk_warning_bytes` must be a non-negative integer"))?;
        if parsed != 0 && parsed <= DISK_HARD_FLOOR {
            return Err(bad(&format!(
                "`disk_warning_bytes` must be 0 or exceed the {DISK_HARD_FLOOR}-byte hard floor"
            )));
        }
        warning = Some(parsed);
    }
    Ok(Disk {
        warning_bytes: warning.unwrap_or(DISK_WARNING_DEFAULT),
    })
}

/// Parse a complete ops config file containing `[limits]` and/or `[disk]`
/// tables.
pub fn parse_ops_config(content: &str) -> Result<OpsFile, String> {
    if content.len() > MAX_OPS_CONFIG_BYTES {
        return Err(format!("[ops] file exceeds {MAX_OPS_CONFIG_BYTES} bytes"));
    }
    let mut limits = String::new();
    let mut disk = String::new();
    let mut scrub = String::new();
    let mut seen_limits = false;
    let mut seen_disk = false;
    let mut seen_scrub = false;
    let mut section: Option<&str> = None;
    let mut any = false;
    for (index, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            match line {
                "[limits]" => {
                    if seen_limits {
                        return Err(format!(
                            "[ops] line {}: duplicate [limits] section",
                            index + 1
                        ));
                    }
                    seen_limits = true;
                    section = Some("limits");
                }
                "[disk]" => {
                    if seen_disk {
                        return Err(format!(
                            "[ops] line {}: duplicate [disk] section",
                            index + 1
                        ));
                    }
                    seen_disk = true;
                    section = Some("disk");
                }
                "[scrub]" => {
                    if seen_scrub {
                        return Err(format!(
                            "[ops] line {}: duplicate [scrub] section",
                            index + 1
                        ));
                    }
                    seen_scrub = true;
                    section = Some("scrub");
                }
                other => {
                    return Err(format!("[ops] line {}: unknown section {other}", index + 1));
                }
            }
            any = true;
            continue;
        }
        let Some(active) = section else {
            return Err(format!("[ops] line {}: key outside a section", index + 1));
        };
        let target = match active {
            "limits" => &mut limits,
            "scrub" => &mut scrub,
            _ => &mut disk,
        };
        target.push_str(raw);
        target.push('\n');
        any = true;
    }
    if !any {
        return Err("[ops] missing [limits], [disk] or [scrub] section".to_owned());
    }
    Ok(OpsFile {
        limits: if seen_limits {
            Some(parse_table_limits(&limits)?)
        } else {
            None
        },
        disk: parse_disk(&disk)?,
        scrub: if seen_scrub {
            parse_scrub(&scrub)?
        } else {
            ScrubFile::default()
        },
    })
}

/// Read and validate an ops config file from disk.
pub fn load_ops_config(path: &Path) -> Result<OpsFile, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("[ops] {}: {e}", path.display()))?;
    let content = str::from_utf8(&bytes).map_err(|_| "[ops] file is not valid UTF-8".to_owned())?;
    parse_ops_config(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &str = "\
[limits]
requests_per_second = 20
request_burst = 40
global_requests_per_second = 200
global_request_burst = 400
auth_denials_per_second = 10
auth_denial_burst = 20
uploads_per_credential = 2
uploads_global = 8
";

    #[test]
    fn parses_a_complete_table() {
        assert_eq!(
            parse_ops_config(ALL).unwrap().limits,
            Some(Limits::default())
        );
        assert_eq!(
            parse_ops_config(&ALL.replace("uploads_global = 8", "uploads_global = 8 # ceiling"))
                .unwrap()
                .limits,
            Some(Limits::default())
        );
    }

    #[test]
    fn missing_keys_use_defaults() {
        for key in KEYS {
            let text: String = ALL
                .lines()
                .filter(|l| !l.starts_with(key))
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                parse_ops_config(&text).unwrap().limits,
                Some(Limits::default()),
                "missing {key}"
            );
        }
    }

    #[test]
    fn scrub_table_defaults_to_no_periodic_driver_and_validates_bounds() {
        // No [scrub] section: the default (0, driver off).
        assert_eq!(parse_ops_config(ALL).unwrap().scrub, ScrubFile::default());
        // Explicit 0 is allowed and means the driver stays off.
        let both = format!("{ALL}[scrub]\nscrub_interval_seconds = 0\n");
        assert_eq!(
            parse_ops_config(&both).unwrap().scrub,
            ScrubFile {
                interval_seconds: 0
            }
        );
        let periodic = format!("{ALL}[scrub]\nscrub_interval_seconds = 600 # ten minutes\n");
        assert_eq!(
            parse_ops_config(&periodic).unwrap().scrub,
            ScrubFile {
                interval_seconds: 600
            }
        );
        // Bounds: nonzero values above the day ceiling are refused.
        let too_big = format!("{ALL}[scrub]\nscrub_interval_seconds = 86401\n");
        assert!(parse_ops_config(&too_big).is_err());
        let max_ok = format!("{ALL}[scrub]\nscrub_interval_seconds = 86400\n");
        assert_eq!(
            parse_ops_config(&max_ok).unwrap().scrub,
            ScrubFile {
                interval_seconds: 86_400
            }
        );
        // Unknown keys, duplicates and non-integers are whole-file errors.
        let unknown = format!("{ALL}[scrub]\nscrub_rate = 5\n");
        assert!(parse_ops_config(&unknown).is_err());
        let dup = format!("{ALL}[scrub]\nscrub_interval_seconds = 5\nscrub_interval_seconds = 6\n");
        assert!(parse_ops_config(&dup).is_err());
        let fractional = format!("{ALL}[scrub]\nscrub_interval_seconds = 1.5\n");
        assert!(parse_ops_config(&fractional).is_err());
    }

    #[test]
    fn unknown_duplicate_and_nonintegral_are_errors() {
        let mut bad = ALL.to_owned();
        bad.push_str("extra = 1\n");
        assert!(parse_ops_config(&bad).is_err());
        let dup = ALL.replace(
            "request_burst = 40\n",
            "request_burst = 40\nrequest_burst = 40\n",
        );
        assert!(parse_ops_config(&dup).is_err());
        assert!(
            parse_ops_config(&ALL.replace("request_burst = 40", "request_burst = 4.0")).is_err()
        );
        assert!(
            parse_ops_config(&ALL.replace("request_burst = 40", "request_burst = -1")).is_err()
        );
        assert!(
            parse_ops_config(&ALL.replace("request_burst = 40", "request_burst = +1")).is_err()
        );
        assert!(parse_ops_config(&ALL.replace("request_burst = 40", "request_burst = 0")).is_err());
    }

    #[test]
    fn ranges_and_per_credential_caps_validate() {
        assert!(
            parse_ops_config(&ALL.replace("uploads_global = 8", "uploads_global = 0")).is_err()
        );
        assert!(
            parse_ops_config(&ALL.replace("uploads_global = 8", "uploads_global = 129")).is_err()
        );
        assert!(
            parse_ops_config(&ALL.replace("request_burst = 40", "request_burst = 10001")).is_err()
        );
        assert!(
            parse_ops_config(
                &ALL.replace("uploads_per_credential = 2", "uploads_per_credential = 40")
            )
            .is_err()
        );
        assert!(
            parse_ops_config(
                &ALL.replace("\nrequests_per_second = 20", "\nrequests_per_second = 500")
            )
            .is_err()
        );
        assert!(parse_ops_config(ALL).is_ok());
    }

    #[test]
    fn oversize_and_unknown_sections_are_errors() {
        let big = format!("[limits]\n# {}\n", "x".repeat(MAX_OPS_CONFIG_BYTES));
        assert!(parse_ops_config(&big).is_err());
        assert!(parse_ops_config("[other]\nrequest_burst = 4\n").is_err());
        assert!(parse_ops_config("request_burst = 4\n").is_err());
        assert!(parse_ops_config("").is_err());
    }

    const DISK_OK: &str = "[disk]\ndisk_warning_bytes = 1073741824\n";

    #[test]
    fn parses_disk_threshold_and_defaults() {
        let f = parse_ops_config(DISK_OK).unwrap();
        assert_eq!(f.disk.warning_bytes, 1_073_741_824);
        assert!(f.limits.is_none());
        // Omitted key uses the documented default.
        assert_eq!(parse_ops_config("[disk]\n").unwrap().disk, Disk::default());
        // Zero disables sampling.
        assert_eq!(
            parse_ops_config("[disk]\ndisk_warning_bytes = 0\n")
                .unwrap()
                .disk
                .warning_bytes,
            0
        );
        // Limits and disk tables coexist; both validate.
        let both = parse_ops_config(&format!("{ALL}\n{DISK_OK}")).unwrap();
        assert!(both.limits.is_some());
        assert_eq!(both.disk.warning_bytes, 1_073_741_824);
    }

    #[test]
    fn disk_threshold_validation_rejects_bad_values() {
        // Nonzero values must exceed the hard floor.
        assert!(parse_ops_config("[disk]\ndisk_warning_bytes = 1\n").is_err());
        assert!(
            parse_ops_config(&format!(
                "[disk]\ndisk_warning_bytes = {}\n",
                DISK_HARD_FLOOR
            ))
            .is_err()
        );
        assert!(
            parse_ops_config(&format!(
                "[disk]\ndisk_warning_bytes = {}\n",
                DISK_HARD_FLOOR + 1
            ))
            .is_ok()
        );
        // Unknown key, duplicate, non-integral, unknown section, duplicate section.
        assert!(parse_ops_config("[disk]\nwarning = 5\n").is_err());
        assert!(
            parse_ops_config("[disk]\ndisk_warning_bytes = 1\ndisk_warning_bytes = 2\n").is_err()
        );
        assert!(parse_ops_config("[disk]\ndisk_warning_bytes = 1.5\n").is_err());
        assert!(parse_ops_config("[storage]\ndisk_warning_bytes = 5\n").is_err());
        assert!(parse_ops_config("[disk]\n[disk]\n").is_err());
        assert!(parse_ops_config("").is_err());
    }
}
