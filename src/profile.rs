use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest, Stage};

pub const DEFAULT_PROFILE: &str = "tl-pdf-1";
const ACADEMIC_XE_LOCK: &str = include_str!("../profiles/academic-xe.lock.json");
const EXPANDED_LOCK: &str = include_str!("../profiles/extended.lock.json");
const LOCK: &str = include_str!("../profiles/pdf.lock.json");

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClockPolicy {
    pub source_date_epoch: u64,
    pub timezone: Timezone,
    pub locale: Locale,
    pub force_source_date: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Timezone {
    #[serde(rename = "UTC")]
    Utc,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Locale {
    C,
}

pub const FIXED_CLOCK: ClockPolicy = ClockPolicy {
    source_date_epoch: 1_735_689_600,
    timezone: Timezone::Utc,
    locale: Locale::C,
    force_source_date: true,
};

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Limits {
    pub source_entries: usize,
    pub source_bytes: u64,
    pub preview: JobLimits,
    pub verification: JobLimits,
    pub log_bytes_per_stream: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct JobLimits {
    pub cpus: u32,
    pub memory_bytes: u64,
    pub processes: u32,
    pub scratch_bytes: u64,
    pub wall_ms: u64,
}

const MIB: u64 = 1024 * 1024;
pub const LIMITS: Limits = Limits {
    source_entries: 10_000,
    source_bytes: 512 * MIB,
    preview: JobLimits {
        cpus: 1,
        memory_bytes: 1024 * MIB,
        processes: 32,
        scratch_bytes: 512 * MIB,
        wall_ms: 1_500,
    },
    verification: JobLimits {
        cpus: 2,
        memory_bytes: 3072 * MIB,
        processes: 64,
        scratch_bytes: 2048 * MIB,
        wall_ms: 90_000,
    },
    log_bytes_per_stream: 2 * MIB,
};

pub(crate) fn verification_timeout(profile: &str) -> std::time::Duration {
    let ms = if profile == DEFAULT_PROFILE {
        LIMITS.verification.wall_ms
    } else {
        // Expanded toolchains can spend much longer on each pass through a book.
        180_000
    };
    std::time::Duration::from_millis(ms)
}

const FORMAT_PATH: &str = "/var/lib/texmf/web2c/pdftex/pdflatex.fmt";
const TOOL_PATHS: &[&str] = &[
    "/usr/bin/pdflatex",
    "/usr/bin/bibtex",
    "/usr/bin/synctex",
    "/usr/bin/pdfinfo",
    "/usr/bin/pdftotext",
    "/usr/bin/pdftoppm",
];
const SIDECARS: &[&str] = &[
    "gvisor-proc-umounter",
    "gvisor-sentry-prewarmer",
    "gvisor_sentry",
    "runsc-fd-parking",
];

#[derive(Clone, Debug)]
pub struct Profile {
    id: &'static str,
    digest: Sha256Digest,
    lock: Lock,
    engine: &'static str,
    format_path: &'static str,
    files: Vec<&'static str>,
}

#[derive(Clone, Debug, Deserialize)]
struct Lock {
    platform: String,
    images: Images,
    gvisor: Gvisor,
    runtime_files: BTreeMap<String, String>,
    font_and_map_inventory_sha256: Sha256Digest,
    fontconfig_paths_sha256: Sha256Digest,
}

#[derive(Clone, Debug, Deserialize)]
struct Images {
    runtime: Image,
    accelerated: Option<Archive>,
}

#[derive(Clone, Debug, Deserialize)]
struct Archive {
    archive_sha256: Sha256Digest,
    archive_bytes: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct Image {
    manifest: String,
    archive_sha256: Sha256Digest,
    archive_bytes: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Gvisor {
    pub(crate) release: String,
    pub(crate) platform: String,
    pub(crate) runsc_sha256: Sha256Digest,
    pub(crate) sidecars: BTreeMap<String, Sha256Digest>,
}

impl Profile {
    pub fn resolve(id: &str) -> Result<Self, BuildError> {
        let (id, source) = match id {
            DEFAULT_PROFILE => (DEFAULT_PROFILE, LOCK),
            "tl-pdf-biber-1" => ("tl-pdf-biber-1", EXPANDED_LOCK),
            "tl-xe-1" => ("tl-xe-1", EXPANDED_LOCK),
            "tl-xe-academic-1" => ("tl-xe-academic-1", ACADEMIC_XE_LOCK),
            "tl-lua-1" => ("tl-lua-1", EXPANDED_LOCK),
            _ => {
                return Err(BuildError::new(
                    Stage::Profile,
                    ErrorCode::IncompatibleProfile,
                    format!("unsupported profile {id:?}"),
                ));
            }
        };
        let invalid = |message| BuildError::new(Stage::Profile, ErrorCode::StorageError, message);
        let lock: Lock =
            serde_json::from_str(source).map_err(|error| invalid(error.to_string()))?;
        let (engine, format_path, extra): (_, _, &[&str]) = match id {
            "tl-xe-1" | "tl-xe-academic-1" => (
                "xelatex",
                "/var/lib/texmf/web2c/xetex/xelatex.fmt",
                &["/usr/bin/xelatex", "/usr/bin/xdvipdfmx"],
            ),
            "tl-lua-1" => (
                "lualatex",
                "/var/lib/texmf/web2c/luahbtex/lualatex.fmt",
                &["/usr/bin/lualatex", "/usr/bin/luaotfload-tool"],
            ),
            _ => ("pdflatex", FORMAT_PATH, &[]),
        };
        let mut files = TOOL_PATHS.to_vec();
        if id != DEFAULT_PROFILE {
            files.extend(["/usr/bin/biber", "/usr/bin/makeindex"]);
        }
        files.extend(extra);
        files.push(format_path);
        if lock.platform != "linux/amd64"
            || lock.gvisor.platform != "systrap"
            || lock.gvisor.release.is_empty()
            || prefixed_digest(&lock.images.runtime.manifest).is_none()
            || lock.images.runtime.archive_bytes == 0
            || !SIDECARS
                .iter()
                .all(|name| lock.gvisor.sidecars.contains_key(*name))
        {
            return Err(invalid(
                "invalid platform, runtime image or gVisor lock".into(),
            ));
        }
        let mut hash = IdentityHash::new(b"hlatex/profile/v1");
        for field in [id, &lock.platform, &lock.images.runtime.manifest] {
            hash.field(field.as_bytes());
        }
        hash.field(lock.font_and_map_inventory_sha256.bytes());
        hash.field(lock.fontconfig_paths_sha256.bytes());
        hash.field(lock.images.runtime.archive_sha256.bytes());
        hash.field(&lock.images.runtime.archive_bytes.to_be_bytes());
        if let Some(archive) = &lock.images.accelerated {
            if archive.archive_bytes == 0
                || archive.archive_bytes == lock.images.runtime.archive_bytes
            {
                return Err(invalid("invalid accelerated runtime archive size".into()));
            }
            hash.field(archive.archive_sha256.bytes());
            hash.field(&archive.archive_bytes.to_be_bytes());
        }
        for &path in &files {
            let digest = lock
                .runtime_files
                .get(path)
                .and_then(|value| prefixed_digest(value));
            let digest =
                digest.ok_or_else(|| invalid(format!("missing or invalid pin for {path}")))?;
            hash.field(path.as_bytes());
            hash.field(digest.bytes());
        }
        hash.field(lock.gvisor.release.as_bytes());
        hash.field(lock.gvisor.platform.as_bytes());
        hash.field(lock.gvisor.runsc_sha256.bytes());
        for (name, digest) in &lock.gvisor.sidecars {
            hash.field(name.as_bytes());
            hash.field(digest.bytes());
        }
        hash.field(&FIXED_CLOCK.source_date_epoch.to_be_bytes());
        hash.field(b"UTC");
        hash.field(b"C");
        hash.field(&[u8::from(FIXED_CLOCK.force_source_date)]);
        Ok(Self {
            id,
            digest: hash.finish(),
            lock,
            engine,
            format_path,
            files,
        })
    }

    pub fn id(&self) -> &'static str {
        self.id
    }

    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    pub fn image_manifest(&self) -> &str {
        &self.lock.images.runtime.manifest
    }

    pub(crate) fn runtime_archive(&self, bytes: u64) -> Option<Sha256Digest> {
        let runtime = &self.lock.images.runtime;
        if bytes == runtime.archive_bytes {
            return Some(runtime.archive_sha256);
        }
        self.lock
            .images
            .accelerated
            .as_ref()
            .filter(|archive| archive.archive_bytes == bytes)
            .map(|archive| archive.archive_sha256)
    }

    pub fn platform(&self) -> &str {
        &self.lock.platform
    }

    pub(crate) fn engine(&self) -> &'static str {
        self.engine
    }

    pub(crate) fn format_path(&self) -> &'static str {
        self.format_path
    }

    pub(crate) fn files(&self) -> &[&'static str] {
        &self.files
    }

    pub(crate) fn expanded(&self) -> bool {
        self.id != DEFAULT_PROFILE
    }

    pub(crate) fn runtime_digest(&self, path: &str) -> Sha256Digest {
        prefixed_digest(&self.lock.runtime_files[path]).expect("validated runtime pin")
    }

    pub(crate) fn gvisor(&self) -> &Gvisor {
        &self.lock.gvisor
    }
}

fn prefixed_digest(value: &str) -> Option<Sha256Digest> {
    Sha256Digest::parse(value.strip_prefix("sha256:")?).ok()
}
