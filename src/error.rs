// The Lex/Parse variant fields are read by miette's Diagnostic derive macro,
// but rustc can't see through the proc-macro expansion.
#![allow(unused_assignments)]

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "miette-diagnostics")]
use miette::NamedSource;

pub type Result<T> = std::result::Result<T, Error>;

#[cfg_attr(feature = "miette-diagnostics", derive(miette::Diagnostic))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("IO error reading {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),

    #[error("{message}")]
    #[cfg_attr(feature = "miette-diagnostics", diagnostic())]
    Lex {
        #[cfg(feature = "miette-diagnostics")]
        #[source_code]
        src: NamedSource<String>,
        #[cfg(feature = "miette-diagnostics")]
        #[label("{message}")]
        span: miette::SourceOffset,
        #[cfg(not(feature = "miette-diagnostics"))]
        source_name: String,
        #[cfg(not(feature = "miette-diagnostics"))]
        offset: usize,
        message: String,
    },

    #[error("{message}")]
    #[cfg_attr(feature = "miette-diagnostics", diagnostic())]
    Parse {
        #[cfg(feature = "miette-diagnostics")]
        #[source_code]
        src: NamedSource<String>,
        #[cfg(feature = "miette-diagnostics")]
        #[label("{message}")]
        span: miette::SourceOffset,
        #[cfg(not(feature = "miette-diagnostics"))]
        source_name: String,
        #[cfg(not(feature = "miette-diagnostics"))]
        offset: usize,
        message: String,
    },

    #[error("Eval error: {0}")]
    #[cfg_attr(feature = "miette-diagnostics", diagnostic(transparent))]
    Eval(EvalError),

    #[error("Import not found: {0}")]
    ImportNotFound(String),

    #[error("Unsupported feature: {0}")]
    Unsupported(String),
}

/// The text of a module, and the name it was loaded under: a path or a URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceText {
    pub(crate) name: String,
    pub(crate) text: String,
}

/// A place in the source of a module.
#[derive(Clone)]
pub(crate) struct SourceLocation {
    pub(crate) source: Arc<SourceText>,
    pub(crate) offset: u32,
}

impl std::fmt::Debug for SourceLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.source.name, self.offset)
    }
}

/// An evaluation failure: its message and, when known, the expression or
/// declaration in the source that raised it.
///
/// It dereferences to its message. Two failures are equal when their messages
/// are, wherever they were raised.
#[derive(Clone)]
pub struct EvalError(Arc<EvalFailure>);

#[derive(Clone)]
struct EvalFailure {
    message: String,
    location: Option<SourceLocation>,
}

impl EvalError {
    /// A failure with no position.
    pub fn new(message: impl Into<String>) -> Self {
        Self(Arc::new(EvalFailure {
            message: message.into(),
            location: None,
        }))
    }

    /// The message, without a position.
    pub fn message(&self) -> &str {
        &self.0.message
    }

    /// The name of the module that failed: the path or URI it was loaded
    /// under.
    pub fn source_name(&self) -> Option<&str> {
        self.0
            .location
            .as_ref()
            .map(|location| location.source.name.as_str())
    }

    /// The byte offset in that module's source where what failed starts.
    pub fn source_offset(&self) -> Option<usize> {
        self.0
            .location
            .as_ref()
            .map(|location| location.offset as usize)
    }

    /// The line and column of [`source_offset`](Self::source_offset), both
    /// starting at 1. The column counts characters.
    pub fn line_column(&self) -> Option<(usize, usize)> {
        let location = self.0.location.as_ref()?;
        line_column(&location.source.text, location.offset as usize)
    }

    pub(crate) fn location(&self) -> Option<&SourceLocation> {
        self.0.location.as_ref()
    }

    /// Whether both are the same failure, and not just equal ones.
    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// This failure with the message `message`, at the same place.
    pub(crate) fn with_message(&self, message: impl Into<String>) -> Self {
        Self(Arc::new(EvalFailure {
            message: message.into(),
            location: self.0.location.clone(),
        }))
    }

    /// Record where the failure was raised, unless that is known already: the
    /// innermost place is the first to be recorded.
    pub(crate) fn locate(&mut self, location: Option<&SourceLocation>) {
        if self.0.location.is_none()
            && let Some(location) = location
        {
            Arc::make_mut(&mut self.0).location = Some(location.clone());
        }
    }
}

/// The line and column of the byte `offset` in `text`, both starting at 1.
fn line_column(text: &str, offset: usize) -> Option<(usize, usize)> {
    let before = text.get(..offset)?;
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    Some((
        before.matches('\n').count() + 1,
        before[start..].chars().count() + 1,
    ))
}

