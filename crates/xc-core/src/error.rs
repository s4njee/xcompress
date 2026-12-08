//! Typed errors.
//!
//! Every public engine function returns [`Error`], whose [`ErrorKind`] tells
//! a caller which dialog to show: "enter the password", "this archive is
//! damaged", "not enough space", and so on. The kind has a stable
//! [`code`](ErrorKind::code) and parameters for translation. The error's
//! text is the engine's English message, unchanged from before kinds
//! existed, including any context added on the way up.
//!
//! An `Error` wraps an `anyhow` chain. Engine code adds context with
//! [`Context`] and raises errors with `anyhow`'s macros or with a kind; each
//! conversion from `anyhow` picks the most specific kind in the chain: a
//! cancellation, then a kind the engine assigned explicitly (see the
//! constructors on [`Error`]), then the operating-system error underneath.
//! `docs/errors.md` is the contract for consumers.
//!
//! # Example
//!
//! Turn a failed job into a message for the user.
//!
//! ```
//! use xc_core::ErrorKind;
//! use xc_core::job::{Engine, Request, Status, Test};
//!
//! let result = Engine::new().run(Request::Test(Test {
//!     archive: "/no/such/archive.tar".into(),
//! }));
//! assert_eq!(result.status, Status::Failed);
//! let report = result.error.expect("a failed job reports its error");
//! let message = match &report.kind {
//!     ErrorKind::PasswordRequired => "This archive needs a password.".to_owned(),
//!     ErrorKind::Corrupt { .. } | ErrorKind::Truncated => "The archive is damaged.".to_owned(),
//!     ErrorKind::NoSpace => "The disk is full.".to_owned(),
//!     _ => report.message.clone(),
//! };
//! // `code` is stable, for logs and translation tables.
//! println!("{message} ({})", report.kind.code());
//! if let Some(hint) = &report.suggestion {
//!     println!("{hint}");
//! }
//! ```

use crate::cancel::Cancelled;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// The engine's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What went wrong, in terms a caller can act on. In JSON the variant is
/// the `code` field, with the parameters beside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// The input is not an archive or compressed stream xc recognizes.
    NotAnArchive,
    /// The format is recognized but this build or operation cannot handle it.
    UnsupportedFormat,
    /// A member uses a compression or encryption method xc cannot handle.
    UnsupportedMethod {
        /// The method, such as `encryption`.
        method: String,
    },
    /// The archive or a member is encrypted and needs a password.
    PasswordRequired,
    /// The password given was wrong.
    WrongPassword,
    /// The archive's structure or data is damaged.
    Corrupt {
        /// The damaged member, when known.
        entry: Option<PathBuf>,
        /// The byte offset of the damage, when known (not filled in yet).
        offset: Option<u64>,
    },
    /// The archive or stream ends early.
    Truncated,
    /// A safety limit was reached, such as a size or entry count.
    LimitExceeded {
        /// The limit reached.
        limit: String,
    },
    /// A member's path or link would leave the destination.
    UnsafePath {
        /// The member's name.
        entry: PathBuf,
    },
    /// The destination already exists and the request does not replace it,
    /// or it changed underneath the job.
    Conflict,
    /// An input changed while it was being read.
    SourceChanged,
    /// The request's options are invalid or contradict each other. Raised
    /// before any I/O.
    InvalidRequest,
    /// Reading or writing a file failed. `op` says what was being done,
    /// such as "opening"; `os_error` is the operating system's error code.
    Io {
        /// The file, when known.
        path: Option<PathBuf>,
        #[serde(default, deserialize_with = "crate::interned::option")]
        /// What was being done, such as `opening`.
        op: Option<crate::interned::Name>,
        /// The operating system's error code.
        os_error: Option<i32>,
    },
    /// The destination's file system is full.
    NoSpace,
    /// The operating system refused access.
    PermissionDenied,
    /// An external program or system component the operation needs, such
    /// as RARLAB `rar` or a UTF-8 locale, is missing or failed to start.
    HelperMissing {
        #[serde(deserialize_with = "crate::interned::deserialize")]
        /// The missing program or component.
        helper: crate::interned::Name,
    },
    /// An external program ran and reported failure.
    HelperFailed {
        #[serde(deserialize_with = "crate::interned::deserialize")]
        /// The program that failed.
        helper: crate::interned::Name,
    },
    /// The worker process running the job stopped without a result: it
    /// crashed, was killed, or hit a resource limit. `signal` is the signal
    /// that ended it, or `exit_code` its status.
    WorkerCrashed {
        /// The worker's exit status, when it exited.
        exit_code: Option<i32>,
        /// The signal that ended it, when one did.
        signal: Option<i32>,
    },
    /// The worker process sent nothing for longer than the caller allowed,
    /// and was stopped.
    TimedOut,
    /// The job was cancelled. Not a failure.
    Cancelled,
    /// An error the engine has not classified yet. Seeing it is a bug.
    Other,
}

