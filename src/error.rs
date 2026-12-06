use std::io;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DbcEncoding,
    DbcParse(can_dbc::DbcError),
    Parse {
        format: LogFormat,
        location: ParseLocation,
        kind: ParseErrorKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Asc,
    Trc,
    Blf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseLocation {
    Line(u64),
    ByteOffset(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseErrorKind {
    MalformedRecord,
    InvalidTimestamp,
    InvalidChannel,
    InvalidId,
    InvalidDlc,
    InvalidPayload,
    UnsupportedRecord,
    UnexpectedEof,
}

impl From<io::Error> for Error {
    fn from(source: io::Error) -> Self {
        Self::Io(source)
    }
}

impl From<can_dbc::DbcError> for Error {
    fn from(source: can_dbc::DbcError) -> Self {
        Self::DbcParse(source)
    }
}
