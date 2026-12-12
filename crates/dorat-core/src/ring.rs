use std::collections::VecDeque;

use bytes::Bytes;

const RESIZE_EVENT_COST_BYTES: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeqPayload {
    Output(Bytes),
    Resize {
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
    },
}

impl SeqPayload {
    fn byte_cost(&self) -> usize {
        match self {
            Self::Output(b) => b.len().max(1),
            Self::Resize { .. } => RESIZE_EVENT_COST_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedEvent {
    pub seq: u64,
    pub payload: SeqPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "sequenced event ring overflow: requested after seq {requested_after}, oldest available is {oldest_available}"
)]
pub struct RingOverflow {
    pub requested_after: u64,
    pub oldest_available: u64,
}

/// Bounded per-tab ring buffer storing monotonically sequenced PTY output chunks
/// and resize events so replicas can apply resizes at the exact byte boundary.
#[derive(Debug, Clone)]
pub struct SeqEventRing {
    max_bytes: usize,
    used_bytes: usize,
    current_seq: u64,
    entries: VecDeque<SequencedEvent>,
}

impl SeqEventRing {
    pub fn new(max_bytes: usize) -> Self {
        Self::new_with_start_seq(max_bytes, 0)
    }

    /// Creates a ring buffer whose `current_seq` starts at `start_seq`, so the next
    /// pushed event receives `start_seq + 1`. Used when restoring persisted tabs so
    /// new output continues monotonically above `max(ckpt.last_seq, last_valid_wal_seq)`.
    pub fn new_with_start_seq(capacity_bytes: usize, start_seq: u64) -> Self {
        Self {
            max_bytes: capacity_bytes,
            used_bytes: 0,
            current_seq: start_seq,
            entries: VecDeque::new(),
        }
    }

    /// Resets the ring buffer to an empty state starting at `next_seq` (`current_seq = next_seq`),
    /// ensuring subsequent pushed events continue monotonically at `next_seq + 1`.
    pub fn reset_next_seq(&mut self, next_seq: u64) {
        self.entries.clear();
        self.used_bytes = 0;
        self.current_seq = next_seq;
    }

    pub fn push_output(&mut self, data: Bytes) -> u64 {
        self.push_payload(SeqPayload::Output(data))
    }

    pub fn push_resize(&mut self, cols: u16, rows: u16, cell_w_px: u32, cell_h_px: u32) -> u64 {
        self.push_payload(SeqPayload::Resize {
            cols,
            rows,
            cell_w_px,
            cell_h_px,
        })
    }

    fn push_payload(&mut self, payload: SeqPayload) -> u64 {
        self.current_seq = self
            .current_seq
            .checked_add(1)
            .expect("SeqEventRing sequence number overflow");
        let seq = self.current_seq;
        let cost = payload.byte_cost();

        if cost > self.max_bytes {
            // A single event larger than the entire ring invalidates all history
            // while keeping memory strictly bounded within `max_bytes`.
            self.entries.clear();
            self.used_bytes = 0;
            return seq;
        }

        while self.used_bytes + cost > self.max_bytes {
            if let Some(evicted) = self.entries.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(evicted.payload.byte_cost());
            } else {
                self.used_bytes = 0;
                break;
            }
        }

        self.entries.push_back(SequencedEvent { seq, payload });
        self.used_bytes += cost;
        seq
    }

    pub fn current_seq(&self) -> u64 {
        self.current_seq
    }

    pub fn oldest_seq(&self) -> Option<u64> {
        self.entries.front().map(|e| e.seq)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns all sequenced events strictly after `after_seq` (`seq > after_seq`),
    /// or `Err(RingOverflow)` if required events were evicted or `after_seq > current_seq`.
    pub fn events_since(&self, after_seq: u64) -> Result<Vec<SequencedEvent>, RingOverflow> {
        if after_seq == self.current_seq {
            return Ok(Vec::new());
        }

        let oldest_available = self
            .entries
            .front()
            .map(|e| e.seq)
            .unwrap_or_else(|| self.current_seq.saturating_add(1));

        if after_seq > self.current_seq {
            return Err(RingOverflow {
                requested_after: after_seq,
                oldest_available,
            });
        }

        let needed_first = after_seq + 1;
        if self.entries.is_empty() || needed_first < oldest_available {
            return Err(RingOverflow {
                requested_after: after_seq,
                oldest_available,
            });
        }

        let start_idx = (needed_first - oldest_available) as usize;
        Ok(self.entries.iter().skip(start_idx).cloned().collect())
    }
}