impl ErrorKind {
    /// A stable identifier for translation and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAnArchive => "not_an_archive",
            Self::UnsupportedFormat => "unsupported_format",
            Self::UnsupportedMethod { .. } => "unsupported_method",
            Self::PasswordRequired => "password_required",
            Self::WrongPassword => "wrong_password",
            Self::Corrupt { .. } => "corrupt",
            Self::Truncated => "truncated",
            Self::LimitExceeded { .. } => "limit_exceeded",
            Self::UnsafePath { .. } => "unsafe_path",
            Self::Conflict => "conflict",
            Self::SourceChanged => "source_changed",
            Self::InvalidRequest => "invalid_request",
            Self::Io { .. } => "io",
            Self::NoSpace => "no_space",
            Self::PermissionDenied => "permission_denied",
            Self::HelperMissing { .. } => "helper_missing",
            Self::HelperFailed { .. } => "helper_failed",
            Self::WorkerCrashed { .. } => "worker_crashed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Other => "other",
        }
    }

    /// What the user can do about it, in English, when there is something.
    pub fn suggestion(&self) -> Option<&'static str> {
        Some(match self {
            Self::PasswordRequired => "Enter the archive's password.",
            Self::WrongPassword => "Check the password and try again.",
            Self::Corrupt { .. } | Self::Truncated => {
                "The archive is damaged. Get a fresh copy, or extract what can be read."
            }
            Self::Conflict => "Choose another destination, or allow replacing it.",
            Self::SourceChanged => "Wait until the files stop changing, then try again.",
            Self::NoSpace => "Free some space on the destination, then try again.",
            Self::PermissionDenied => "Check the permissions of the files involved.",
            Self::WorkerCrashed { .. } => {
                "The archive may be damaged or hostile. Your files are safe; try another copy."
            }
            Self::TimedOut => "The archive may be damaged. Try again, or try another copy.",
            Self::HelperMissing { helper: "rar" } => {
                "Install RARLAB rar and put it on PATH to create RAR archives."
            }
            _ => return None,
        })
    }

    fn from_io(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::NoSpace,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::Unsupported => Self::UnsupportedFormat,
            io::ErrorKind::AlreadyExists => Self::Conflict,
            io::ErrorKind::UnexpectedEof => Self::Truncated,
            io::ErrorKind::InvalidData => Self::Corrupt {
                entry: None,
                offset: None,
            },
            _ => Self::Io {
                path: None,
                op: None,
                os_error: error.raw_os_error(),
            },
        }
    }
}

/// An [`Error`] as plain data, for a job's result or a message from a
/// worker process. [`ErrorReport::to_error`] turns it back into an error
/// with the same kind, message and paths; the chain of underlying error
/// values is not kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReport {
    /// What went wrong.
    pub kind: ErrorKind,
    /// The English message with its context, as `{:#}` displays it.
    pub message: String,
    /// What the user can do about it, in English.
    pub suggestion: Option<String>,
    /// The archive it concerns, when known.
    pub archive: Option<PathBuf>,
    /// The member it concerns, when known.
    pub member: Option<PathBuf>,
}

impl From<&Error> for ErrorReport {
    fn from(error: &Error) -> Self {
        Self {
            kind: error.kind().clone(),
            message: format!("{error:#}"),
            suggestion: error.suggestion().map(str::to_owned),
            archive: error.archive().map(Path::to_owned),
            member: error.member().map(Path::to_owned),
        }
    }
}

impl ErrorReport {
    /// The kind's stable code, such as `corrupt`.
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// The error this report describes.
    pub fn to_error(&self) -> Error {
        let mut error = Error::new(self.kind.clone(), self.message.clone());
        error.0.archive.clone_from(&self.archive);
        error.0.member.clone_from(&self.member);
        error
    }
}

impl fmt::Display for ErrorReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// An engine error: a kind, the paths it concerns, and the English message
/// with its context.
pub struct Error(Box<Repr>);

struct Repr {
    kind: ErrorKind,
    archive: Option<PathBuf>,
    member: Option<PathBuf>,
    inner: anyhow::Error,
}

