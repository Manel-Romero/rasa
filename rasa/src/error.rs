use std::fmt;

#[derive(Debug)]
pub enum RasaError {
    Msg(String),
    Io {
        context: Option<String>,
        source: std::io::Error,
    },
    Json {
        context: Option<String>,
        source: serde_json::Error,
    },
}

impl RasaError {
    pub fn msg(msg: impl Into<String>) -> Self {
        RasaError::Msg(msg.into())
    }

    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        RasaError::Io {
            context: Some(context.into()),
            source,
        }
    }

    pub fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        RasaError::Json {
            context: Some(context.into()),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, RasaError>;

impl fmt::Display for RasaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RasaError::Msg(s) => write!(f, "{}", s),
            RasaError::Io { context: Some(ctx), source } => write!(f, "{}: {}", ctx, source),
            RasaError::Io { context: None, source } => write!(f, "{}", source),
            RasaError::Json { context: Some(ctx), source } => write!(f, "{}: {}", ctx, source),
            RasaError::Json { context: None, source } => write!(f, "{}", source),
        }
    }
}

impl std::error::Error for RasaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RasaError::Msg(_) => None,
            RasaError::Io { source, .. } => Some(source),
            RasaError::Json { source, .. } => Some(source),
        }
    }
}

impl From<std::io::Error> for RasaError {
    fn from(source: std::io::Error) -> Self {
        RasaError::Io {
            context: None,
            source,
        }
    }
}

impl From<serde_json::Error> for RasaError {
    fn from(source: serde_json::Error) -> Self {
        RasaError::Json {
            context: None,
            source,
        }
    }
}

impl From<String> for RasaError {
    fn from(s: String) -> Self {
        RasaError::Msg(s)
    }
}

impl From<&str> for RasaError {
    fn from(s: &str) -> Self {
        RasaError::Msg(s.to_string())
    }
}

#[macro_export]
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err($crate::error::RasaError::Msg(format!($($arg)*)))
    };
}
