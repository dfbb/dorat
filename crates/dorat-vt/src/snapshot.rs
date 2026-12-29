use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Range;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;

use ghostty_vt_sys as sys;
use thiserror::Error;

use crate::{Terminal, VtError};

const HISTORY_BATCH_TARGET_BYTES: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("continuation unavailable or exceeded limit; retry at VT ground or fallback to formatter")]
    ContinuationOverflow,
    #[error("vt snapshot error: {0}")]
    Vt(#[from] VtError),
}

/// Complete snapshot sliced at exact libghostty-vt `SOURCE_OFFSET` record boundaries.
#[derive(Debug, Clone)]
pub struct FramedSnapshot {
    pub raw: Arc<[u8]>,
    pub ready_range: Range<usize>,
    pub history_ranges: Vec<Range<usize>>,
}

impl FramedSnapshot {
    pub fn ready_bytes(&self) -> &[u8] {
        &self.raw[self.ready_range.clone()]
    }

    pub fn history_chunk(&self, idx: usize) -> Option<&[u8]> {
        self.history_ranges.get(idx).map(|r| &self.raw[r.clone()])
    }

    pub fn total_bytes(&self) -> usize {
        self.raw.len()
    }
}

pub(crate) fn encode_snapshot_framed(term: &Terminal) -> Result<FramedSnapshot, SnapshotError> {
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    let rc = unsafe {
        sys::ghostty_snapshot_encode_alloc(term.raw, ptr::null(), &mut out_ptr, &mut out_len)
    };
    if rc == sys::GHOSTTY_INVALID_VALUE || rc == sys::GHOSTTY_LIMIT_EXCEEDED {
        return Err(SnapshotError::ContinuationOverflow);
    }
    VtError::check(rc)?;

    let raw_vec = if !out_ptr.is_null() && out_len > 0 {
        let v = unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec();
        unsafe {
            sys::ghostty_free(ptr::null(), out_ptr, out_len);
        }
        v
    } else {
        if !out_ptr.is_null() {
            unsafe {
                sys::ghostty_free(ptr::null(), out_ptr, out_len);
            }
        }
        return Err(SnapshotError::Vt(VtError::Code(sys::GHOSTTY_INVALID_VALUE)));
    };

    let (ready_range, history_ranges) = compute_record_boundaries(&raw_vec)?;
    Ok(FramedSnapshot {
        raw: Arc::from(raw_vec),
        ready_range,
        history_ranges,
    })
}

fn compute_record_boundaries(buf: &[u8]) -> Result<(Range<usize>, Vec<Range<usize>>), VtError> {
    let mut dec: sys::GhosttySnapshotDecoder = ptr::null_mut();
    VtError::check(unsafe {
        sys::ghostty_snapshot_decoder_new_buf(ptr::null(), &mut dec, buf.as_ptr(), buf.len())
    })?;

    struct Guard {
        dec: sys::GhosttySnapshotDecoder,
        term: sys::GhosttyTerminal,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            // Always free decoder BEFORE terminal per snapshot.h:592.
            if !self.dec.is_null() {
                unsafe {
                    sys::ghostty_snapshot_decoder_free(self.dec);
                }
            }
            if !self.term.is_null() {
                unsafe {
                    sys::ghostty_terminal_free(self.term);
                }
            }
        }
    }

    let mut guard = Guard {
        dec,
        term: ptr::null_mut(),
    };

    VtError::check(unsafe { sys::ghostty_snapshot_decoder_ready(guard.dec, &mut guard.term) })?;
    let ready_end = query_source_offset(guard.dec)?;

    let mut history_ranges = Vec::new();
    let mut batch_start = ready_end;
    let mut last_offset = ready_end;

    loop {
        let rc = unsafe { sys::ghostty_snapshot_decoder_next(guard.dec) };
        if rc == sys::GHOSTTY_NO_VALUE {
            let finish_end = query_source_offset(guard.dec).unwrap_or(buf.len()).min(buf.len());
            if finish_end > batch_start {
                history_ranges.push(batch_start..finish_end);
            }
            break;
        }
        VtError::check(rc)?;
        let cur_offset = query_source_offset(guard.dec)?;
        if cur_offset > last_offset {
            last_offset = cur_offset;
            if cur_offset - batch_start >= HISTORY_BATCH_TARGET_BYTES {
                history_ranges.push(batch_start..cur_offset);
                batch_start = cur_offset;
            }
        }
    }

    Ok((0..ready_end, history_ranges))
}

fn query_source_offset(dec: sys::GhosttySnapshotDecoder) -> Result<usize, VtError> {
    let mut off: usize = 0;
    VtError::check(unsafe {
        sys::ghostty_snapshot_decoder_get(
            dec,
            sys::GHOSTTY_SNAPSHOT_DECODER_DATA_SOURCE_OFFSET,
            (&mut off as *mut usize).cast(),
        )
    })?;
    Ok(off)
}

struct PullReaderState {
    buf: VecDeque<u8>,
}

unsafe extern "C" fn pull_reader_read(
    userdata: *mut c_void,
    out_buf: *mut u8,
    capacity: usize,
    out_read: *mut usize,
) -> bool {
    if userdata.is_null() || out_buf.is_null() || out_read.is_null() {
        return false;
    }
    let st = unsafe { &mut *userdata.cast::<PullReaderState>() };
    let mut copied = 0usize;
    while copied < capacity {
        let (front, _) = st.buf.as_slices();
        if front.is_empty() {
            break;
        }
        let n = front.len().min(capacity - copied);
        unsafe {
            ptr::copy_nonoverlapping(front.as_ptr(), out_buf.add(copied), n);
        }
        st.buf.drain(..n);
        copied += n;
    }
    unsafe {
        *out_read = copied;
    }
    true
}

