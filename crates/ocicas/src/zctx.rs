//! zstd contexts kept between operations.
//!
//! The store uses the safe Rust `zstd-codec` codec. A chunk's encoder tables and
//! block buffers, and a decoder's state and window, take about 1 MiB or more. A
//! fresh context per frame repeats those allocations and touches pages the
//! allocator released. Each reused encoder writes the same frame bytes as a fresh
//! one.
//!
//! Vendored from virtkit's `vk-registry/src/zctx.rs`, with whole-buffer
//! compression in place of its streaming encoder and a window limit per decoder.

use std::io::{self, Read};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Largest window a frame may declare by default, zstd's own default limit for
/// decoders. The window buffer grows with the bytes decoded, not with the
/// declaration.
const MAX_WINDOW: u64 = 1 << 27;

/// Idle contexts kept per pool. A full pool drops any additional context
/// returned to it.
const MAX_IDLE: usize = 16;

/// Retained heap bytes per context, above what a chunk of the maximum size needs.
/// A sender can declare a large window for a pulled frame, up to the limit its
/// decoder was taken with, so decoders trim their buffers past this.
const MAX_KEPT: usize = 8 << 20;

/// The level of every frame the store writes. Identical chunks must compress to
/// identical bytes to deduplicate by compressed digest. `Better` stands in for
/// libzstd's level 3, which earlier releases wrote.
const LEVEL: zstd_codec::Level = zstd_codec::Level::Better;

/// A decoder's or an encoder's tables and buffers. Each frame starts from its own
/// header and clears what it reads of them, so a context needs no reset after an
/// abandoned or failed frame.
pub(crate) trait Context: Sized {
    /// Bytes allocated to the context.
    fn size(&self) -> usize;
}

impl Context for zstd_codec::State {
    fn size(&self) -> usize {
        zstd_codec::State::size(self)
    }
}

impl Context for zstd_codec::Encoder {
    fn size(&self) -> usize {
        zstd_codec::Encoder::size(self)
    }
}

/// Idle contexts and their constructor.
pub(crate) struct Pool<T> {
    idle: Mutex<Vec<T>>,
    create: fn() -> T,
}

static DECODERS: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
static ENCODERS: Pool<zstd_codec::Encoder> = Pool::with(encoder);

fn encoder() -> zstd_codec::Encoder {
    zstd_codec_cpu::encoder(LEVEL)
}

impl<T: Context> Pool<T> {
    const fn with(create: fn() -> T) -> Self {
        Pool {
            idle: Mutex::new(Vec::new()),
            create,
        }
    }

    /// The idle list remains valid after a panic because each push or pop is
    /// complete or has made no change.
    fn idle(&self) -> MutexGuard<'_, Vec<T>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An idle context, or a new one if the pool is empty.
    fn take(&'static self) -> Pooled<T> {
        // Pop in a separate statement so the lock is released before creating one.
        let kept = self.idle().pop();
        Pooled {
            ctx: Some(kept.unwrap_or_else(self.create)),
            pool: self,
        }
    }
}

/// A checked-out context. On drop, its [`Pool`] keeps it if both limits allow.
pub(crate) struct Pooled<T: Context + 'static> {
    /// `None` only while the context is out of it.
    ctx: Option<T>,
    pool: &'static Pool<T>,
}

impl<T: Context> Pooled<T> {
    /// Take the context out. Nothing goes back to the pool unless [`Pooled::put`]
    /// does.
    fn take(&mut self) -> io::Result<T> {
        self.ctx
            .take()
            .ok_or_else(|| io::Error::other("missing zstd context"))
    }

    fn put(&mut self, ctx: T) {
        self.ctx = Some(ctx);
    }
}

impl<T: Context> Drop for Pooled<T> {
    fn drop(&mut self) {
        let Some(ctx) = self.ctx.take() else {
            return;
        };
        if ctx.size() > MAX_KEPT {
            return;
        }
        let mut idle = self.pool.idle();
        if idle.len() < MAX_IDLE {
            idle.push(ctx);
        }
    }
}

/// Counts the bytes its reader returned.
struct Counted<R> {
    inner: R,
    bytes: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
}

