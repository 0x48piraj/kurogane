//! Waits for copies on a private device's fence.
//!
//! D3D12 and Vulkan wait for a copy on a fence. The wait itself can fail
//! while the copy still runs; an error is never taken for its end.

use std::time::Duration;

use super::error::GpuFramesError;

/// Where copies a device runs stand.
#[derive(Debug, PartialEq)]
pub(super) enum CopyState {
    Done,
    Running,
    /// The device is gone.
    Lost(GpuFramesError),
}

/// Waits for copies already submitted until they end or their device is lost.
/// `slice` waits on the device's fence for a while and gives `None` once such
/// a wait cannot be made. From then on `read` reads the fence a millisecond
/// apart.
pub(super) fn wait_for_copy(
    mut slice: impl FnMut() -> Option<CopyState>,
    mut read: impl FnMut() -> CopyState,
) -> Result<(), GpuFramesError> {
    while let Some(state) = slice() {
        match state {
            CopyState::Done => return Ok(()),
            CopyState::Lost(problem) => return Err(problem),
            CopyState::Running => {}
        }
    }
    loop {
        match read() {
            CopyState::Done => return Ok(()),
            CopyState::Lost(problem) => return Err(problem),
            CopyState::Running => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_that_fails_reads_the_fence_until_the_copy_ends() {
        let mut reads = 0;
        let waited = wait_for_copy(
            || None,
            || {
                reads += 1;
                if reads < 3 {
                    CopyState::Running
                } else {
                    CopyState::Done
                }
            },
        );
        assert_eq!(waited, Ok(()));
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_lost_device_ends_the_wait_with_its_reason() {
        let mut slices = 0;
        let waited = wait_for_copy(
            || {
                slices += 1;
                Some(if slices < 2 {
                    CopyState::Running
                } else {
                    CopyState::Lost(GpuFramesError::device_lost("gone"))
                })
            },
            || panic!("a wait that never failed reads no fence"),
        );
        assert_eq!(waited, Err(GpuFramesError::device_lost("gone")));
        let read = wait_for_copy(
            || None,
            || CopyState::Lost(GpuFramesError::device_lost("removed")),
        );
        assert_eq!(read, Err(GpuFramesError::device_lost("removed")));
    }
}
