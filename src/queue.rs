//! The queue between ingest and a writer thread: log records to the log
//! writer, spans to the trace writer.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    time::Duration,
};

pub enum QueueError {
    /// The queue has no room for the batch now.
    Full,
    /// The batch is larger than the whole queue and never fits.
    TooLarge,
    Stopped,
}

/// A batch a queue holds, weighed as a whole: a batch of spans counts the
/// resource its segments share once, which no span alone can.
pub trait Weighed {
    /// The rows it holds.
    fn rows(&self) -> usize;
    /// The heap it holds.
    fn heap(&self) -> usize;
}

impl Weighed for Vec<crate::logs::LogRecord> {
    fn rows(&self) -> usize {
        self.len()
    }
    fn heap(&self) -> usize {
        self.iter().map(crate::heap::of_record).sum()
    }
}

impl Weighed for crate::traces::Batch {
    fn rows(&self) -> usize {
        self.spans.len()
    }
    fn heap(&self) -> usize {
        Self::heap(self)
    }
}

/// What a queue holds, counted in rows and in heap, from the moment a
/// batch is queued until the writer is done with it.
#[derive(Default)]
struct Load {
    rows: AtomicUsize,
    bytes: AtomicUsize,
}

/// A batch's share of the [`Load`], given back when it is dropped: after the
/// writer has indexed the batch, or when the batch is refused or lost with
/// the channel.
pub struct Held {
    load: Arc<Load>,
    rows: usize,
    bytes: usize,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.load.rows.fetch_sub(self.rows, SeqCst);
        self.load.bytes.fetch_sub(self.bytes, SeqCst);
    }
}

/// Ingest side of a queue. Bounded in rows and bytes rather than batches,
/// because a batch can hold one row or thousands and memory follows the
/// rows.
pub struct Queue<B> {
    sender: mpsc::Sender<(B, Held)>,
    load: Arc<Load>,
    rows: usize,
    bytes: usize,
}

impl<B> Clone for Queue<B> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            load: Arc::clone(&self.load),
            rows: self.rows,
            bytes: self.bytes,
        }
    }
}

/// Writer side of a queue.
pub struct Inbox<B> {
    receiver: mpsc::Receiver<(B, Held)>,
}

impl<B: Weighed> Queue<B> {
    pub fn bounded(rows: usize, bytes: usize) -> (Self, Inbox<B>) {
        let (sender, receiver) = mpsc::channel();
        let queue = Self {
            sender,
            load: Arc::default(),
            rows,
            bytes,
        };
        (queue, Inbox { receiver })
    }

    /// Whether `batch` fits now. Other pushes can take the room before
    /// this one's: for a single producer, such as a benchmark, that waits
    /// for room instead of pushing a copy that may be refused.
    pub fn has_room(&self, batch: &B) -> bool {
        self.load.rows.load(SeqCst) + batch.rows() <= self.rows
            && self.load.bytes.load(SeqCst) + batch.heap() <= self.bytes
    }

    pub fn push(&self, batch: B) -> Result<(), QueueError> {
        let rows = batch.rows();
        if rows == 0 {
            return Ok(());
        }
        let bytes = batch.heap();
        if rows > self.rows || bytes > self.bytes {
            return Err(QueueError::TooLarge);
        }
        let rows_before = self.load.rows.fetch_add(rows, SeqCst);
        let bytes_before = self.load.bytes.fetch_add(bytes, SeqCst);
        let held = Held {
            load: Arc::clone(&self.load),
            rows,
            bytes,
        };
        if rows_before + rows > self.rows || bytes_before + bytes > self.bytes {
            return Err(QueueError::Full);
        }
        self.sender
            .send((batch, held))
            .map_err(|mpsc::SendError(_)| QueueError::Stopped)
    }
}

impl<B> Inbox<B> {
    /// The next batch, and its share of the queue to drop once it is written.
    pub fn recv_timeout(&self, wait: Duration) -> Result<(B, Held), mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(wait)
    }

    /// The next batch, giving back its share of the queue at once.
    pub fn try_recv(&self) -> Option<B> {
        self.receiver.try_recv().ok().map(|(batch, _)| batch)
    }
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
