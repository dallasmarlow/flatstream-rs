use flatbuffers::FlatBufferBuilder;
use flatstream::*;
use std::io::{self, Cursor};
use std::sync::{Arc, Mutex};

mod harness {
    pub mod faulty_reader;
    pub mod faulty_writer;
}
use harness::faulty_reader::{FaultMode, FaultyReader};
use harness::faulty_writer::{FaultyWriter, VectoredMode};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ObservedWrite {
    Succeeded(FrameReceipt),
    WriteFailed {
        frame_start: u64,
        bytes_accepted: u64,
        io_kind: Option<io::ErrorKind>,
        is_poisoned_err: bool,
    },
    DurabilityFailed {
        receipt: FrameReceipt,
        attempted_watermark: u64,
        previous_watermark: Option<u64>,
    },
}

fn record_event(log: &Arc<Mutex<Vec<ObservedWrite>>>, event: PostWriteEvent<'_>) {
    let entry = match event.outcome {
        PostWriteOutcome::Succeeded(receipt) => ObservedWrite::Succeeded(receipt),
        PostWriteOutcome::SerializationFailed(_) => panic!("unexpected SerializationFailed"),
        PostWriteOutcome::WriteFailed {
            frame_start,
            bytes_accepted,
            error,
        } => {
            let (io_kind, is_poisoned_err) = match error.kind() {
                ErrorKind::Io(e) => (Some(e.kind()), false),
                ErrorKind::Poisoned => (None, true),
                other => panic!("unexpected WriteFailed error kind: {other:?}"),
            };
            ObservedWrite::WriteFailed {
                frame_start,
                bytes_accepted,
                io_kind,
                is_poisoned_err,
            }
        }
        PostWriteOutcome::DurabilityFailed { receipt, error } => match error.kind() {
            ErrorKind::DurabilityFailed {
                attempted_watermark,
                previous_watermark,
                ..
            } => ObservedWrite::DurabilityFailed {
                receipt,
                attempted_watermark: *attempted_watermark,
                previous_watermark: *previous_watermark,
            },
            other => panic!("unexpected DurabilityFailed error kind: {other:?}"),
        },
    };
    log.lock().unwrap().push(entry);
}

#[test]
fn write_io_error_propagates_with_kind() {
    // Purpose: A write error from the underlying writer must surface as
    // ErrorKind::Io with the original io::ErrorKind preserved.
    let failing_writer =
        FaultyWriter::new(Vec::new()).with_fail_after_bytes(10, io::ErrorKind::BrokenPipe);
    let mut writer = StreamWriter::new(failing_writer, DefaultFramer);
    let mut b = FlatBufferBuilder::new();
    let s = b.create_string("This message will fail to write completely");
    b.finish(s, None);
    match writer.write_finished(&mut b).unwrap_err().into_kind() {
        ErrorKind::Io(e) => assert_eq!(e.kind(), io::ErrorKind::BrokenPipe),
        other => panic!("wrong error type: {other:?}"),
    }
    assert_eq!(writer.bytes_written(), 10);
    assert!(writer.is_poisoned());
}

#[test]
fn simple_write_io_error_propagates_with_kind() {
    // Purpose: The internally managed builder path must preserve the same
    // underlying I/O error kind as `write_finished`.
    let failing_writer =
        FaultyWriter::new(Vec::new()).with_fail_after_bytes(10, io::ErrorKind::BrokenPipe);
    let mut writer = StreamWriter::new(failing_writer, DefaultFramer);
    match writer
        .write(&"This message will fail to write completely")
        .unwrap_err()
        .into_kind()
    {
        ErrorKind::Io(e) => assert_eq!(e.kind(), io::ErrorKind::BrokenPipe),
        other => panic!("wrong error type: {other:?}"),
    }
    assert_eq!(writer.bytes_written(), 10);
    assert!(writer.is_poisoned());
}

