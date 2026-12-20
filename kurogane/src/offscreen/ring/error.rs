//! Why a ring of GPU frames fails.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

/// Why GPU frames could not start, stopped or did not reach a host's device
/// for [`RuntimeError::GpuFramesUnavailable`](crate::RuntimeError::GpuFramesUnavailable)
/// and [`OffscreenEvent::GpuFramesFailed`](crate::OffscreenEvent::GpuFramesFailed).
///
/// Its [`kind`](Self::kind) says what a host may do about it. Its source is
/// the graphics API's own error where there is one.
#[derive(Clone, Debug)]
pub struct GpuFramesError {
    kind: GpuFramesErrorKind,
    /// What failed in words.
    message: String,
    /// Graphics API's own error.
    source: Option<Arc<dyn Error + Send + Sync>>,
}

/// What kind of failure a [`GpuFramesError`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GpuFramesErrorKind {
    /// The GPU, its driver, the OS or Chromium's frames lack what the ring
    /// needs. Pixel frames work where the ring cannot.
    Unsupported,
    /// The GPU was lost or reset and opened no more.
    DeviceLost,
    /// The GPU or the system ran out of memory.
    OutOfMemory,
    /// A call of the graphics API failed otherwise.
    Failed,
}

impl GpuFramesError {
    /// Error of `kind` that `message` tells.
    pub fn new(kind: GpuFramesErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }

    /// Error of what the ring needs and lacks here that `message` tells.
    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::new(GpuFramesErrorKind::Unsupported, message)
    }

    /// Error of a lost GPU that `message` tells.
    pub(crate) fn device_lost(message: impl Into<String>) -> Self {
        Self::new(GpuFramesErrorKind::DeviceLost, message)
    }

    /// Error of a failure `message` tells.
    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::new(GpuFramesErrorKind::Failed, message)
    }

    /// Returns the error with `source` as its cause.
    #[must_use]
    pub fn caused_by(mut self, source: impl Error + Send + Sync + 'static) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    /// Kind of failure it is.
    pub fn kind(&self) -> GpuFramesErrorKind {
        self.kind
    }
}

impl fmt::Display for GpuFramesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for GpuFramesError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn Error + 'static))
    }
}

// By hand to compare the source by what it says
impl PartialEq for GpuFramesError {
    fn eq(&self, other: &Self) -> bool {
        let said = |error: &Self| error.source.as_ref().map(ToString::to_string);
        self.kind == other.kind && self.message == other.message && said(self) == said(other)
    }
}

/// Returns `error` and its causes in one line for a log.
pub(crate) fn chain(error: &dyn Error) -> String {
    let mut told = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        told.push_str(": ");
        told.push_str(&next.to_string());
        cause = next.source();
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cause_is_reported_once_and_kept_as_the_source() {
        let error =
            GpuFramesError::failed("no slot").caused_by(std::io::Error::other("out of handles"));
        assert_eq!(error.to_string(), "no slot");
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("out of handles")
        );
        assert_eq!(chain(&error), "no slot: out of handles");
        assert_eq!(error.kind(), GpuFramesErrorKind::Failed);
    }
}
