use std::fmt;
use std::io::{self, Read};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Arguments,
    Profile,
    Snapshot,
    Materialize,
    Doctor,
    Runner,
    Tex,
    Pdf,
    Build,
    Export,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidInput,
    InvalidRoot,
    InvalidPath,
    DuplicatePath,
    GeneratedCollision,
    UnsupportedFile,
    SourceChanged,
    InputLimit,
    OutputInsideSource,
    OutputExists,
    MissingTool,
    IncompatibleProfile,
    IsolationUnavailable,
    RuntimeNotConfigured,
    SandboxFailed,
    CleanupFailed,
    Cancelled,
    TimeLimit,
    ResourceLimit,
    OutputLimit,
    TexFailed,
    UndefinedControlSequence,
    MissingInput,
    ExternalCommandDenied,
    InvalidRecorder,
    InvalidPdf,
    UnsupportedFeedback,
    HelperFailed,
    UndefinedReference,
    MissingGlyph,
    NonConvergent,
    PassLimit,
    DurabilityUncertain,
    StorageError,
}

impl ErrorCode {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::MissingTool
            | Self::IncompatibleProfile
            | Self::IsolationUnavailable
            | Self::RuntimeNotConfigured => 3,
            Self::TexFailed
            | Self::UndefinedControlSequence
            | Self::MissingInput
            | Self::ExternalCommandDenied
            | Self::InvalidPdf
            | Self::UnsupportedFeedback
            | Self::HelperFailed
            | Self::UndefinedReference
            | Self::MissingGlyph
            | Self::NonConvergent
            | Self::PassLimit => 4,
            Self::InputLimit | Self::TimeLimit | Self::ResourceLimit | Self::OutputLimit => 5,
            Self::StorageError
            | Self::SandboxFailed
            | Self::CleanupFailed
            | Self::InvalidRecorder
            | Self::DurabilityUncertain => 6,
            Self::Cancelled => 130,
            _ => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "INVALID_INPUT",
            Self::InvalidRoot => "INVALID_ROOT",
            Self::InvalidPath => "INVALID_PATH",
            Self::DuplicatePath => "DUPLICATE_PATH",
            Self::GeneratedCollision => "GENERATED_COLLISION",
            Self::UnsupportedFile => "UNSUPPORTED_FILE",
            Self::SourceChanged => "SOURCE_CHANGED",
            Self::InputLimit => "INPUT_LIMIT",
            Self::OutputInsideSource => "OUTPUT_INSIDE_SOURCE",
            Self::OutputExists => "OUTPUT_EXISTS",
            Self::MissingTool => "MISSING_TOOL",
            Self::IncompatibleProfile => "INCOMPATIBLE_PROFILE",
            Self::IsolationUnavailable => "ISOLATION_UNAVAILABLE",
            Self::RuntimeNotConfigured => "RUNTIME_NOT_CONFIGURED",
            Self::SandboxFailed => "SANDBOX_FAILED",
            Self::CleanupFailed => "CLEANUP_FAILED",
            Self::Cancelled => "CANCELLED",
            Self::TimeLimit => "TIME_LIMIT",
            Self::ResourceLimit => "RESOURCE_LIMIT",
            Self::OutputLimit => "OUTPUT_LIMIT",
            Self::TexFailed => "TEX_FAILED",
            Self::UndefinedControlSequence => "UNDEFINED_CONTROL_SEQUENCE",
            Self::MissingInput => "MISSING_INPUT",
            Self::ExternalCommandDenied => "EXTERNAL_COMMAND_DENIED",
            Self::InvalidRecorder => "INVALID_RECORDER",
            Self::InvalidPdf => "INVALID_PDF",
            Self::UnsupportedFeedback => "UNSUPPORTED_FEEDBACK",
            Self::HelperFailed => "HELPER_FAILED",
            Self::UndefinedReference => "UNDEFINED_REFERENCE",
            Self::MissingGlyph => "MISSING_GLYPH",
            Self::NonConvergent => "NON_CONVERGENT",
            Self::PassLimit => "PASS_LIMIT",
            Self::DurabilityUncertain => "DURABILITY_UNCERTAIN",
            Self::StorageError => "STORAGE_ERROR",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Location {
    pub path: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BuildError {
    pub stage: Stage,
    pub code: ErrorCode,
    pub severity: Severity,
    pub location: Option<Location>,
    pub pass: Option<u32>,
    pub message: String,
    pub related: Vec<BuildError>,
    pub retryable: bool,
}

impl BuildError {
    pub fn new(stage: Stage, code: ErrorCode, message: impl Into<String>) -> Self {
        let message = message.into();
        let mut end = message.len().min(1024);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            stage,
            code,
            severity: Severity::Error,
            location: None,
            pass: None,
            message: message[..end].to_owned(),
            related: Vec::new(),
            retryable: code == ErrorCode::SourceChanged,
        }
    }

    pub(crate) fn at(mut self, path: &str) -> Self {
        if path.len() <= 4095 {
            self.location = Some(Location {
                path: path.into(),
                line: None,
                column: None,
            });
        }
        self
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)?;
        if let Some(location) = &self.location {
            write!(f, " ({:?})", location.path)?;
        }
        Ok(())
    }
}

impl std::error::Error for BuildError {}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    pub(crate) fn read_bounded(reader: impl Read, limit: u64) -> io::Result<Self> {
        let mut reader = reader.take(limit + 1);
        let mut hash = Sha256::new();
        let mut buffer = [0; 32 * 1024];
        loop {
            let bytes = reader.read(&mut buffer)?;
            if bytes == 0 {
                return Ok(Self(hash.finalize().into()));
            }
            if reader.limit() == 0 {
                return Err(io::Error::other("file exceeds the fingerprint size limit"));
            }
            hash.update(&buffer[..bytes]);
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("expected 64 lowercase SHA-256 hex digits");
        }
        let mut bytes = [0; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| "invalid SHA-256 digest")?;
        Ok(Self(bytes))
    }

    /// Return the digest in its 32-byte binary representation.
    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

pub(crate) struct IdentityHash(Sha256);

impl IdentityHash {
    pub(crate) fn new(domain: &[u8]) -> Self {
        let mut hash = Self(Sha256::new());
        hash.field(domain);
        hash
    }

    pub(crate) fn field(&mut self, field: &[u8]) {
        self.0.update((field.len() as u64).to_be_bytes());
        self.0.update(field);
    }

    pub(crate) fn finish(self) -> Sha256Digest {
        Sha256Digest(self.0.finalize().into())
    }
}