fn assert_short_writes_and_interrupted_round_trip<F, D>(framer: F, deframer: D)
where
    F: Framer + Copy,
    D: Deframer + SliceDeframer + Copy,
{
    let messages = [
        "",
        "a",
        "short header/checksum boundary test",
        "longer message payload that spans many small chunks across write and write_vectored",
    ];

    // Reference un-faulted stream and receipts.
    let mut expected_wire = Vec::new();
    let mut expected_receipts = Vec::new();
    {
        let mut ref_writer = StreamWriter::new(&mut expected_wire, framer);
        for msg in &messages {
            expected_receipts.push(ref_writer.write_with_receipt(msg).unwrap());
        }
        ref_writer.flush().unwrap();
    }

    // Exercise both NativeVectored and FallbackSingleWrite across chunk sizes
    // that split the 4-byte length prefix, 2/4/8-byte checksum field, and payload,
    // while injecting ErrorKind::Interrupted on every 2nd call.
    for mode in [
        VectoredMode::NativeVectored,
        VectoredMode::FallbackSingleWrite,
    ] {
        for chunk in [1usize, 2, 3, 4, 5, 7, 11] {
            let sink = FaultyWriter::new(Vec::new())
                .with_vectored_mode(mode)
                .with_max_chunk(chunk)
                .with_interrupted_every(2);
            let mut writer = StreamWriter::new(sink, framer);
            let mut receipts = Vec::new();
            for msg in &messages {
                receipts.push(writer.write_with_receipt(msg).unwrap());
            }
            writer.flush().unwrap();
            assert!(!writer.is_poisoned());
            assert_eq!(writer.bytes_written(), expected_wire.len() as u64);
            assert_eq!(receipts, expected_receipts);

            let sink = writer.into_inner();
            assert_eq!(sink.accepted_bytes(), expected_wire.len());
            assert!(sink.vectored_calls() > 0);
            if mode == VectoredMode::FallbackSingleWrite {
                assert!(sink.write_calls() > 0);
            }
            let produced = sink.into_inner();
            assert_eq!(produced, expected_wire);

            // Verify both StreamReader and SliceReader decode every frame identically.
            let mut stream_reader = StreamReader::new(Cursor::new(&produced), deframer);
            let mut slice_reader = SliceReader::new(&produced, deframer);
            for (idx, expected_msg) in messages.iter().enumerate() {
                let sf = stream_reader
                    .read_message_with_receipt()
                    .unwrap()
                    .expect("stream frame");
                let bf = slice_reader
                    .read_message_with_receipt()
                    .unwrap()
                    .expect("slice frame");
                assert_eq!(sf.receipt, expected_receipts[idx]);
                assert_eq!(bf.receipt, expected_receipts[idx]);
                assert_eq!(sf.payload, bf.payload);
                let decoded = flatbuffers::root::<&str>(sf.payload).unwrap();
                assert_eq!(decoded, *expected_msg);
            }
            assert!(stream_reader.read_message().unwrap().is_none());
            assert!(slice_reader.read_message().unwrap().is_none());
        }
    }
}

#[test]
fn faulty_writer_short_writes_and_interrupted_are_byte_exact_across_framers() {
    assert_short_writes_and_interrupted_round_trip(DefaultFramer, DefaultDeframer::new());

    #[cfg(feature = "crc16")]
    assert_short_writes_and_interrupted_round_trip(
        ChecksumFramer::new(Crc16::new()),
        ChecksumDeframer::new(Crc16::new()),
    );

    #[cfg(feature = "crc32")]
    assert_short_writes_and_interrupted_round_trip(
        ChecksumFramer::new(Crc32::new()),
        ChecksumDeframer::new(Crc32::new()),
    );

    #[cfg(feature = "xxhash")]
    assert_short_writes_and_interrupted_round_trip(
        ChecksumFramer::new(XxHash64::new()),
        ChecksumDeframer::new(XxHash64::new()),
    );
}

