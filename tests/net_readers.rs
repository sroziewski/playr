//! The byte-stream adapters in `playr::net`: `IcyReader` (metadata stripping) and
//! `PipeReader` / `spawn_pipe` (the download thread's reading end).

use std::io::{Cursor, ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use playr::net::{
    AHEAD_VIA, DEFAULT_STALL_TIMEOUT, IcyReader, PipeReader, REFILL_VIA, Refill, TitleCallback, spawn_pipe, spawn_pipe_ahead, spawn_pipe_with_timeout,
};

/// Audio bytes whose value depends on the position, so dropped, repeated or reordered bytes
/// show up. 0xFF never occurs, so audio can not be mistaken for a metadata length either.
fn audio(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 7 + seed * 13) % 251) as u8).collect()
}

/// One ICY metadata block: a length byte counting 16-byte units, then the NUL-padded text.
fn meta_block(text: &[u8]) -> Vec<u8> {
    let units = text.len().div_ceil(16);
    assert!(units <= 255, "metadata text too long for one block");
    let mut out = vec![units as u8];
    out.extend_from_slice(text);
    out.resize(1 + units * 16, 0);
    out
}

fn title_block(title: &str) -> Vec<u8> {
    meta_block(format!("StreamTitle='{title}';").as_bytes())
}

fn collector() -> (Arc<Mutex<Vec<String>>>, TitleCallback) {
    let titles = Arc::new(Mutex::new(Vec::new()));
    let sink = titles.clone();
    (titles, Box::new(move |t| sink.lock().unwrap().push(t)))
}

/// Hands out at most `max` bytes per call, to move the block boundaries across read calls.
struct Dribble<R> {
    inner: R,
    max: usize,
}

impl<R: Read> Read for Dribble<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.max);
        self.inner.read(&mut buf[..n])
    }
}

/// Reads to the end with a caller-sized buffer; returns the bytes and the final result.
fn read_all(reader: &mut impl Read, buf_len: usize) -> (Vec<u8>, std::io::Result<()>) {
    let mut out = Vec::new();
    let mut buf = vec![0u8; buf_len];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return (out, Ok(())),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => return (out, Err(e)),
        }
    }
}

mod icy_reader {
    use super::*;

    const METAINT: usize = 40;

    /// Three audio segments with a title, an empty block and another title between them.
    fn three_segment_stream() -> (Vec<u8>, Vec<u8>) {
        let (a, b, c, d) = (audio(METAINT, 1), audio(METAINT, 2), audio(METAINT, 3), audio(17, 4));
        let mut wire = Vec::new();
        wire.extend_from_slice(&a);
        wire.extend(title_block("First Artist - First Song"));
        wire.extend_from_slice(&b);
        wire.push(0);
        wire.extend_from_slice(&c);
        wire.extend(title_block("Second Artist - Second Song"));
        wire.extend_from_slice(&d);
        (wire, [a, b, c, d].concat())
    }

    #[test]
    fn strips_metadata_blocks_and_reports_titles_in_order() {
        let (wire, expected_audio) = three_segment_stream();
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

        let (got, end) = read_all(&mut reader, 4096);

        assert!(end.is_ok(), "clean end of stream expected, got {end:?}");
        assert_eq!(got, expected_audio);
        assert_eq!(*titles.lock().unwrap(), ["First Artist - First Song", "Second Artist - Second Song"]);
    }

    #[test]
    fn output_is_the_same_however_the_reads_straddle_the_block_boundaries() {
        let (wire, expected_audio) = three_segment_stream();
        // (bytes the source hands out per call, caller's buffer size)
        for (inner_max, buf_len) in [(1, 1), (1, 4096), (3, 5), (7, 64), (16, 39), (41, 40), (4096, 1), (4096, 4096)] {
            let (titles, cb) = collector();
            let source = Dribble { inner: Cursor::new(wire.clone()), max: inner_max };
            let mut reader = IcyReader::new(source, METAINT, cb);

            let (got, end) = read_all(&mut reader, buf_len);

            let case = format!("source chunk {inner_max}, buffer {buf_len}");
            assert!(end.is_ok(), "{case}: clean end of stream expected, got {end:?}");
            assert_eq!(got, expected_audio, "{case}");
            assert_eq!(
                *titles.lock().unwrap(),
                ["First Artist - First Song", "Second Artist - Second Song"],
                "{case}"
            );
        }
    }

