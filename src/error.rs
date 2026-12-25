//! What can go wrong, in a form a program can act on.

use std::fmt;

use crate::decode::DecodeError;

/// What kind of thing went wrong: for deciding what to do about it. The
/// message beside it is for a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// There is no such file.
    NotFound,
    /// Reading the data failed: a disk, a share or a download. Trying
    /// again later may work.
    Io,
    /// The data is in a format, or uses a feature of one, that this build
    /// does not play.
    Unsupported,
    /// The file is broken or cut short.
    Damaged,
    /// The track cannot be moved about in.
    CannotSeek,
    /// The server would not give the track to this user: signing in
    /// again may help.
    Denied,
    /// The audio output.
    Output,
    /// Anything else.
    Other,
}

/// An error from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    /// The same error with `what` (a file name, say) in front of the message.
    pub fn about(mut self, what: impl fmt::Display) -> Self {
        self.message = format!("{what}: {}", self.message);
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        // One of ours, on its way through a reader: as it was.
        if let Some(ours) = e.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) {
            return ours.clone();
        }
        let kind = if e.kind() == std::io::ErrorKind::NotFound { ErrorKind::NotFound } else { ErrorKind::Io };
        Self::new(kind, e.to_string())
    }
}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        match e {
            DecodeError::Io(e) => e.into(),
            DecodeError::Unsupported(_) => Self::new(ErrorKind::Unsupported, e.to_string()),
            DecodeError::Damaged(_) => Self::new(ErrorKind::Damaged, e.to_string()),
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}

/// What has gone wrong in a source while it was being read. Playback
/// carries on through all of it; this is how it gets said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trouble {
    /// Stretches of damaged audio that were played as silence.
    pub gaps: u64,
    /// Why the source ended before its end, if it did.
    pub cut_short: Option<Error>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sorted_by_what_can_be_done_about_them() {
        let missing: Error = std::io::Error::from(std::io::ErrorKind::NotFound).into();
        assert_eq!(missing.kind, ErrorKind::NotFound);
        let unplugged: Error = DecodeError::Io(std::io::Error::other("the share went away")).into();
        assert_eq!(unplugged.kind, ErrorKind::Io);
        let odd: Error = DecodeError::Unsupported("no such codec".into()).into();
        assert_eq!((odd.kind, odd.message.as_str()), (ErrorKind::Unsupported, "unsupported media: no such codec"));
        let named = odd.about("a.xyz");
        assert_eq!(named.message, "a.xyz: unsupported media: no such codec");
        assert_eq!(Error::from("anything").kind, ErrorKind::Other);
    }
}