#[test]
fn faulty_writer_zero_byte_failure_does_not_poison_and_allows_retry() {
    for mode in [
        VectoredMode::NativeVectored,
        VectoredMode::FallbackSingleWrite,
    ] {
        // Write frame 0 first to determine its exact wire length.
        let mut ref_buf = Vec::new();
        let receipt0 = {
            let mut w = StreamWriter::new(&mut ref_buf, DefaultFramer);
            w.write_with_receipt(&"first-frame").unwrap()
        };
        let boundary = receipt0.end() as usize;

        // Configure FaultyWriter to allow all of frame 0, then fail at byte 0 of frame 1.
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_clone = Arc::clone(&events);
        let sink = FaultyWriter::new(Vec::new())
            .with_vectored_mode(mode)
            .with_max_chunk(3)
            .with_interrupted_every(2)
            .with_fail_after_bytes(boundary, io::ErrorKind::WouldBlock);

        let mut writer = StreamWriter::new(sink, DefaultFramer).with_post_write_observer(
            move |ev: PostWriteEvent<'_>| record_event(&events_clone, ev),
        );

        let r0 = writer.write_with_receipt(&"first-frame").unwrap();
        assert_eq!(r0, receipt0);
        assert_eq!(writer.bytes_written(), receipt0.end());
        assert!(!writer.is_poisoned());

        // Attempting frame 1 fails with 0 bytes accepted -> NOT poisoned.
        let err = writer.write_with_receipt(&"second-frame").unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Io(e) if e.kind() == io::ErrorKind::WouldBlock));
        assert_eq!(writer.bytes_written(), receipt0.end());
        assert!(
            !writer.is_poisoned(),
            "0-byte write failure must never poison the writer"
        );

        // Also test a 0-byte WriteZero stall at the exact frame boundary.
        let mut sink = writer.into_inner();
        sink.clear_faults();
        let sink = sink.with_stall_after_bytes(boundary);
        let events_stall = Arc::new(Mutex::new(Vec::new()));
        let events_stall_clone = Arc::clone(&events_stall);
        let mut writer = StreamWriter::new(sink, DefaultFramer)
            .with_start_offset(receipt0.end())
            .unwrap()
            .with_post_write_observer(move |ev: PostWriteEvent<'_>| {
                record_event(&events_stall_clone, ev)
            });

        let stall_err = writer.write_with_receipt(&"second-frame").unwrap_err();
        assert!(
            matches!(stall_err.kind(), ErrorKind::Io(e) if e.kind() == io::ErrorKind::WriteZero)
        );
        assert!(!writer.is_poisoned());
        assert_eq!(writer.bytes_written(), receipt0.end());

        // Clear the stall and retry frame 1 on a reconstructed writer at `receipt0.end()`.
        let mut sink = writer.into_inner();
        sink.clear_faults();
        let mut writer = StreamWriter::new(sink, DefaultFramer)
            .with_start_offset(receipt0.end())
            .unwrap();
        let r1 = writer.write_with_receipt(&"second-frame").unwrap();
        assert_eq!(r1.frame_start, receipt0.end());
        assert_eq!(writer.bytes_written(), r1.end());

        let final_bytes = writer.into_inner().into_inner();
        let mut slice_reader = SliceReader::new(&final_bytes, DefaultDeframer::new());
        let f0 = slice_reader.read_message_with_receipt().unwrap().unwrap();
        let f1 = slice_reader.read_message_with_receipt().unwrap().unwrap();
        assert_eq!(f0.receipt, r0);
        assert_eq!(f1.receipt, r1);
        assert_eq!(
            flatbuffers::root::<&str>(f0.payload).unwrap(),
            "first-frame"
        );
        assert_eq!(
            flatbuffers::root::<&str>(f1.payload).unwrap(),
            "second-frame"
        );
        assert!(slice_reader.read_message().unwrap().is_none());

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                ObservedWrite::Succeeded(receipt0),
                ObservedWrite::WriteFailed {
                    frame_start: receipt0.end(),
                    bytes_accepted: 0,
                    io_kind: Some(io::ErrorKind::WouldBlock),
                    is_poisoned_err: false,
                },
            ]
        );
        assert_eq!(
            *events_stall.lock().unwrap(),
            vec![ObservedWrite::WriteFailed {
                frame_start: receipt0.end(),
                bytes_accepted: 0,
                io_kind: Some(io::ErrorKind::WriteZero),
                is_poisoned_err: false,
            }]
        );
    }
}