/// Safe owner of an incrementally-restoring snapshot terminal.
///
/// Field declaration & Drop order strictly free `decoder` BEFORE `terminal` and `reader_state`,
/// eliminating any dangling borrow of the terminal handle per `snapshot.h:592`.
pub struct SnapshotRestore {
    decoder: Option<sys::GhosttySnapshotDecoder>,
    terminal: Terminal,
    expected_terminal_id: u64,
    reader_state: Pin<Box<PullReaderState>>,
}

// SAFETY: Owned exclusively by single thread / behind Mutex.
unsafe impl Send for SnapshotRestore {}

impl Drop for SnapshotRestore {
    fn drop(&mut self) {
        if let Some(dec) = self.decoder.take() {
            unsafe {
                sys::ghostty_snapshot_decoder_free(dec);
            }
        }
    }
}

impl SnapshotRestore {
    pub fn from_ready_chunk(
        ready_bytes: &[u8],
        compress_history: bool,
        max_continuation_bytes: usize,
    ) -> Result<Self, VtError> {
        let mut reader_state = Box::pin(PullReaderState {
            buf: VecDeque::from(ready_bytes.to_vec()),
        });
        let reader = sys::GhosttyReader {
            read: Some(pull_reader_read),
            userdata: (reader_state.as_mut().get_mut() as *mut PullReaderState).cast(),
        };

        let mut dec: sys::GhosttySnapshotDecoder = ptr::null_mut();
        VtError::check(unsafe {
            sys::ghostty_snapshot_decoder_new(ptr::null(), &mut dec, reader)
        })?;

        let setup_res = (|| -> Result<sys::GhosttyTerminal, VtError> {
            VtError::check(unsafe {
                sys::ghostty_snapshot_decoder_set(
                    dec,
                    sys::GHOSTTY_SNAPSHOT_DECODER_OPT_COMPRESS_HISTORY,
                    (&compress_history as *const bool).cast(),
                )
            })?;
            VtError::check(unsafe {
                sys::ghostty_snapshot_decoder_set(
                    dec,
                    sys::GHOSTTY_SNAPSHOT_DECODER_OPT_MAX_CONTINUATION_BYTES,
                    (&max_continuation_bytes as *const usize).cast(),
                )
            })?;
            let mut raw_term: sys::GhosttyTerminal = ptr::null_mut();
            VtError::check(unsafe { sys::ghostty_snapshot_decoder_ready(dec, &mut raw_term) })?;
            Ok(raw_term)
        })();

        match setup_res {
            Ok(raw_term) => {
                let terminal = match unsafe { Terminal::from_raw_silent(raw_term) } {
                    Ok(t) => t,
                    Err(e) => {
                        unsafe {
                            sys::ghostty_snapshot_decoder_free(dec);
                            sys::ghostty_terminal_free(raw_term);
                        }
                        return Err(e);
                    }
                };
                let expected_terminal_id = terminal.instance_id;
                Ok(Self {
                    decoder: Some(dec),
                    terminal,
                    expected_terminal_id,
                    reader_state,
                })
            }
            Err(e) => {
                unsafe {
                    sys::ghostty_snapshot_decoder_free(dec);
                }
                Err(e)
            }
        }
    }

    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    pub fn terminal_mut(&mut self) -> &mut Terminal {
        &mut self.terminal
    }

    pub fn is_history_complete(&self) -> bool {
        self.decoder.is_none()
    }

    /// Consumes a complete record-aligned history chunk (one or more whole records).
    /// Returns `Ok(true)` once `FINISH` is validated and decoder is freed.
    pub fn decode_history_record(&mut self, chunk: &[u8]) -> Result<bool, VtError> {
        let Some(dec) = self.decoder else {
            return Ok(true);
        };
        if self.terminal.instance_id != self.expected_terminal_id {
            self.finish_history();
            return Err(VtError::Code(sys::GHOSTTY_INVALID_VALUE));
        }
        if !chunk.is_empty() {
            self.reader_state.as_mut().get_mut().buf.extend(chunk);
        }
        while !self.reader_state.buf.is_empty() {
            let rc = unsafe { sys::ghostty_snapshot_decoder_next(dec) };
            if rc == sys::GHOSTTY_NO_VALUE {
                self.finish_history();
                return Ok(true);
            }
            if rc != sys::GHOSTTY_SUCCESS {
                self.finish_history();
                return Err(VtError::Code(rc));
            }
        }
        Ok(false)
    }

    pub fn finish_history(&mut self) {
        if let Some(dec) = self.decoder.take() {
            unsafe {
                sys::ghostty_snapshot_decoder_free(dec);
            }
        }
        self.reader_state.as_mut().get_mut().buf.clear();
    }

    /// Releases the decoder cleanly and returns the standalone restored `Terminal`.
    pub fn into_terminal(mut self) -> Terminal {
        self.finish_history();
        // Move `terminal` out safely via manual extraction after freeing decoder.
        let dec = self.decoder.take();
        debug_assert!(dec.is_none());
        // SAFETY: `self.decoder` is already None; we swap a null Terminal into self before Drop.
        let empty = Terminal {
            raw: ptr::null_mut(),
            instance_id: 0,
            cb_state: Box::pin(crate::terminal::CallbackState {
                cols: 0,
                rows: 0,
                cell_w_px: 1,
                cell_h_px: 1,
                is_dark: true,
                on_event: None,
            }),
            selection_anchor: None,
            anchors: Vec::new(),
            next_anchor_gen: 1,
        };
        std::mem::replace(&mut self.terminal, empty)
    }
}
