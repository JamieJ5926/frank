use super::*;

/// What a reply carries of a capture: the tail [`capture_tail_text`] keeps, or why it cannot be
/// read. A settled job's is read once, when it settles, so reporting it reads no file. A running
/// job's is read when it is asked for.
#[derive(Clone)]
pub(super) struct Tail {
    pub(super) output: String,
    pub(super) truncated: bool,
}

impl Tail {
    /// An unreadable capture is reported in the output text rather than hidden, since an outcome
    /// has no error channel.
    fn unreadable(error: &std::io::Error) -> Tail {
        Tail {
            output: format!("[capture unreadable: {error}]"),
            truncated: false,
        }
    }

    /// The tail of an opened capture, or of the error that stopped the open.
    pub(super) fn read(file: std::io::Result<File>, max_lines: usize, max_bytes: usize) -> Tail {
        match file.and_then(|file| capture_tail_text(file, max_lines, max_bytes)) {
            Ok((output, truncated)) => Tail { output, truncated },
            Err(error) => Tail::unreadable(&error),
        }
    }

    /// Opens (with `open`) and reads a capture on the blocking pool, for at most `bound_secs`
    /// (`bash.jobWaitMaxSecs`): a read that never ends would leave the job unsettled, or the call
    /// that asked, waiting for it.
    pub(super) async fn read_off_loop(
        open: impl FnOnce() -> std::io::Result<File> + Send + 'static,
        max_lines: usize,
        max_bytes: usize,
        bound_secs: f64,
    ) -> Tail {
        let read = tokio::task::spawn_blocking(move || Tail::read(open(), max_lines, max_bytes));
        let bound = Duration::try_from_secs_f64(bound_secs).unwrap_or(Duration::MAX);
        match tokio::time::timeout(bound, read).await {
            Ok(read) => {
                read.unwrap_or_else(|error| Tail::unreadable(&std::io::Error::other(error)))
            }
            Err(_) => Tail::unreadable(&std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the read did not end within {bound_secs}s"),
            )),
        }
    }
}

/// The tail `truncate_tail_to` keeps from a capture, without holding the whole capture when it can
/// be avoided. A capture no longer than twice `max_bytes + 2` is read whole. A longer one is decoded
/// from its last window when that window holds a usable newline: the window starts after its first
/// newline, where the decoder starts afresh, and more than `max_bytes + 1` bytes follow that newline,
/// so every line the cut can keep is whole and the result equals the cut of the whole decoded
/// capture. Otherwise the capture is read whole, once, from its start into a buffer sized to its length.
fn capture_tail_text(
    mut file: File,
    max_lines: usize,
    max_bytes: usize,
) -> std::io::Result<(String, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let meta = file.metadata()?;
    // A FIFO, socket or device has no length to seek from, so it is read whole from the handle.
    let (bytes, from) = if !meta.is_file() {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        (bytes, 0)
    } else {
        let len = meta.len();
        let start = len.saturating_sub(max_bytes.saturating_add(2).saturating_mul(2) as u64);
        file.seek(SeekFrom::Start(start))?;
        // Read to EOF as it is now, so a line appended after the length was taken is kept.
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let kept_from = bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .map(|newline| newline + 1)
            .filter(|&from| bytes.len() - from > max_bytes.saturating_add(1));
        if start == 0 {
            (bytes, 0)
        } else if let Some(from) = kept_from {
            (bytes, from)
        } else {
            // The window has no usable newline: read the whole file once, into a buffer sized to it.
            file.seek(SeekFrom::Start(0))?;
            let mut all = Vec::with_capacity(len as usize);
            file.read_to_end(&mut all)?;
            (all, 0)
        }
    };
    let text = String::from_utf8_lossy(&bytes[from..]);
    let kept = truncate_tail_to(&text, max_lines, max_bytes);
    Ok((kept.content, kept.truncated))
}
