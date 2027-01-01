use thiserror::Error;

#[derive(Debug, Error)]
pub enum G3Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("USB HID transport error: {0}")]
    Transport(String),

    #[error("G3 protocol error: {0}")]
    Protocol(String),

    #[error("Firmware validation error: {0}")]
    Firmware(String),

    #[error("Device/firmware mismatch: {0}")]
    DeviceMismatch(String),

    #[error("No Godox G3 HID device found in upgrade mode")]
    NoDevice,

    #[error("Operation timed out during {stage} after {timeout_secs:.1}s{hint}")]
    Timeout {
        stage: String,
        timeout_secs: f64,
        hint: String,
    },

    #[error("Operation cancelled during {0}")]
    Cancelled(String),
}

pub type Result<T> = std::result::Result<T, G3Error>;