/// A kind the engine assigned, kept in the chain itself so that it survives
/// a trip through `anyhow` and back (see [`Error::into_anyhow`]).
#[derive(Debug)]
struct Tagged {
    kind: ErrorKind,
    message: String,
    source: Option<io::Error>,
}

impl fmt::Display for Tagged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Tagged {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

impl Error {
    fn from_parts(kind: ErrorKind, inner: anyhow::Error) -> Self {
        Self(Box::new(Repr {
            kind,
            archive: None,
            member: None,
            inner,
        }))
    }

    fn tagged(kind: ErrorKind, message: String, source: Option<io::Error>) -> Self {
        let inner = anyhow::Error::new(Tagged {
            kind: kind.clone(),
            message,
            source,
        });
        Self::from_parts(kind, inner)
    }
}

impl Error {
    /// An error of `kind` with an English `message`.
    pub fn new(kind: ErrorKind, message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::tagged(kind, message.to_string(), None)
    }

    /// A `Corrupt` error: the archive's structure or data is damaged.
    pub fn corrupt(message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::new(
            ErrorKind::Corrupt {
                entry: None,
                offset: None,
            },
            message,
        )
    }

    /// A `Truncated` error: the archive or stream ends early.
    pub fn truncated(message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::new(ErrorKind::Truncated, message)
    }

    /// An `InvalidRequest` error: the request's options are wrong.
    pub fn invalid_request(message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::new(ErrorKind::InvalidRequest, message)
    }

    /// An `UnsupportedFormat` error.
    pub fn unsupported_format(message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::new(ErrorKind::UnsupportedFormat, message)
    }

    /// A `SourceChanged` error: an input changed while it was read.
    pub fn source_changed(message: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self::new(ErrorKind::SourceChanged, message)
    }

    /// An I/O error while doing `op` (such as "opening") on `path`.
    pub fn io(error: io::Error, op: &'static str, path: &Path) -> Self {
        let kind = match ErrorKind::from_io(&error) {
            ErrorKind::Io { os_error, .. } => ErrorKind::Io {
                path: Some(path.to_owned()),
                op: Some(op),
                os_error,
            },
            other => other,
        };
        Self::tagged(kind, format!("{op} {}", path.display()), Some(error))
    }

    /// The error as an `anyhow::Error`, with the same message and chain, for
    /// a frontend that inspects or downcasts it. Converting it back finds
    /// the kind again from the chain, except one set with
    /// [`with_kind`](Self::with_kind); the archive and member paths are not
    /// kept.
    pub fn into_anyhow(self) -> anyhow::Error {
        self.0.inner
    }

    /// The same error, message and chain, as `kind`.
    pub fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.0.kind = kind;
        self
    }

    /// What went wrong.
    pub fn kind(&self) -> &ErrorKind {
        &self.0.kind
    }

    /// The stable code of the kind.
    pub fn code(&self) -> &'static str {
        self.0.kind.code()
    }

    /// What the user can do about it, in English, when there is something.
    pub fn suggestion(&self) -> Option<&'static str> {
        self.0.kind.suggestion()
    }

    /// The archive the error concerns, when known.
    pub fn archive(&self) -> Option<&Path> {
        self.0.archive.as_deref()
    }

    /// The archive member the error concerns, when known.
    pub fn member(&self) -> Option<&Path> {
        self.0.member.as_deref()
    }

    /// Note the archive this error concerns, unless one is already noted.
    pub fn in_archive(mut self, archive: &Path) -> Self {
        self.0.archive.get_or_insert_with(|| archive.to_owned());
        self
    }

    /// Note the member this error concerns, unless one is already noted.
    pub fn at_member(mut self, member: &Path) -> Self {
        self.0.member.get_or_insert_with(|| member.to_owned());
        if let ErrorKind::Corrupt {
            entry: entry @ None,
            ..
        } = &mut self.0.kind
        {
            *entry = Some(member.to_owned());
        }
        self
    }

    /// Add context to the message, as `anyhow::Context` does.
    pub fn context(mut self, context: impl fmt::Display + Send + Sync + 'static) -> Self {
        self.0.inner = self.0.inner.context(context);
        self
    }

    /// The full message: each layer of context, then the cause, separated by
    /// ": ".
    pub fn message(&self) -> String {
        format!("{:#}", self.0.inner)
    }

    /// The message's layers, outermost first: each piece of context, then
    /// the cause, as [`message`](Self::message) joins them with ": ". A
    /// layer that only repeats its neighbour is left out.
    pub fn layers(&self) -> Vec<String> {
        let all: Vec<String> = self.0.inner.chain().map(ToString::to_string).collect();
        let mut layers: Vec<String> = Vec::with_capacity(all.len());
        for (at, layer) in all.iter().enumerate() {
            let repeats_previous = layers.last().is_some_and(|previous| {
                previous == layer || previous.ends_with(&format!(" {layer}"))
            });
            let next_says_more = all
                .get(at + 1)
                .is_some_and(|next| next != layer && next.starts_with(layer.as_str()));
            if !layer.is_empty() && !repeats_previous && !next_says_more {
                layers.push(layer.clone());
            }
        }
        layers
    }

    /// Whether a cause of type `E` is in the chain.
    pub fn is<E: std::error::Error + 'static>(&self) -> bool {
        self.downcast_ref::<E>().is_some()
    }

    /// The first cause of type `E` in the chain, for a frontend whose own
    /// error came back through the engine.
    pub fn downcast_ref<E: std::error::Error + 'static>(&self) -> Option<&E> {
        self.causes().find_map(|cause| cause.downcast_ref::<E>())
    }

    /// Every cause in the chain; see [`causes`].
    pub fn causes(&self) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
        walk(self)
    }

    /// Whether the job was cancelled rather than failing.
    pub fn is_cancelled(&self) -> bool {
        self.0.kind == ErrorKind::Cancelled
    }
}