/// Reads concatenated frames as one stream. Empty input is an incomplete frame,
/// as with `zstd::stream::read::Decoder`.
pub(crate) struct Decoder<R: Read> {
    /// `None` only after `drop` takes the reader.
    reader: Option<zstd_codec::Reader<Counted<R>>>,
    state: Pooled<zstd_codec::State>,
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(reader) = self.reader.as_mut() else {
            return Err(io::Error::other("missing zstd context"));
        };
        let n = reader.read(buf)?;
        if n == 0 && !buf.is_empty() && reader.get_ref().bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete frame",
            ));
        }
        Ok(n)
    }
}

impl<R: Read> Drop for Decoder<R> {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            // Keep the tables of a state whose window buffer grew past the limit.
            let mut state = reader.into_state();
            state.trim(MAX_KEPT);
            self.state.put(state);
        }
    }
}

/// Decode frames from `reader`. A frame may declare any window zstd's default
/// limit admits (128 MiB).
pub(crate) fn decoder<R: Read>(reader: R) -> io::Result<Decoder<R>> {
    decoder_from(&DECODERS, reader, MAX_WINDOW)
}

/// Like [`decoder`], but reject a declared window over `1 << window_log_max`
/// bytes before allocating it. A single-segment frame uses its content size
/// as its window.
pub(crate) fn decoder_windowed<R: Read>(reader: R, window_log_max: u32) -> io::Result<Decoder<R>> {
    let max = 1u64.checked_shl(window_log_max).unwrap_or(u64::MAX);
    decoder_from(&DECODERS, reader, max)
}

fn decoder_from<R: Read>(
    pool: &'static Pool<zstd_codec::State>,
    reader: R,
    max_window: u64,
) -> io::Result<Decoder<R>> {
    let mut state = pool.take();
    let taken = state.take()?;
    let counted = Counted {
        inner: reader,
        bytes: 0,
    };
    Ok(Decoder {
        reader: Some(zstd_codec::Reader::with_state(counted, max_window, taken)),
        state,
    })
}

/// Compress `raw` as one frame at [`LEVEL`] with its content size in the header.
pub(crate) fn compress(raw: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    compress_into(raw, &mut frame)?;
    Ok(frame)
}

/// [`compress`] into a buffer the caller keeps from one frame to the next. The
/// frame overwrites `frame`.
pub(crate) fn compress_into(raw: &[u8], frame: &mut Vec<u8>) -> io::Result<()> {
    compress_from(&ENCODERS, raw, frame)
}