fn assert_partial_write_sweep_and_recovery<F, D>(framer: F, deframer: D)
where
    F: Framer + Copy,
    D: Deframer + SliceDeframer + Copy,
{
    // Reference 2-frame stream.
    let mut ref_wire = Vec::new();
    let (receipt0, receipt1) = {
        let mut w = StreamWriter::new(&mut ref_wire, framer);
        let r0 = w.write_with_receipt(&"intact-frame-0").unwrap();
        let r1 = w.write_with_receipt(&"torn-frame-1-payload").unwrap();
        (r0, r1)
    };
    let frame0_end = receipt0.end() as usize;
    let frame1_wire_len = receipt1.wire_len as usize;

    // Sweep every partial byte count `1..frame1_wire_len` (splits inside the
    // 4-byte length prefix, inside the checksum field, and inside the payload).
    for mode in [
        VectoredMode::NativeVectored,
        VectoredMode::FallbackSingleWrite,
    ] {
        for cut in 1..frame1_wire_len {
            let use_stall = cut % 3 == 0;
            let budget = frame0_end + cut;
            let mut sink = FaultyWriter::new(Vec::new())
                .with_vectored_mode(mode)
                .with_max_chunk(2)
                .with_interrupted_every(3);
            sink = if use_stall {
                sink.with_stall_after_bytes(budget)
            } else {
                sink.with_fail_after_bytes(budget, io::ErrorKind::BrokenPipe)
            };

            let events = Arc::new(Mutex::new(Vec::new()));
            let events_clone = Arc::clone(&events);
            let mut writer = StreamWriter::new(sink, framer).with_post_write_observer(
                move |ev: PostWriteEvent<'_>| record_event(&events_clone, ev),
            );

            let r0 = writer.write_with_receipt(&"intact-frame-0").unwrap();
            assert_eq!(r0, receipt0);

            let err = writer
                .write_with_receipt(&"torn-frame-1-payload")
                .unwrap_err();
            let expected_io_kind = if use_stall {
                io::ErrorKind::WriteZero
            } else {
                io::ErrorKind::BrokenPipe
            };
            assert!(
                matches!(err.kind(), ErrorKind::Io(e) if e.kind() == expected_io_kind),
                "cut={cut} mode={mode:?}: expected {expected_io_kind:?}, got {:?}",
                err.kind()
            );

            // Exact position accounting and fail-stop poisoning.
            assert_eq!(writer.bytes_written(), budget as u64);
            assert!(
                writer.is_poisoned(),
                "partial write of {cut} bytes must poison the writer"
            );

            // Subsequent write and flush/sync attempts must fail with Poisoned
            // without advancing `bytes_written()`.
            let poisoned_err = writer.write(&"must-be-rejected").unwrap_err();
            assert!(matches!(poisoned_err.kind(), ErrorKind::Poisoned));
            assert_eq!(writer.bytes_written(), budget as u64);

            let sync_poisoned = writer.sync_all().unwrap_err();
            assert!(matches!(sync_poisoned.kind(), ErrorKind::Poisoned));

            // Verify observer received Succeeded(r0), WriteFailed { bytes_accepted: cut },
            // and WriteFailed { bytes_accepted: 0, is_poisoned_err: true }.
            assert_eq!(
                *events.lock().unwrap(),
                vec![
                    ObservedWrite::Succeeded(receipt0),
                    ObservedWrite::WriteFailed {
                        frame_start: receipt0.end(),
                        bytes_accepted: cut as u64,
                        io_kind: Some(expected_io_kind),
                        is_poisoned_err: false,
                    },
                    ObservedWrite::WriteFailed {
                        frame_start: budget as u64,
                        bytes_accepted: 0,
                        io_kind: None,
                        is_poisoned_err: true,
                    },
                ]
            );

            // Consume the poisoned writer, run `recover_file` to locate the exact
            // last intact frame boundary, truncate the torn tail, and resume.
            let raw_stream = writer.into_inner().into_inner();
            assert_eq!(raw_stream.len(), budget);

            let mut cursor = Cursor::new(raw_stream);
            let report = recover_file(&mut cursor, deframer).unwrap();
            assert_eq!(
                report,
                RecoveryReport {
                    frames: 1,
                    last_good_offset: receipt0.end(),
                    end: RecoveryEnd::TornTail,
                }
            );

            let mut repaired = cursor.into_inner();
            repaired.truncate(report.last_good_offset as usize);

            let mut resumed = StreamWriter::new(&mut repaired, framer)
                .with_start_offset(report.last_good_offset)
                .unwrap();
            let resumed_r1 = resumed.write_with_receipt(&"torn-frame-1-payload").unwrap();
            assert_eq!(resumed_r1, receipt1);
            assert_eq!(resumed.bytes_written(), receipt1.end());
            drop(resumed);

            assert_eq!(repaired, ref_wire);
        }
    }
}