/// Every cause in `error`'s chain, looking through engine errors to the
/// chain each one wraps and into the payload of each `io::Error`, so that a
/// frontend's own error types and markers stay visible after a trip through
/// the engine or a codec.
pub fn causes(error: &anyhow::Error) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    walk(error.as_ref())
}

fn walk<'a>(
    top: &'a (dyn std::error::Error + 'static),
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
    let mut stack = vec![top];
    std::iter::from_fn(move || {
        let cause = stack.pop()?;
        if let Some(engine) = cause.downcast_ref::<Error>() {
            stack.push(engine.0.inner.as_ref());
        } else {
            if let Some(next) = cause.source() {
                stack.push(next);
            }
            if let Some(payload) = cause
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
            {
                stack.push(payload);
            }
        }
        Some(cause)
    })
}

/// `error` with any engine error at its top replaced by the chain it wraps,
/// for a frontend that downcasts its own error types after a trip through
/// the engine. Context added above an engine error is kept.
pub fn unwrapped(error: anyhow::Error) -> anyhow::Error {
    let top: &(dyn std::error::Error + 'static) = error.as_ref();
    if top.is::<Error>() {
        match error.downcast::<Error>() {
            Ok(engine) => unwrapped(engine.into_anyhow()),
            Err(error) => error,
        }
    } else {
        error
    }
}

fn classify(error: &anyhow::Error) -> ErrorKind {
    let mut io_kind = None;
    let mut engine_kind = None;
    for cause in causes(error) {
        if cause.is::<Cancelled>() {
            return ErrorKind::Cancelled;
        }
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            io_kind.get_or_insert_with(|| ErrorKind::from_io(io));
        }
        if let Some(tagged) = cause.downcast_ref::<Tagged>() {
            engine_kind.get_or_insert_with(|| tagged.kind.clone());
        }
        if let Some(engine) = cause.downcast_ref::<Error>() {
            engine_kind.get_or_insert_with(|| engine.0.kind.clone());
        }
    }
    engine_kind.or(io_kind).unwrap_or(ErrorKind::Other)
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        // `anyhow` downcasts through context too, which would drop the
        // context; only an engine error at the top is returned as it is.
        let top: &(dyn std::error::Error + 'static) = error.as_ref();
        if top.is::<Error>() {
            if let Ok(engine) = error.downcast::<Error>() {
                return engine;
            }
            unreachable!("the top of the chain is an engine error");
        }
        // Keep the paths of an engine error under added context.
        let (archive, member) = causes(&error)
            .find_map(|cause| cause.downcast_ref::<Error>())
            .map_or((None, None), |engine| {
                (engine.0.archive.clone(), engine.0.member.clone())
            });
        let mut engine = Self::from_parts(classify(&error), error);
        engine.0.archive = archive;
        engine.0.member = member;
        engine
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        anyhow::Error::new(error).into()
    }
}

// The other error types that engine code applies `?` to. Their kind comes
// from the chain, as for any `anyhow::Error`.
macro_rules! from_std_errors {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for Error {
            fn from(error: $error) -> Self {
                anyhow::Error::new(error).into()
            }
        }
    )*};
}

from_std_errors!(
    std::ffi::NulError,
    std::str::Utf8Error,
    std::string::FromUtf8Error,
    std::num::ParseIntError,
    std::num::TryFromIntError,
    std::array::TryFromSliceError,
    tempfile::PersistError,
    xz2::stream::Error,
);