fn compress_from(
    pool: &'static Pool<zstd_codec::Encoder>,
    raw: &[u8],
    frame: &mut Vec<u8>,
) -> io::Result<()> {
    let mut state = pool.take();
    let mut enc = state.take()?;
    frame.clear();
    enc.compress(raw, frame);
    enc.trim(MAX_KEPT);
    state.put(enc);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chunker::MAX_CHUNK_SIZE;
    use std::io::Write;

    /// Partly compressible test data with a repeatable mix of random and patterned bytes.
    pub(crate) fn sample(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|i| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                if i % 7 < 4 {
                    (state >> 56) as u8
                } else {
                    (i % 13) as u8
                }
            })
            .collect()
    }

    /// The frame a new encoder writes for `raw`, checked against the C decoder.
    pub(crate) fn fresh_frame(raw: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        zstd_codec::Encoder::new(LEVEL).compress(raw, &mut frame);
        let back = zstd::decode_all(&frame[..]).unwrap();
        assert!(back == raw, "{} bytes back from {}", back.len(), raw.len());
        frame
    }

    /// A frame the C library writes for `raw`, its size in the header, as
    /// earlier releases stored chunks.
    fn reference_frame(raw: &[u8]) -> Vec<u8> {
        zstd::bulk::compress(raw, 3).unwrap()
    }

    fn encode(pool: &'static Pool<zstd_codec::Encoder>, raw: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        compress_from(pool, raw, &mut frame).unwrap();
        frame
    }

    fn decode(pool: &'static Pool<zstd_codec::State>, frames: &[u8]) -> io::Result<Vec<u8>> {
        decode_within(pool, frames, MAX_WINDOW)
    }

    fn decode_within(
        pool: &'static Pool<zstd_codec::State>,
        frames: &[u8],
        max_window: u64,
    ) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        decoder_from(pool, frames, max_window)?.read_to_end(&mut out)?;
        Ok(out)
    }

    /// A frame of `raw`, without its size in the header, whose header asks the
    /// decoder for a `1 << window_log` byte window.
    pub(crate) fn frame_with_window(raw: &[u8], window_log: u32) -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        enc.window_log(window_log).unwrap();
        enc.include_contentsize(false).unwrap();
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    /// A reused encoder produces the same frame bytes as a fresh encoder, whether the
    /// preceding input was larger or smaller, and records the content size. So does a
    /// reused frame buffer.
    #[test]
    fn a_reused_encoder_writes_the_frames_a_new_one_does() {
        static POOL: Pool<zstd_codec::Encoder> = Pool::with(encoder);
        let mut frame = Vec::new();
        for (len, seed) in [
            (0, 1),
            (1, 2),
            (100_000, 3),
            (MAX_CHUNK_SIZE, 4),
            (300, 5),
            (MAX_CHUNK_SIZE, 6),
            (70_000, 7),
            (200_000, 8),
        ] {
            let raw = sample(len, seed);
            compress_from(&POOL, &raw, &mut frame).unwrap();
            assert_eq!(frame, fresh_frame(&raw), "{len} bytes");
            assert_eq!(
                zstd_codec::content_size(&frame).unwrap(),
                Some(len as u64),
                "{len} bytes"
            );
            assert_eq!(POOL.idle().len(), 1, "the context went back to the pool");
        }
    }

    /// Threads sharing a pool each get a context of their own and write the frames a
    /// fresh encoder does.
    #[test]
    fn concurrent_encoders_do_not_share_a_context() {
        static POOL: Pool<zstd_codec::Encoder> = Pool::with(encoder);
        std::thread::scope(|scope| {
            for seed in 50..58 {
                scope.spawn(move || {
                    for round in 0..20 {
                        let raw = sample(50_000 + 7_000 * round, seed + round as u64);
                        assert_eq!(encode(&POOL, &raw), fresh_frame(&raw));
                    }
                });
            }
        });
        let idle = POOL.idle().len();
        assert!((1..=8).contains(&idle), "{idle} idle contexts");
    }

    /// A reused decoder reads back-to-back frames, those of earlier releases
    /// included, and still decodes a valid frame after truncated or corrupt input.
    #[test]
    fn a_reused_decoder_reads_what_a_new_one_does() {
        static POOL: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
        let (a, b) = (sample(300_000, 9), sample(MAX_CHUNK_SIZE, 10));
        let (fa, fb) = (reference_frame(&a), fresh_frame(&b));

        assert_eq!(decode(&POOL, &fa).unwrap(), a);
        assert_eq!(decode(&POOL, &fb).unwrap(), b);
        assert_eq!(
            decode(&POOL, &[fa.clone(), fb.clone()].concat()).unwrap(),
            [a.clone(), b.clone()].concat()
        );
        assert_eq!(
            decode(&POOL, &[]).ok(),
            zstd::decode_all(&[][..]).ok(),
            "no input at all"
        );

        let cut = decode(&POOL, &fb[..fb.len() / 2]).unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof, "{cut}");
        let mut head = [0u8; 1000];
        decoder_from(&POOL, &fb[..], MAX_WINDOW)
            .unwrap()
            .read_exact(&mut head)
            .unwrap();
        assert_eq!(head[..], b[..1000]);
        assert_eq!(decode(&POOL, &fa).unwrap(), a);

        // Corrupt compressed data can decode successfully to different bytes.
        assert!(decode(&POOL, b"not a zstd frame").is_err());
        let mut corrupt = fa.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid..mid + 64].fill(0xff);
        assert_ne!(decode(&POOL, &corrupt).ok(), Some(a.clone()));
        assert_eq!(decode(&POOL, &fa).unwrap(), a);

        assert_eq!(POOL.idle().len(), 1, "one context served them all");
    }

    /// The pool keeps at most [`MAX_IDLE`] contexts, however many were out at once,
    /// and none larger than [`MAX_KEPT`].
    #[test]
    fn the_pool_is_bounded() {
        static POOL: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
        let out: Vec<_> = (0..MAX_IDLE + 5).map(|_| POOL.take()).collect();
        assert_eq!(POOL.idle().len(), 0);
        drop(out);
        assert_eq!(POOL.idle().len(), MAX_IDLE);

        // A window wider than the retention limit lets the decoder's buffer grow
        // past it. The state is kept without that buffer.
        static BIG: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
        let raw = sample(12 << 20, 11);
        let frame = frame_with_window(&raw, 26);
        assert_eq!(decode(&BIG, &frame).unwrap(), raw);
        let kept: Vec<usize> = BIG.idle().iter().map(Context::size).collect();
        assert_eq!(kept.len(), 1);
        assert!(kept[0] <= MAX_KEPT, "{} bytes kept", kept[0]);
        let raw = sample(MAX_CHUNK_SIZE, 12);
        assert_eq!(decode(&BIG, &fresh_frame(&raw)).unwrap(), raw);
        assert_eq!(BIG.idle().len(), 1);
    }

    /// After rejecting an oversized window, the pooled context can decode
    /// the next frame. Each checkout uses its own window limit.
    #[test]
    fn a_window_limit_holds_for_one_checkout() {
        static POOL: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
        let limit = 1 << crate::index::CHUNK_WINDOW_LOG_MAX;
        let small = sample(100_000, 13);
        let wide = frame_with_window(&small, 26);

        let refused = decode_within(&POOL, &wide, limit).unwrap_err();
        assert!(refused.to_string().contains("window"), "{refused}");
        assert_eq!(POOL.idle().len(), 1, "the refusing context is kept");

        let chunk = sample(MAX_CHUNK_SIZE, 14);
        let decoded = decode_within(&POOL, &fresh_frame(&chunk), limit).unwrap();
        assert_eq!(decoded, chunk);
        assert_eq!(POOL.idle().len(), 1, "the same context decoded it");

        assert_eq!(decode(&POOL, &wide).unwrap(), small);
    }

    /// A frame of known content size declaring a window over the limit is
    /// refused from its header, whatever room the reader is given. So is one
    /// that follows a frame within the limit.
    #[test]
    fn a_declared_window_over_the_limit_is_refused_before_decoding() {
        let log = crate::index::CHUNK_WINDOW_LOG_MAX;
        let raw = vec![0u8; 9 << 20];
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        enc.window_log(log + 1).unwrap();
        enc.set_pledged_src_size(Some(raw.len() as u64)).unwrap();
        enc.write_all(&raw).unwrap();
        let wide = enc.finish().unwrap();
        assert_eq!(zstd_codec::content_size(&wide).unwrap(), Some(9 << 20));
        assert!(zstd_codec::frame_info(&wide).unwrap().window_size > 1 << log);

        for room in [1 << 10, 16 << 20] {
            let mut out = vec![0u8; room];
            let refused = decoder_windowed(&wide[..], log)
                .and_then(|mut decoder| decoder.read(&mut out))
                .unwrap_err();
            assert!(refused.to_string().contains("window"), "{refused}");
        }
        let chunk = sample(MAX_CHUNK_SIZE, 16);
        let both = [fresh_frame(&chunk), wide].concat();
        let mut out = Vec::new();
        assert!(
            decoder_windowed(&both[..], log)
                .unwrap()
                .read_to_end(&mut out)
                .is_err()
        );

        // What the store writes passes: a chunk of the maximum size, alone or
        // after another, in this release's frames or the earlier ones.
        for frame in [fresh_frame(&chunk), reference_frame(&chunk)] {
            for (frames, chunks) in [(frame.clone(), 1), ([frame.clone(), frame].concat(), 2)] {
                let mut out = Vec::new();
                decoder_windowed(&frames[..], log)
                    .unwrap()
                    .read_to_end(&mut out)
                    .unwrap();
                assert_eq!(out.len(), chunks * MAX_CHUNK_SIZE);
            }
        }
    }

    /// The limit admits a window of exactly its size and none above, on the
    /// first frame of a stream or on a later one.
    #[test]
    fn a_window_limit_is_exact_and_holds_across_frames() {
        static POOL: Pool<zstd_codec::State> = Pool::with(zstd_codec_cpu::state);
        let log = crate::index::CHUNK_WINDOW_LOG_MAX;
        assert_eq!(1usize << log, 8 << 20);
        let raw = sample(100_000, 15);
        let (at, over) = (
            frame_with_window(&raw, log),
            frame_with_window(&raw, log + 1),
        );

        assert_eq!(decode_within(&POOL, &at, 1 << log).unwrap(), raw);
        assert!(decode_within(&POOL, &over, 1 << log).is_err());

        let both = [at, over].concat();
        let mut stream = decoder_from(&POOL, &both[..], 1 << log).unwrap();
        let mut first = vec![0; raw.len()];
        stream.read_exact(&mut first).unwrap();
        assert_eq!(first, raw);
        let refused = stream.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(refused.to_string().contains("window"), "{refused}");
    }
}
