use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Plist(#[from] plist::Error),

    #[error(transparent)]
    Yaml(#[from] serde_yaml::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Http(#[from] reqwest::Error),

    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),

    #[error(transparent)]
    Tls(#[from] openssl::error::ErrorStack),

    #[error(transparent)]
    Url(#[from] url::ParseError),

    #[error("unsupported: {0}")]
    Unsupported(&'static str),

    #[error("{0}")]
    Message(String),

    /// Apple returned a structured error for a request.
    #[error("HTTP {status} from {url}: {body}")]
    Api {
        status: u16,
        url: String,
        body: String,
    },

    /// Grand Slam (Apple ID) rejected an operation.
    #[error("auth error {code}: {message}")]
    Auth { code: i64, message: String },

    /// A device service replied with `Error` and a name/description.
    #[error("device error: {name}: {description}")]
    Device { name: String, description: String },

    /// No usable code-signing identity for the requested bundle.
    #[error("no signing identity: {0}")]
    NoIdentity(String),
}

impl Error {
    pub fn msg(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    /// Whether this looks like a transient network failure worth retrying.
    pub fn is_transient_http(&self) -> bool {
        match self {
            Self::Http(e) => e.is_connect() || e.is_timeout(),
            Self::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::BrokenPipe
            ),
            _ => false,
        }
    }
}