    #[test]
    fn reports_a_title_only_when_it_changes() {
        let mut wire = Vec::new();
        let mut expected_audio = Vec::new();
        for (i, title) in ["Alpha", "Alpha", "Beta", "Beta", "Alpha"].iter().enumerate() {
            let seg = audio(METAINT, i);
            wire.extend_from_slice(&seg);
            wire.extend(title_block(title));
            expected_audio.extend(seg);
        }
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

        let (got, end) = read_all(&mut reader, 33);

        assert!(end.is_ok(), "clean end of stream expected, got {end:?}");
        assert_eq!(got, expected_audio);
        assert_eq!(*titles.lock().unwrap(), ["Alpha", "Beta", "Alpha"]);
    }

    #[test]
    fn empty_title_blocks_report_nothing_and_do_not_reset_the_current_title() {
        let mut wire = Vec::new();
        for (i, block) in [title_block("Kept"), title_block(""), vec![0], title_block("Kept")].into_iter().enumerate() {
            wire.extend(audio(METAINT, i));
            wire.extend(block);
        }
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

        let (got, end) = read_all(&mut reader, 4096);

        assert!(end.is_ok(), "clean end of stream expected, got {end:?}");
        assert_eq!(got.len(), 4 * METAINT);
        assert_eq!(*titles.lock().unwrap(), ["Kept"]);
    }

    #[test]
    fn handles_block_sizes_at_the_format_limits() {
        // 16 text bytes fill one unit exactly (no padding); 255 units is the largest block.
        let exact = "StreamTitle='x';";
        assert_eq!(exact.len(), 16);
        let long_title = "L".repeat(255 * 16 - "StreamTitle='';".len());
        let mut wire = audio(METAINT, 1);
        wire.extend(meta_block(exact.as_bytes()));
        wire.extend(audio(METAINT, 2));
        wire.extend(title_block(&long_title));
        wire.extend(audio(METAINT, 3));
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Dribble { inner: Cursor::new(wire), max: 100 }, METAINT, cb);

        let (got, end) = read_all(&mut reader, 4096);

        assert!(end.is_ok(), "clean end of stream expected, got {end:?}");
        assert_eq!(got, [audio(METAINT, 1), audio(METAINT, 2), audio(METAINT, 3)].concat());
        assert_eq!(*titles.lock().unwrap(), ["x".to_string(), long_title]);
    }

    #[test]
    fn decodes_latin1_titles() {
        let mut wire = audio(METAINT, 1);
        wire.extend(meta_block(b"StreamTitle='Bj\xF6rk - J\xF3ga';"));
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

        let (got, _) = read_all(&mut reader, 4096);

        assert_eq!(got, audio(METAINT, 1));
        assert_eq!(*titles.lock().unwrap(), ["Björk - Jóga"]);
    }

    #[test]
    fn stream_ending_at_a_block_boundary_or_inside_audio_is_a_clean_end() {
        let cases = [("exactly before a metadata block", METAINT), ("inside an audio segment", METAINT - 9)];
        for (name, tail) in cases {
            let mut wire = audio(METAINT, 1);
            wire.extend(title_block("Only Title"));
            wire.extend(audio(tail, 2));
            let (titles, cb) = collector();
            let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

            let (got, end) = read_all(&mut reader, 16);

            assert!(end.is_ok(), "{name}: clean end of stream expected, got {end:?}");
            assert_eq!(got, [audio(METAINT, 1), audio(tail, 2)].concat(), "{name}");
            assert_eq!(*titles.lock().unwrap(), ["Only Title"], "{name}");
        }
    }

    #[test]
    fn stream_ending_inside_a_metadata_block_keeps_the_audio_and_reports_no_partial_title() {
        let full = title_block("Cut Off - Halfway Through");
        // Cut after the length byte, and in the middle of the text.
        for cut in [1, 20] {
            let mut wire = audio(METAINT, 1);
            wire.extend_from_slice(&full[..cut]);
            let (titles, cb) = collector();
            let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);

            // A block that is announced but incomplete is a broken stream, not a clean end:
            // all audio before it arrives, then an error, and no title made up from half a
            // block.
            let (got, end) = read_all(&mut reader, 16);

            assert_eq!(end.err().map(|e| e.kind()), Some(ErrorKind::UnexpectedEof), "cut after {cut} metadata bytes");
            assert_eq!(got, audio(METAINT, 1), "cut after {cut} metadata bytes");
            assert_eq!(*titles.lock().unwrap(), Vec::<String>::new(), "cut after {cut} metadata bytes");
        }
    }

    #[test]
    fn a_zero_length_read_consumes_nothing() {
        let mut wire = audio(METAINT, 1);
        wire.extend(title_block("After Empty Read"));
        wire.extend(audio(5, 2));
        let (titles, cb) = collector();
        let mut reader = IcyReader::new(Cursor::new(wire), METAINT, cb);
        let mut first = vec![0u8; METAINT];
        reader.read_exact(&mut first).unwrap();

        assert_eq!(reader.read(&mut []).unwrap(), 0);
        let (rest, end) = read_all(&mut reader, 16);

        assert!(end.is_ok());
        assert_eq!(first, audio(METAINT, 1));
        assert_eq!(rest, audio(5, 2));
        assert_eq!(*titles.lock().unwrap(), ["After Empty Read"]);
    }
}

