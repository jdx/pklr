use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "diagnostics")]
use jdx_err::{Source, Span};

pub type Result<T> = std::result::Result<T, Error>;

#[cfg_attr(feature = "diagnostics", derive(jdx_err::Diagnostic))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("IO error reading {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),

    #[error("{message}")]
    Lex {
        #[cfg(feature = "diagnostics")]
        #[source_code]
        src: Source,
        #[cfg(feature = "diagnostics")]
        #[label("{message}")]
        span: Span,
        #[cfg(not(feature = "diagnostics"))]
        source_name: String,
        #[cfg(not(feature = "diagnostics"))]
        offset: usize,
        message: String,
    },

    #[error("{message}")]
    Parse {
        #[cfg(feature = "diagnostics")]
        #[source_code]
        src: Source,
        #[cfg(feature = "diagnostics")]
        #[label("{message}")]
        span: Span,
        #[cfg(not(feature = "diagnostics"))]
        source_name: String,
        #[cfg(not(feature = "diagnostics"))]
        offset: usize,
        message: String,
    },

    #[error("Eval error: {0}")]
    #[cfg_attr(feature = "diagnostics", diagnostic(transparent))]
    Eval(EvalError),

    #[error("Import not found: {0}")]
    ImportNotFound(String),

    #[error("Unsupported feature: {0}")]
    Unsupported(String),
}

/// The text of a module, and the name it was loaded under: a path or a URI.
pub(crate) struct SourceText {
    name: Arc<str>,
    text: Arc<str>,
    /// The same, for a diagnostic to lend out.
    #[cfg(feature = "diagnostics")]
    source: Source,
}

impl SourceText {
    pub(crate) fn new(name: &str, text: &str) -> Self {
        let (name, text): (Arc<str>, Arc<str>) = (name.into(), text.into());
        Self {
            #[cfg(feature = "diagnostics")]
            source: Source::new(Arc::clone(&name), Arc::clone(&text)),
            name,
            text,
        }
    }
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
            .map(|location| &*location.source.name)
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

#[cfg(feature = "diagnostics")]
impl jdx_err::Diagnostic for EvalError {
    fn source_code(&self) -> Option<&Source> {
        Some(&self.0.location.as_ref()?.source.source)
    }

    fn labels(&self) -> Vec<jdx_err::Label> {
        self.source_offset()
            .map(|offset| jdx_err::Label::primary(Span::at(offset), self.message()))
            .into_iter()
            .collect()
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
        #[cfg(feature = "diagnostics")]
        {
            Self::Lex {
                src: Source::new(source_name, source),
                span: Span::at(offset),
                message,
            }
        }
        #[cfg(not(feature = "diagnostics"))]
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
        #[cfg(feature = "diagnostics")]
        {
            Self::Parse {
                src: Source::new(source_name, source),
                span: Span::at(offset),
                message,
            }
        }
        #[cfg(not(feature = "diagnostics"))]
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
            #[cfg(feature = "diagnostics")]
            Self::Lex { src, .. } | Self::Parse { src, .. } => Some(src.name()),
            #[cfg(not(feature = "diagnostics"))]
            Self::Lex { source_name, .. } | Self::Parse { source_name, .. } => Some(source_name),
            Self::Eval(error) => error.source_name(),
            _ => None,
        }
    }

    /// The byte offset of the error in that source.
    pub fn source_offset(&self) -> Option<usize> {
        match self {
            Self::Eval(error) => error.source_offset(),
            #[cfg(feature = "diagnostics")]
            Self::Lex { span, .. } | Self::Parse { span, .. } => Some(span.offset),
            #[cfg(not(feature = "diagnostics"))]
            Self::Lex { offset, .. } | Self::Parse { offset, .. } => Some(*offset),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn source_offset_matches_lex_and_parse_errors() {
        let lex = Error::lex("config.pkl", "a = 1", 4, "bad token".into());
        assert_eq!(lex.source_offset(), Some(4));

        let parse = Error::parse("config.pkl", "a = ", 3, "unexpected eof".into());
        assert_eq!(parse.source_offset(), Some(3));

        assert_eq!(Error::Eval("boom".into()).source_offset(), None);
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn diagnostic_exposes_source_and_label() {
        use jdx_err::Diagnostic;

        let err = Error::parse("config.pkl", "a = ", 3, "unexpected eof".into());
        let src = err.source_code().expect("expected source_code");
        assert_eq!(src.name(), "config.pkl");
        assert_eq!(src.text(), "a = ");

        let labels = err.labels();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].span.offset, 3);
        assert_eq!(labels[0].span.len, 0);
        assert_eq!(labels[0].message.as_deref(), Some("unexpected eof"));
    }
}
