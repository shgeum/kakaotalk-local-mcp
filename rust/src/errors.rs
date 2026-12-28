use serde_json::{Map, Value, json};

pub type Result<T> = std::result::Result<T, Error>;

/// A failure that is safe to describe to the MCP client.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeError {
    pub code: &'static str,
    pub message: String,
    pub details: Map<String, Value>,
}

impl BridgeError {
    pub fn to_json(&self) -> Value {
        let mut result = json!({"ok": false, "error": self.code, "message": self.message});
        if !self.details.is_empty() {
            result["details"] = Value::Object(self.details.clone());
        }
        result
    }
}

#[derive(Debug)]
pub enum Error {
    Bridge(BridgeError),
    /// Unexpected failure. The cause may hold local paths or content, so it is
    /// never sent to the client.
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self::Bridge(BridgeError {
            code,
            message: message.into(),
            details: Map::new(),
        })
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new("invalid_config", message)
    }

    pub fn with_detail(mut self, key: &str, value: impl Into<Value>) -> Self {
        if let Self::Bridge(error) = &mut self {
            error.details.insert(key.to_owned(), value.into());
        }
        self
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Bridge(error) => error.code,
            Self::Internal(_) => "internal_error",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Bridge(error) => error.to_json(),
            Self::Internal(_) => json!({
                "ok": false,
                "error": "internal_error",
                "message": "Unexpected local bridge error; no sensitive details were exposed",
            }),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bridge(error) => formatter.write_str(&error.message),
            Self::Internal(_) => formatter.write_str("Unexpected local bridge error"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<getrandom::Error> for Error {
    fn from(error: getrandom::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}
