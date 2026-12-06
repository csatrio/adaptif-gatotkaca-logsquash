//! The error of the harness examples (`#[path = "common/failure.rs"] mod failure;`): what their `main` can fail with,
//! one variant each, so no `Box<dyn Error>` is needed. It prints with `Debug`, as `main` does for an `Err`.

use std::fmt;

#[derive(Debug)]
#[allow(dead_code)] // the fields are read through `Debug`, which is how `main` shows the error
pub enum Failure {
    Store(adaptif_gatotkaca_logsquash::Error),
    Io(std::io::Error),
    Json(serde_json::Error),
    ParseInt(std::num::ParseIntError),
    ParseFloat(std::num::ParseFloatError),
    Message(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

macro_rules! from {
    ($($variant:ident($ty:ty)),*) => {$(
        impl From<$ty> for Failure {
            fn from(e: $ty) -> Self {
                Failure::$variant(e)
            }
        }
    )*};
}
from!(
    Store(adaptif_gatotkaca_logsquash::Error),
    Io(std::io::Error),
    Json(serde_json::Error),
    ParseInt(std::num::ParseIntError),
    ParseFloat(std::num::ParseFloatError),
    Message(String)
);

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Failure::Message(message.to_owned())
    }
}
