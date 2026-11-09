use flatstream::Durable;
use std::io::{self, IoSlice, Write};

/// Controls how [`FaultyWriter`] handles [`Write::write_vectored`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectoredMode {
    /// Genuinely consumes across multiple [`IoSlice`]s up to `max_chunk` bytes
    /// per call, exercising `write_frame_vectored`'s slice-advancement loop
    /// across header, checksum, and payload boundaries.
    NativeVectored,
    /// Delegates `write_vectored` to `self.write` on the first non-empty slice,
    /// exercising the non-vectoring sink fallback path.
    FallbackSingleWrite,
}

/// Deterministic writer-side fault-injection harness mirroring `FaultyReader`.
///
/// Supports configurable short writes (`max_chunk`), `write` vs `write_vectored`
/// advancement (`VectoredMode`), periodic `ErrorKind::Interrupted` injection,
/// `WriteZero` stalls (`stall_after_bytes`), hard I/O failures after a byte
/// budget (`fail_after_bytes`), and failures on `flush()` or `Durable` sync
/// checkpoints (`fail_on_flush`, `fail_on_sync`).
#[derive(Debug)]
pub struct FaultyWriter<W> {
    inner: W,
    vectored_mode: VectoredMode,
    max_chunk: Option<usize>,
    interrupted_every: Option<usize>,
    stall_after_bytes: Option<usize>,
    fail_after_bytes: Option<(usize, io::ErrorKind)>,
    fail_on_flush: Option<io::ErrorKind>,
    fail_on_sync: Option<io::ErrorKind>,
    call_counter: usize,
    accepted_bytes: usize,
    write_calls: usize,
    vectored_calls: usize,
    flush_calls: usize,
    sync_data_calls: usize,
    sync_all_calls: usize,
}

impl<W> FaultyWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            vectored_mode: VectoredMode::NativeVectored,
            max_chunk: None,
            interrupted_every: None,
            stall_after_bytes: None,
            fail_after_bytes: None,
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
        assert!(
            max_chunk > 0,
            "max_chunk must be > 0 (use stall_after_bytes for WriteZero)"
        );
        self.max_chunk = Some(max_chunk);
        self
    }

    pub fn with_interrupted_every(mut self, every: usize) -> Self {
        self.interrupted_every = Some(every);
        self
    }

    pub fn with_stall_after_bytes(mut self, budget: usize) -> Self {
        self.stall_after_bytes = Some(budget);
        self
    }

    pub fn with_fail_after_bytes(mut self, budget: usize, kind: io::ErrorKind) -> Self {
        self.fail_after_bytes = Some((budget, kind));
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
        self.stall_after_bytes = None;
        self.fail_after_bytes = None;
        self.fail_on_flush = None;
        self.fail_on_sync = None;
    }

    pub fn accepted_bytes(&self) -> usize {
        self.accepted_bytes
    }

    pub fn write_calls(&self) -> usize {
        self.write_calls
    }

    pub fn vectored_calls(&self) -> usize {
        self.vectored_calls
    }

    pub fn flush_calls(&self) -> usize {
        self.flush_calls
    }

    pub fn sync_data_calls(&self) -> usize {
        self.sync_data_calls
    }

    pub fn sync_all_calls(&self) -> usize {
        self.sync_all_calls
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Computes how many bytes this call may accept (`Ok(0)` indicates a
    /// `WriteZero` stall), or returns an injected `io::Error`.
    fn negotiate_budget(&mut self, requested: usize) -> io::Result<usize> {
        if requested == 0 {
            return Ok(0);
        }
        self.call_counter += 1;
        if let Some(n) = self.interrupted_every {
            if n != 0 && self.call_counter.is_multiple_of(n) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        if let Some((budget, kind)) = self.fail_after_bytes {
            if self.accepted_bytes >= budget {
                return Err(io::Error::new(
                    kind,
                    "injected writer fault after byte budget",
                ));
            }
        }
        if let Some(budget) = self.stall_after_bytes {
            if self.accepted_bytes >= budget {
                return Ok(0);
            }
        }

        let mut allowed = requested;
        if let Some(chunk) = self.max_chunk {
            allowed = allowed.min(chunk);
        }
        if let Some((budget, _)) = self.fail_after_bytes {
            allowed = allowed.min(budget - self.accepted_bytes);
        }
        if let Some(budget) = self.stall_after_bytes {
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
            VectoredMode::FallbackSingleWrite => {
                let Some(first) = bufs.iter().find(|s| !s.is_empty()) else {
                    return Ok(0);
                };
                self.write(first)
            }
            VectoredMode::NativeVectored => {
                let total_requested: usize = bufs.iter().map(|s| s.len()).sum();
                let mut remaining = self.negotiate_budget(total_requested)?;
                if remaining == 0 {
                    return Ok(0);
                }
                let mut total_written = 0usize;
                for slice in bufs {
                    if remaining == 0 {
                        break;
                    }
                    if slice.is_empty() {
                        continue;
                    }
                    let take = slice.len().min(remaining);
                    self.inner.write_all(&slice[..take])?;
                    self.accepted_bytes += take;
                    total_written += take;
                    remaining -= take;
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
