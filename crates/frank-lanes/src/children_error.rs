/// Why a lane spawn failed. `BadRecord` is the daemon's `record_too_large` refusal: the bad-record
/// failure the host and the client give too, so a caller tells it from any other refusal. `Unknown` is
/// a spawn whose outcome is not known (a lost reply, a timeout, the transport), so a lane may be
/// running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneSpawnError {
    BadRecord(String),
    Failed(String),
    Unknown(String),
}

impl LaneSpawnError {
    pub fn message(&self) -> &str {
        match self {
            Self::BadRecord(message) | Self::Failed(message) | Self::Unknown(message) => message,
        }
    }
}

impl std::fmt::Display for LaneSpawnError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.message())
    }
}

impl From<String> for LaneSpawnError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}