#[test]
fn faulty_writer_partial_frame_sweep_poisons_tracks_bytes_and_recovers() {
    assert_partial_write_sweep_and_recovery(DefaultFramer, DefaultDeframer::new());

    #[cfg(feature = "crc16")]
    assert_partial_write_sweep_and_recovery(
        ChecksumFramer::new(Crc16::new()),
        ChecksumDeframer::new(Crc16::new()),
    );

    #[cfg(feature = "crc32")]
    assert_partial_write_sweep_and_recovery(
        ChecksumFramer::new(Crc32::new()),
        ChecksumDeframer::new(Crc32::new()),
    );

    #[cfg(feature = "xxhash")]
    assert_partial_write_sweep_and_recovery(
        ChecksumFramer::new(XxHash64::new()),
        ChecksumDeframer::new(XxHash64::new()),
    );
}

#[test]
fn faulty_writer_flush_and_sync_failures_report_durability_failed_without_losing_accepted_frame() {
    // 1. Automatic checkpoint failure via SyncEveryFrame.
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_clone = Arc::clone(&events);
    let sink = FaultyWriter::new(Vec::new());
    let mut writer = StreamWriter::new(sink, DefaultFramer)
        .with_sync_policy(SyncEveryFrame::new(SyncMode::All))
        .with_post_write_observer(move |ev: PostWriteEvent<'_>| record_event(&events_clone, ev));

    // Frame 0 succeeds and establishes durable_watermark = r0.end().
    let r0 = writer.write_with_receipt(&"durable-frame-0").unwrap();
    assert_eq!(writer.durable_watermark(), Some(r0.end()));

    // Reconstruct at r0.end() with `fail_on_sync` armed so frame 1 is accepted
    // by the sink, but its automatic SyncEveryFrame checkpoint fails.
    let sink0 = writer.into_inner();
    assert_eq!(sink0.sync_all_calls(), 1);
    let inner_vec = sink0.into_inner();
    let sink = FaultyWriter::new(inner_vec).with_fail_on_sync(io::ErrorKind::Other);
    let events2 = Arc::new(Mutex::new(Vec::new()));
    let events2_clone = Arc::clone(&events2);
    let mut writer = StreamWriter::new(sink, DefaultFramer)
        .with_start_offset(r0.end())
        .unwrap()
        .with_sync_policy(SyncEveryFrame::new(SyncMode::Data))
        .with_post_write_observer(move |ev: PostWriteEvent<'_>| record_event(&events2_clone, ev));

    let err = writer.write_with_receipt(&"accepted-frame-1").unwrap_err();
    let expected_r1 = match err.kind() {
        ErrorKind::DurabilityFailed {
            mode,
            attempted_watermark,
            previous_watermark,
            frame_start: Some(frame_start),
            wire_len: Some(wire_len),
            source,
        } => {
            let receipt = FrameReceipt {
                frame_start: *frame_start,
                wire_len: *wire_len,
            };
            assert_eq!(*mode, SyncMode::Data);
            assert_eq!(*attempted_watermark, receipt.end());
            assert_eq!(*previous_watermark, None);
            assert_eq!(source.kind(), io::ErrorKind::Other);
            receipt
        }
        other => panic!("expected DurabilityFailed with receipt, got {other:?}"),
    };

    // A durability failure is NOT a partial frame: the frame was completely
    // accepted by the sink, so the writer is not poisoned and `bytes_written()`
    // includes frame 1.
    assert!(!writer.is_poisoned());
    assert_eq!(writer.bytes_written(), expected_r1.end());
    assert_eq!(
        *events2.lock().unwrap(),
        vec![ObservedWrite::DurabilityFailed {
            receipt: expected_r1,
            attempted_watermark: expected_r1.end(),
            previous_watermark: None,
        }]
    );

    // 2. Manual `flush()` failure surfaces as ErrorKind::Io.
    let sink1 = writer.into_inner();
    assert_eq!(sink1.sync_data_calls(), 1);
    let inner_vec = sink1.into_inner();
    let sink = FaultyWriter::new(inner_vec).with_fail_on_flush(io::ErrorKind::PermissionDenied);
    let mut writer = StreamWriter::new(sink, DefaultFramer)
        .with_start_offset(expected_r1.end())
        .unwrap();
    let flush_err = writer.flush().unwrap_err();
    assert!(
        matches!(flush_err.kind(), ErrorKind::Io(e) if e.kind() == io::ErrorKind::PermissionDenied)
    );

    // Both frames 0 and 1 are intact in the underlying buffer.
    let sink2 = writer.into_inner();
    assert_eq!(sink2.flush_calls(), 1);
    let final_bytes = sink2.into_inner();
    let mut reader = SliceReader::new(&final_bytes, DefaultDeframer::new());
    let f0 = reader.read_message_with_receipt().unwrap().unwrap();
    let f1 = reader.read_message_with_receipt().unwrap().unwrap();
    assert_eq!(f0.receipt, r0);
    assert_eq!(f1.receipt, expected_r1);
    assert_eq!(
        flatbuffers::root::<&str>(f0.payload).unwrap(),
        "durable-frame-0"
    );
    assert_eq!(
        flatbuffers::root::<&str>(f1.payload).unwrap(),
        "accepted-frame-1"
    );
    assert!(reader.read_message().unwrap().is_none());
}

#[test]
fn short_reads_are_handled() {
    // Purpose: Reader should handle an underlying reader that returns very small chunks.
    // Build a valid default-framed message
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, b"hello").unwrap();

    let inner = std::io::Cursor::new(out);
    let faulty = FaultyReader::new(inner, FaultMode::OneByteChunks);
    let mut reader = StreamReader::new(faulty, DefaultDeframer::new());

    let mut count = 0usize;
    reader
        .process_all(|p| {
            assert_eq!(p, b"hello");
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn interrupted_reads_are_transparent() {
    // Purpose: Simulate EINTR on every second read call. The deframers read via
    // `read_exact`, which retries `ErrorKind::Interrupted` internally (std
    // contract), so interruption never surfaces to the caller at all — the
    // stream reads through successfully on the first attempt. (An earlier
    // version of this test wrapped process_all in a caller-side retry loop
    // "because errors surface"; that premise was false and the loop was dead
    // code — this assertion is the true contract.)
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, b"world").unwrap();
    let inner = std::io::Cursor::new(out);
    let faulty = FaultyReader::new(inner, FaultMode::InterruptedEvery(2));
    let mut reader = StreamReader::new(faulty, DefaultDeframer::new());

    let mut count = 0;
    reader
        .process_all(|p| {
            assert_eq!(p, b"world");
            count += 1;
            Ok(())
        })
        .expect("Interrupted is absorbed by read_exact, never surfaced");
    assert_eq!(count, 1);
}

#[test]
fn premature_eof_yields_unexpected_eof() {
    // Purpose: A reader that stops mid-frame should produce UnexpectedEof on read_message.
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, b"abcdef").unwrap();
    let inner = std::io::Cursor::new(out);
    let faulty = FaultyReader::new(inner, FaultMode::PrematureEofAt(2));
    let mut reader = StreamReader::new(faulty, DefaultDeframer::new());

    let err = reader.read_message().unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::UnexpectedEof));
}
