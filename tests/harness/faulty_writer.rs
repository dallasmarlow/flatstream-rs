use flatstream::Durable;
use std::io::{self, IoSlice, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectoredMode {
    NativeVectored,
    FallbackSingleWrite,
}

#[derive(Debug)]
pub struct FaultyWriter<W> {
    pub inner: W,
    vectored_mode: VectoredMode,
    max_chunk: Option<usize>,
    interrupted_every: Option<usize>,
    /// `Some((budget, Some(kind)))` fails with `kind` after `budget` bytes;
    /// `Some((budget, None))` stalls (`Ok(0)`) after `budget` bytes.
    limit: Option<(usize, Option<io::ErrorKind>)>,
    fail_on_flush: Option<io::ErrorKind>,
    fail_on_sync: Option<io::ErrorKind>,
    call_counter: usize,
    pub accepted_bytes: usize,
    pub write_calls: usize,
    pub vectored_calls: usize,
    pub flush_calls: usize,
    pub sync_data_calls: usize,
    pub sync_all_calls: usize,
}

impl<W> FaultyWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            vectored_mode: VectoredMode::NativeVectored,
            max_chunk: None,
            interrupted_every: None,
            limit: None,
            fail_on_flush: None,
            fail_on_sync: None,
            call_counter: 0,
            accepted_bytes: 0,
            write_calls: 0,
            vectored_calls: 0,
            flush_calls: 0,
            sync_data_calls: 0,
            sync_all_calls: 0,
        }
    }

    pub fn with_vectored_mode(mut self, mode: VectoredMode) -> Self {
        self.vectored_mode = mode;
        self
    }

    pub fn with_max_chunk(mut self, max_chunk: usize) -> Self {
        self.max_chunk = Some(max_chunk);
        self
    }

    pub fn with_interrupted_every(mut self, every: usize) -> Self {
        self.interrupted_every = Some(every);
        self
    }

    pub fn with_stall_after_bytes(mut self, budget: usize) -> Self {
        self.limit = Some((budget, None));
        self
    }

    pub fn with_fail_after_bytes(mut self, budget: usize, kind: io::ErrorKind) -> Self {
        self.limit = Some((budget, Some(kind)));
        self
    }

    pub fn with_fail_on_flush(mut self, kind: io::ErrorKind) -> Self {
        self.fail_on_flush = Some(kind);
        self
    }

    pub fn with_fail_on_sync(mut self, kind: io::ErrorKind) -> Self {
        self.fail_on_sync = Some(kind);
        self
    }

    pub fn clear_faults(&mut self) {
        self.interrupted_every = None;
        self.limit = None;
        self.fail_on_flush = None;
        self.fail_on_sync = None;
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    fn negotiate_budget(&mut self, requested: usize) -> io::Result<usize> {
        if requested == 0 {
            return Ok(0);
        }
        self.call_counter += 1;
        if self
            .interrupted_every
            .is_some_and(|n| n != 0 && self.call_counter.is_multiple_of(n))
        {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let mut allowed = self.max_chunk.map_or(requested, |c| requested.min(c));
        if let Some((budget, kind)) = self.limit {
            if self.accepted_bytes >= budget {
                return match kind {
                    Some(k) => Err(io::Error::new(k, "injected writer fault")),
                    None => Ok(0),
                };
            }
            allowed = allowed.min(budget - self.accepted_bytes);
        }
        Ok(allowed)
    }
}

impl<W: Write> Write for FaultyWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_calls += 1;
        let allowed = self.negotiate_budget(buf.len())?;
        if allowed == 0 {
            return Ok(0);
        }
        let n = self.inner.write(&buf[..allowed])?;
        self.accepted_bytes += n;
        Ok(n)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.vectored_calls += 1;
        match self.vectored_mode {
            VectoredMode::FallbackSingleWrite => match bufs.iter().find(|s| !s.is_empty()) {
                Some(first) => self.write(first),
                None => Ok(0),
            },
            VectoredMode::NativeVectored => {
                let total_requested: usize = bufs.iter().map(|s| s.len()).sum();
                let mut remaining = self.negotiate_budget(total_requested)?;
                let mut total_written = 0usize;
                for slice in bufs {
                    let take = slice.len().min(remaining);
                    if take > 0 {
                        self.inner.write_all(&slice[..take])?;
                        self.accepted_bytes += take;
                        total_written += take;
                        remaining -= take;
                    }
                }
                Ok(total_written)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_calls += 1;
        if let Some(kind) = self.fail_on_flush {
            return Err(io::Error::new(kind, "injected flush failure"));
        }
        self.inner.flush()
    }
}

impl<W: Write> Durable for FaultyWriter<W> {
    fn sync_data(&mut self) -> io::Result<()> {
        self.sync_data_calls += 1;
        self.inner.flush()?;
        if let Some(kind) = self.fail_on_sync {
            return Err(io::Error::new(kind, "injected sync_data failure"));
        }
        Ok(())
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.sync_all_calls += 1;
        self.inner.flush()?;
        if let Some(kind) = self.fail_on_sync {
            return Err(io::Error::new(kind, "injected sync_all failure"));
        }
        Ok(())
    }
}