mod gathering {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};

    const STALL: Duration = Duration::from_secs(30);
    const PIECE: usize = 8192;

    /// A body that is whatever the test sends, as it is sent, and ends when the sender is gone.
    struct Fed {
        rx: Receiver<std::io::Result<Vec<u8>>>,
        left: Cursor<Vec<u8>>,
        taken: Arc<AtomicUsize>,
    }

    impl Read for Fed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.left.read(buf)?;
            if n > 0 {
                self.taken.fetch_add(n, Ordering::SeqCst);
                return Ok(n);
            }
            match self.rx.recv() {
                Err(_) => Ok(0),
                Ok(Err(e)) => Err(e),
                Ok(Ok(bytes)) => {
                    self.left = Cursor::new(bytes);
                    self.read(buf)
                }
            }
        }
    }

    type Feed = Sender<std::io::Result<Vec<u8>>>;

    fn pipe(pieces: usize, refill: Option<Refill>) -> (Feed, PipeReader, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let (tx, rx) = channel();
        let (abort, taken) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let body = Fed { rx, left: Cursor::new(Vec::new()), taken: taken.clone() };
        (tx, spawn_pipe_ahead(body, abort.clone(), STALL, pieces, refill), abort, taken)
    }

    fn refill(bytes: usize, at_most: Duration) -> Option<Refill> {
        Some(Refill { bytes, at_most })
    }

    /// Reads once on another thread, so that the test can watch whether it waits.
    fn read_once(mut reader: PipeReader, size: usize) -> std::thread::JoinHandle<(PipeReader, std::io::Result<Vec<u8>>)> {
        std::thread::spawn(move || {
            let mut buf = vec![0; size];
            let got = reader.read(&mut buf).map(|n| buf[..n].to_vec());
            (reader, got)
        })
    }

    /// [`read_once`], returned when it is already waiting with nothing there.
    fn reading_dry(reader: PipeReader, size: usize) -> std::thread::JoinHandle<(PipeReader, std::io::Result<Vec<u8>>)> {
        let reading = read_once(reader, size);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!reading.is_finished(), "nothing was there and it was read");
        reading
    }

    /// A little may have come before the first read.
    #[test]
    fn at_the_start_it_gathers_though_a_little_is_there_already() {
        let (feed, reader, _, taken) = pipe(64, refill(30_000, STALL));
        feed.send(Ok(audio(100, 1))).unwrap();
        while taken.load(Ordering::SeqCst) < 100 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let reading = read_once(reader, 10);
        std::thread::sleep(Duration::from_millis(400));
        assert!(!reading.is_finished(), "100 of 30,000 bytes were enough");
        drop(feed);
    }

    #[test]
    fn what_is_gathered_over_the_users_server_is_a_mebibyte_or_two_and_a_half_seconds() {
        assert_eq!((REFILL_VIA.bytes, REFILL_VIA.at_most), (1_048_576, Duration::from_millis(2500)));
        assert_eq!(AHEAD_VIA * PIECE, 16 * 1_048_576);
    }

    #[test]
    fn the_bytes_come_through_unchanged_and_in_order_however_they_are_read() {
        let body = audio(300_007, 5);
        for (case, pieces, refill, buf) in [
            ("no gathering", 256, None, 1000),
            ("gathering more than there is", 2048, refill(1 << 20, STALL), 1000),
            ("gathering again and again", 2048, refill(20_000, Duration::from_millis(50)), 7),
            ("few pieces", 2, refill(10_000, Duration::from_millis(50)), 100_000),
            ("more to gather than may be held", 1, refill(1 << 20, Duration::from_millis(5)), 8192),
        ] {
            let source = Dribble { inner: Cursor::new(body.clone()), max: 5000 };
            let mut reader = spawn_pipe_ahead(source, Arc::new(AtomicBool::new(false)), STALL, pieces, refill);
            let (got, end) = read_all(&mut reader, buf);
            assert!(end.is_ok(), "{case}: {end:?}");
            assert!(got == body, "{case}: {} of {} bytes, or other ones", got.len(), body.len());
        }
    }

    #[test]
    fn reading_waits_until_enough_is_there() {
        let (feed, reader, _, _) = pipe(64, refill(30_000, STALL));
        let reading = reading_dry(reader, 100);
        feed.send(Ok(audio(20_000, 1))).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(!reading.is_finished(), "20,000 of 30,000 bytes were enough");

        feed.send(Ok(audio(10_000, 2))).unwrap();

        let (_, got) = reading.join().unwrap();
        assert_eq!(got.unwrap(), audio(20_000, 1)[..100]);
    }

    #[test]
    fn reading_waits_no_longer_than_it_may() {
        let (feed, reader, _, _) = pipe(64, refill(30_000, Duration::from_millis(600)));
        let started = Instant::now();
        let reading = reading_dry(reader, 100);
        feed.send(Ok(audio(20_000, 1))).unwrap();
        let (_, got) = reading.join().unwrap();
        let waited = started.elapsed();
        assert_eq!(got.unwrap(), audio(20_000, 1)[..100]);
        assert!((Duration::from_millis(600)..Duration::from_secs(5)).contains(&waited), "{waited:?}");
    }

    #[test]
    fn it_gathers_only_when_the_download_was_outrun_and_then_again() {
        let (feed, reader, _, _) = pipe(64, refill(16_000, STALL));
        feed.send(Ok(audio(16_000, 1))).unwrap();
        let (mut reader, _) = read_once(reader, 1).join().unwrap();
        // Enough was gathered once: what is there is read on without waiting.
        let mut rest = vec![0; 15_999];
        reader.read_exact(&mut rest).unwrap();

        let reading = reading_dry(reader, 10);
        feed.send(Ok(audio(5000, 2))).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(!reading.is_finished(), "it was outrun and did not gather");
        feed.send(Ok(audio(11_000, 3))).unwrap();
        assert_eq!(reading.join().unwrap().1.unwrap(), audio(5000, 2)[..10]);
    }

    #[test]
    fn a_body_shorter_than_what_is_gathered_is_read_at_once() {
        let (feed, reader, _, _) = pipe(64, refill(1 << 20, STALL));
        feed.send(Ok(vec![1, 2, 3])).unwrap();
        drop(feed);
        let started = Instant::now();
        let (mut reader, got) = read_once(reader, 10).join().unwrap();
        assert_eq!(got.unwrap(), [1, 2, 3]);
        assert_eq!(reader.read(&mut [0; 4]).unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn an_empty_body_ends_at_once() {
        let (feed, reader, _, _) = pipe(64, refill(1 << 20, STALL));
        drop(feed);
        let started = Instant::now();
        assert_eq!(read_once(reader, 10).join().unwrap().1.unwrap().len(), 0);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn a_failure_ends_the_wait_and_reaches_the_reader_after_the_bytes_before_it() {
        let (feed, reader, _, _) = pipe(64, refill(1 << 20, STALL));
        feed.send(Ok(vec![4, 5])).unwrap();
        feed.send(Err(std::io::Error::new(ErrorKind::ConnectionReset, "reset by test"))).unwrap();
        let started = Instant::now();
        let (mut reader, got) = read_once(reader, 10).join().unwrap();
        assert_eq!(got.unwrap(), [4, 5]);
        let failed = reader.read(&mut [0; 4]).map_err(|e| (e.kind(), e.to_string()));
        assert_eq!(failed, Err((ErrorKind::ConnectionReset, "reset by test".to_string())));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn abort_ends_the_wait() {
        let (feed, reader, abort, _) = pipe(64, refill(1 << 20, STALL));
        let reading = reading_dry(reader, 10);
        feed.send(Ok(vec![4, 5])).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!reading.is_finished());
        let started = Instant::now();
        abort.store(true, Ordering::Relaxed);
        let got = reading.join().unwrap().1.map_err(|e| (e.kind(), e.to_string()));
        assert_eq!(got, Err((ErrorKind::ConnectionAborted, "stream closed".to_string())));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        drop(feed);
    }

    #[test]
    fn without_gathering_the_first_byte_is_read_as_it_comes() {
        let (feed, reader, _, _) = pipe(64, None);
        feed.send(Ok(vec![9])).unwrap();
        let started = Instant::now();
        assert_eq!(read_once(reader, 10).join().unwrap().1.unwrap(), [9]);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        drop(feed);
    }

    #[test]
    fn no_more_is_downloaded_ahead_than_the_pieces_say() {
        for (pieces, refill) in [(3, None), (5, refill(1 << 20, Duration::from_millis(50)))] {
            let (feed, reader, _, taken) = pipe(pieces, refill);
            feed.send(Ok(audio(1 << 20, 1))).unwrap();
            // The pieces held, and one more that waits for its place.
            let most = (pieces + 1) * PIECE;
            let started = Instant::now();
            while taken.load(Ordering::SeqCst) < most && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(taken.load(Ordering::SeqCst), most, "{pieces} pieces");
            drop((feed, reader));
        }
    }
}

mod pipe_reader {
    use super::*;

    #[test]
    fn delivers_chunks_in_order_and_ends_when_the_sender_is_gone() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        tx.send(vec![1, 2, 3]).unwrap();
        tx.send(Vec::new()).unwrap();
        tx.send(vec![4]).unwrap();
        tx.send(vec![5, 6, 7, 8, 9]).unwrap();
        drop(tx);
        let mut reader = PipeReader::new(rx, Arc::new(AtomicBool::new(false)), Duration::from_secs(30));

        let (got, end) = read_all(&mut reader, 2);

        assert!(end.is_ok(), "clean end expected, got {end:?}");
        assert_eq!(got, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn reports_a_stalled_stream_after_the_stall_timeout() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        tx.send(vec![42]).unwrap();
        let mut reader = PipeReader::new(rx, Arc::new(AtomicBool::new(false)), Duration::from_millis(400));
        let mut buf = [0u8; 8];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], 42);

        let started = Instant::now();
        let err = reader.read(&mut buf).expect_err("a silent sender must time out");
        let waited = started.elapsed();
        drop(tx);

        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "stream stalled");
        assert!(waited >= Duration::from_millis(400), "gave up after only {waited:?}");
        assert!(waited < Duration::from_secs(5), "took {waited:?} to notice a 400 ms stall");
    }

    #[test]
    fn data_arriving_before_the_timeout_is_not_a_stall() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        let mut reader = PipeReader::new(rx, Arc::new(AtomicBool::new(false)), Duration::from_secs(10));
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            tx.send(vec![7, 8]).unwrap();
        });
        let mut buf = [0u8; 8];

        let n = reader.read(&mut buf).unwrap();
        sender.join().unwrap();

        assert_eq!(&buf[..n], [7, 8]);
    }

    #[test]
    fn abort_interrupts_a_blocked_read_promptly() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        let abort = Arc::new(AtomicBool::new(false));
        let mut reader = PipeReader::new(rx, abort.clone(), Duration::from_secs(60));
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            abort.store(true, Ordering::Relaxed);
        });

        let started = Instant::now();
        let err = reader.read(&mut [0u8; 8]).expect_err("an aborted read must fail");
        let waited = started.elapsed();
        setter.join().unwrap();
        drop(tx);

        // Not `Interrupted`: readers retry that kind, and an abandoned stream must stay closed.
        assert_eq!(err.kind(), ErrorKind::ConnectionAborted);
        assert_eq!(err.to_string(), "stream closed");
        assert!(waited < Duration::from_secs(5), "abort took {waited:?} to be noticed");
    }

    /// A body that delivers `prefix` and then blocks until the test drops the sending end.
    struct Stalling {
        prefix: Cursor<Vec<u8>>,
        hold: std::sync::mpsc::Receiver<()>,
    }

    impl Read for Stalling {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.prefix.read(buf)? {
                0 => {
                    let _ = self.hold.recv();
                    Ok(0)
                }
                n => Ok(n),
            }
        }
    }

    #[test]
    fn spawn_pipe_with_timeout_reports_a_body_that_goes_silent() {
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let body = Stalling { prefix: Cursor::new(vec![9, 8, 7]), hold };
        let mut reader = spawn_pipe_with_timeout(body, Arc::new(AtomicBool::new(false)), Duration::from_millis(400));
        let mut buf = [0u8; 8];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], [9, 8, 7]);

        let started = Instant::now();
        let err = reader.read(&mut buf).expect_err("a silent body must time out");
        let waited = started.elapsed();
        drop(release);

        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "stream stalled");
        assert!(waited >= Duration::from_millis(400) && waited < Duration::from_secs(5), "gave up after {waited:?}");
    }

    #[test]
    fn the_default_stall_timeout_is_twenty_seconds() {
        assert_eq!(DEFAULT_STALL_TIMEOUT, Duration::from_secs(20));
    }

    #[test]
    fn spawn_pipe_carries_the_whole_body_through_the_download_thread() {
        // Larger than one 8 KiB hop, and not a multiple of it.
        let body = audio(100_003, 5);
        let mut reader = spawn_pipe(Cursor::new(body.clone()), Arc::new(AtomicBool::new(false)));

        let (got, end) = read_all(&mut reader, 1000);

        assert!(end.is_ok(), "clean end expected, got {end:?}");
        assert_eq!(got.len(), body.len());
        assert!(got == body, "bytes differ from the body that was sent");
        assert_eq!(reader.read(&mut [0u8; 16]).map_err(|e| e.kind()), Ok(0), "the end stays the end");
    }

    /// A body that hands out its steps in order and then reports the end of the stream.
    struct Scripted(std::collections::VecDeque<std::io::Result<Vec<u8>>>);

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(Err(e)) => Err(e),
                Some(Ok(bytes)) => {
                    assert!(bytes.len() <= buf.len(), "test step larger than the pipe's buffer");
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
            }
        }
    }

    /// The `(kind, message)` of a failed read, or the byte count of a successful one.
    fn outcome(result: std::io::Result<usize>) -> Result<usize, (ErrorKind, String)> {
        result.map_err(|e| (e.kind(), e.to_string()))
    }

    #[test]
    fn a_body_that_fails_reaches_the_reader_as_that_error_after_the_bytes_before_it() {
        let first = audio(8000, 1);
        let second = audio(5003, 2);
        // (case, the body's error, the (kind, message) the reader must see, through spawn_pipe)
        let cases: Vec<(&str, std::io::Error, (ErrorKind, &str), bool)> = vec![
            ("reset with a message", std::io::Error::new(ErrorKind::ConnectionReset, "reset by the proxy"), (ErrorKind::ConnectionReset, "reset by the proxy"), true),
            // Not UnexpectedEof, which the demuxer takes for the end of the media.
            ("unexpected end", std::io::Error::new(ErrorKind::UnexpectedEof, "peer closed early"), (ErrorKind::ConnectionReset, "peer closed early"), false),
            ("other kind", std::io::Error::other("tls: bad record mac"), (ErrorKind::Other, "tls: bad record mac"), true),
            // An error without a message displays as the kind's description.
            ("bare kind", std::io::Error::from(ErrorKind::TimedOut), (ErrorKind::TimedOut, "timed out"), false),
        ];
        let mut bad = Vec::new();
        for (case, error, (kind, message), plain_spawn) in cases {
            let body = Scripted([Ok(first.clone()), Ok(second.clone()), Err(error), Ok(audio(10, 3))].into());
            let abort = Arc::new(AtomicBool::new(false));
            let mut reader =
                if plain_spawn { spawn_pipe(body, abort) } else { spawn_pipe_with_timeout(body, abort, Duration::from_secs(30)) };

            let (got, end) = read_all(&mut reader, 1000);
            let later: Vec<_> = (0..2).map(|_| outcome(reader.read(&mut [0u8; 16]))).collect();

            let expected = Err((kind, message.to_string()));
            expect(&mut bad, got == [first.clone(), second.clone()].concat(), format!("{case}: {} bytes before the error, expected 13003", got.len()));
            expect(&mut bad, end.as_ref().map_err(|e| (e.kind(), e.to_string())) == Err((kind, message.to_string())), format!("{case}: ended with {end:?}, expected {expected:?}"));
            expect(&mut bad, later == [expected.clone(), expected.clone()], format!("{case}: later reads {later:?}, expected {expected:?} twice"));
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    #[test]
    fn a_server_that_promises_more_bytes_than_it_sends_is_an_error_not_the_end() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/song.mp3", listener.local_addr().unwrap());
        let body = audio(3000, 4);
        let sent = body.clone();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                conn.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 5000\r\n\r\n").unwrap();
            conn.write_all(&sent).unwrap();
        });

        let stream = playr::net::open_url(&url, Arc::new(AtomicBool::new(false)), Box::new(|_| {}));
        let mut source = stream.unwrap_or_else(|e| panic!("{e}")).source;
        let (got, end) = read_all(&mut source, 700);

        assert_eq!(got, body);
        let kind = end.expect_err("2000 promised bytes never came").kind();
        assert_ne!(kind, ErrorKind::UnexpectedEof, "the demuxer takes that for the end of the media");
    }

    fn expect(bad: &mut Vec<String>, ok: bool, message: String) {
        if !ok {
            bad.push(message);
        }
    }

    #[test]
    fn an_interrupted_body_read_is_retried_not_reported() {
        let body = Scripted(
            [
                Ok(vec![1, 2, 3]),
                Err(std::io::Error::new(ErrorKind::Interrupted, "signal")),
                Err(std::io::Error::new(ErrorKind::Interrupted, "signal again")),
                Ok(vec![4, 5]),
            ]
            .into(),
        );
        let mut reader = spawn_pipe(body, Arc::new(AtomicBool::new(false)));

        let (got, end) = read_all(&mut reader, 2);

        assert!(end.is_ok(), "clean end expected, got {end:?}");
        assert_eq!(got, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn with_failure_reports_the_recorded_failure_once_the_sent_bytes_are_read() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        tx.send(vec![11, 12, 13]).unwrap();
        drop(tx);
        let slot = Arc::new(Mutex::new(Some((ErrorKind::PermissionDenied, "proxy said no".to_string()))));
        let mut reader = PipeReader::with_failure(rx, Arc::new(AtomicBool::new(false)), Duration::from_secs(30), slot);
        let mut buf = [0u8; 8];

        let first = outcome(reader.read(&mut buf));
        let bytes = buf[..3].to_vec();
        let then: Vec<_> = (0..2).map(|_| outcome(reader.read(&mut buf))).collect();

        let failure = Err((ErrorKind::PermissionDenied, "proxy said no".to_string()));
        assert_eq!((first, bytes), (Ok(3), vec![11, 12, 13]));
        assert_eq!(then, [failure.clone(), failure]);
    }

    #[test]
    fn with_failure_and_an_empty_slot_ends_like_new() {
        let (tx, rx) = sync_channel::<Vec<u8>>(8);
        tx.send(vec![21, 22]).unwrap();
        drop(tx);
        let mut reader = PipeReader::with_failure(rx, Arc::new(AtomicBool::new(false)), Duration::from_secs(30), Arc::default());

        let (got, end) = read_all(&mut reader, 8);

        assert!(end.is_ok(), "clean end expected, got {end:?}");
        assert_eq!(got, [21, 22]);
        assert_eq!(outcome(reader.read(&mut [0u8; 8])), Ok(0));
    }
}
