use std::path::PathBuf;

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
    Eval(String),

    #[error("Import not found: {0}")]
    ImportNotFound(String),

    #[error("Unsupported feature: {0}")]
    Unsupported(String),
}

impl Error {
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

    pub fn source_offset(&self) -> Option<usize> {
        match self {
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