impl fmt::Display for Error {
    /// The outermost message only, like any error; `{:#}` through `anyhow`,
    /// or [`Error::message`], shows the whole chain.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.inner, f)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.0.kind)
            .field("archive", &self.0.archive)
            .field("member", &self.0.member)
            .field("message", &self.message())
            .finish()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.inner.source()
    }
}

pub(crate) fn input_size_overflow() -> Error {
    Error::new(
        ErrorKind::LimitExceeded {
            limit: "input size".into(),
        },
        "input size overflow",
    )
}

/// `anyhow::Context` for engine errors: the context joins the chain inside
/// the engine error, so the kind is kept and the chain reads, and
/// downcasts, as it would with `anyhow` alone.
pub trait Context<T> {
    /// Wrap the error with `context`.
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static;

    /// Wrap the error with the context `context` returns, computed only on
    /// failure.
    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C;
}

impl<T, E: Into<Error>> Context<T> for std::result::Result<T, E> {
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
    {
        self.map_err(|error| error.into().context(context))
    }

    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.map_err(|error| error.into().context(context()))
    }
}

impl<T> Context<T> for Option<T> {
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
    {
        self.ok_or_else(|| anyhow::Error::msg(context.to_string()).into())
    }

    fn with_context<C, F>(self, context: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.ok_or_else(|| anyhow::Error::msg(context().to_string()).into())
    }
}

/// `anyhow::bail!` for functions returning either result type.
macro_rules! bail {
    ($($arg:tt)+) => {
        return ::core::result::Result::Err(::anyhow::anyhow!($($arg)+).into())
    };
}

/// `anyhow::ensure!` for functions returning either result type.
macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            $crate::error::bail!($($arg)+);
        }
    };
}

/// `bail!` with a kind: `fail!(ErrorKind::Conflict, "{} exists", path)`.
macro_rules! fail {
    ($kind:expr, $($arg:tt)+) => {
        return ::core::result::Result::Err(
            $crate::Error::new($kind, format!($($arg)+)).into(),
        )
    };
}

/// `ensure!` with a kind.
macro_rules! require {
    ($cond:expr, $kind:expr, $($arg:tt)+) => {
        if !$cond {
            $crate::error::fail!($kind, $($arg)+);
        }
    };
}

pub(crate) use {bail, ensure, fail, require};

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[derive(Debug)]
    struct Marker;
    impl fmt::Display for Marker {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("marker")
        }
    }
    impl std::error::Error for Marker {}

    #[test]
    fn messages_survive_round_trips_unchanged() {
        let engine = Error::corrupt("bad header").context("reading member a");
        let through: anyhow::Error = anyhow::Error::new(engine).context("listing x.tar");
        assert_eq!(
            format!("{through:#}"),
            "listing x.tar: reading member a: bad header"
        );
        let back = Error::from(through);
        assert!(matches!(back.kind(), ErrorKind::Corrupt { .. }));
        assert_eq!(
            back.message(),
            "listing x.tar: reading member a: bad header"
        );
    }

    #[test]
    fn the_most_specific_cause_decides_the_kind() {
        let cases: Vec<(anyhow::Error, &str)> = vec![
            (
                anyhow::Error::new(io::Error::from(io::ErrorKind::StorageFull)).context("w"),
                "no_space",
            ),
            (
                anyhow::Error::new(io::Error::from(io::ErrorKind::UnexpectedEof)),
                "truncated",
            ),
            (
                anyhow::Error::new(io::Error::other(Cancelled)).context("copying"),
                "cancelled",
            ),
            (
                anyhow::Error::new(Error::truncated("short"))
                    .context(io::Error::from(io::ErrorKind::NotFound).to_string()),
                "truncated",
            ),
            (anyhow::anyhow!("something new"), "other"),
        ];
        for (error, code) in cases {
            assert_eq!(Error::from(error).code(), code);
        }
    }

    #[test]
    fn frontend_markers_stay_reachable_through_engine_errors() {
        let error: Error = anyhow::Error::new(Marker).context("inside").into();
        let outer = anyhow::Error::new(error).context("outside");
        assert!(causes(&outer).any(|cause| cause.is::<Marker>()));
        let io: anyhow::Error = Err::<(), _>(io::Error::new(io::ErrorKind::BrokenPipe, Marker))
            .context("writing")
            .unwrap_err();
        let wrapped = anyhow::Error::new(Error::from(io));
        assert!(causes(&wrapped).any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe)
        }));
    }
}