impl std::fmt::Debug for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("EvalError");
        out.field("message", &self.0.message);
        if let Some(location) = &self.0.location {
            out.field("source_name", &location.source.name)
                .field("offset", &location.offset);
        }
        out.finish()
    }
}

impl std::fmt::Display for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for EvalError {}

impl std::ops::Deref for EvalError {
    type Target = String;

    fn deref(&self) -> &String {
        &self.0.message
    }
}

impl PartialEq for EvalError {
    fn eq(&self, other: &Self) -> bool {
        self.0.message == other.0.message
    }
}

impl Eq for EvalError {}

impl PartialEq<str> for EvalError {
    fn eq(&self, other: &str) -> bool {
        self.0.message == other
    }
}

impl PartialEq<&str> for EvalError {
    fn eq(&self, other: &&str) -> bool {
        self.0.message == *other
    }
}

impl From<String> for EvalError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for EvalError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

#[cfg(feature = "miette-diagnostics")]
impl miette::Diagnostic for EvalError {
    fn source_code(&self) -> Option<&dyn miette::SourceCode> {
        let location = self.0.location.as_ref()?;
        Some(&*location.source)
    }

    fn labels(&self) -> Option<Box<dyn Iterator<Item = miette::LabeledSpan> + '_>> {
        let offset = self.source_offset()?;
        Some(Box::new(std::iter::once(miette::LabeledSpan::new(
            Some(self.0.message.clone()),
            offset,
            0,
        ))))
    }
}

#[cfg(feature = "miette-diagnostics")]
impl miette::SourceCode for SourceText {
    fn read_span<'a>(
        &'a self,
        span: &miette::SourceSpan,
        context_lines_before: usize,
        context_lines_after: usize,
    ) -> std::result::Result<Box<dyn miette::SpanContents<'a> + 'a>, miette::MietteError> {
        let contents = self
            .text
            .read_span(span, context_lines_before, context_lines_after)?;
        Ok(Box::new(miette::MietteSpanContents::new_named(
            self.name.clone(),
            contents.data(),
            *contents.span(),
            contents.line(),
            contents.column(),
            contents.line_count(),
        )))
    }
}

/// Results whose error can still be given a place.
pub(crate) trait LocateError {
    /// See [`EvalError::locate`].
    fn located(self, location: Option<&SourceLocation>) -> Self;
}

impl<T> LocateError for Result<T> {
    fn located(self, location: Option<&SourceLocation>) -> Self {
        self.map_err(|mut error| {
            error.locate(location);
            error
        })
    }
}

impl Error {
    /// An evaluation error with no position.
    pub fn eval(message: impl Into<EvalError>) -> Self {
        Self::Eval(message.into())
    }

    /// See [`EvalError::locate`].
    #[cold]
    pub(crate) fn locate(&mut self, location: Option<&SourceLocation>) {
        if let Self::Eval(error) = self {
            error.locate(location);
        }
    }

    pub fn lex(source_name: &str, source: &str, offset: usize, message: String) -> Self {
        #[cfg(feature = "miette-diagnostics")]
        {
            Self::Lex {
                src: NamedSource::new(source_name, source.to_string()),
                span: miette::SourceOffset::from(offset),
                message,
            }
        }
        #[cfg(not(feature = "miette-diagnostics"))]
        {
            let _ = source;
            Self::Lex {
                source_name: source_name.to_string(),
                offset,
                message,
            }
        }
    }

    pub fn parse(source_name: &str, source: &str, offset: usize, message: String) -> Self {
        #[cfg(feature = "miette-diagnostics")]
        {
            Self::Parse {
                src: NamedSource::new(source_name, source.to_string()),
                span: miette::SourceOffset::from(offset),
                message,
            }
        }
        #[cfg(not(feature = "miette-diagnostics"))]
        {
            let _ = source;
            Self::Parse {
                source_name: source_name.to_string(),
                offset,
                message,
            }
        }
    }

    /// The name of the module whose source the error is in: the path or URI it
    /// was loaded under.
    pub fn source_name(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "miette-diagnostics")]
            Self::Lex { src, .. } | Self::Parse { src, .. } => Some(src.name()),
            #[cfg(not(feature = "miette-diagnostics"))]
            Self::Lex { source_name, .. } | Self::Parse { source_name, .. } => Some(source_name),
            Self::Eval(error) => error.source_name(),
            _ => None,
        }
    }

    /// The byte offset of the error in that source.
    pub fn source_offset(&self) -> Option<usize> {
        match self {
            Self::Eval(error) => error.source_offset(),
            #[cfg(feature = "miette-diagnostics")]
            Self::Lex { span, .. } | Self::Parse { span, .. } => Some(span.offset()),
            #[cfg(not(feature = "miette-diagnostics"))]
            Self::Lex { offset, .. } | Self::Parse { offset, .. } => Some(*offset),
            _ => None,
        }
    }
}
