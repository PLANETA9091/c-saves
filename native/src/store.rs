//! CRS2 container: append-only segments, content-addressed blobs, chunk
//! recipes, tombstones, background compaction, versioned shared zstd
//! dictionaries, two-tier compression.
//!
//! Layout `<world>/c-saves/<kind>/`:
//!   * `seg-<id>.log`     — append-only segment files (64MB roll)
//!   * `dicts/dict-N.bin` — shared zstd dictionaries (versioned)
//!
//! Record framing (little-endian): `[u32 body_len][u32 crc32(body)][body]`
//! Body kinds:
//!   * 1 BLOB-legacy `[u8 dict][u64 hi][u64 lo][u32 raw][u32 cl][comp]`
//!   * 2 CHUNK       `[u64 key][u32 rec_len][recipe..]`
//!   * 3 DEL         `[u64 key]`
//!   * 4 BLOB2       `[u8 dict][u32 id][u64 hi][u64 lo][u32 raw][u32 cl][comp]`
//!
//! Recipe modes:
//!   * 0 whole-by-hash `[0][hi][lo]`                                  (legacy)
//!   * 1 split-by-hash + inline tail `[1][n][n x hi,lo][dict][cl][raw][comp]` (legacy)
//!   * 2 split-by-id    `[2][n][n x zigzag-varint id-delta][tail]`
//!   * 3 whole-by-id    `[3][varint id]`
//!   * 4 split-by-hash  `[4][n][n x hi,lo][tail]`
//! tail kinds (modes 2/4): 0 none | 1 inline `[dict][cl][raw][comp]`
//!                         | 2 blob-by-varint-id | 3 blob-by-hash
//!
//! Size levers: section-level content dedup, tail dedup, id/varint recipes,
//! 112KB retrained shared dictionaries, hot tier (zstd fast level -3 —
//! import +13% vs level 3 at an identical DRAINED size, v0.9.24) on the
//! write path, cold tier (level 19) recompression during background
//! compaction.

use crate::chunknbt::{self, Hash, Split};
use crc32fast::Hasher as Crc;
use memmap2::Mmap;
use parking_lot::{Condvar, Mutex, RwLock};
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

const SEG_ROLL: u64 = 64 * 1024 * 1024;
const BUF_CAP: usize = 1 << 20;
const MAX_SECTIONS: usize = 255;
const NO_ID: u32 = u32::MAX;
/// Import-path hot-slab batching: a write carrying at least this many
/// sections AND this much raw section bytes goes into ONE hot-tier slab
/// frame instead of one zstd frame per section (~130 calls of 0.25-4 KiB
/// measured 16.5% of import wall time; the frame also gives zstd the
/// whole-chunk window). Below the thresholds the entry-table + record
/// overhead would beat the saved calls — the per-blob path stays.
const HOT_SLAB_MIN_SECS: usize = 8;
const HOT_SLAB_MIN_RAW: usize = 8 * 1024;
/// SLAB V2 kind-bit marking a HOT-tier slab (write-path batch frame).
/// scan() reconstructs these members with cold=false so the pack pass can
/// still re-group them into 4-8 MiB cold frames; pack-produced slabs (no
/// bit) rebuild as cold=true and stay in place. Legacy containers written
/// before the bit never carry it — they rebuild exactly as before.
const SLAB_KIND_HOT: u8 = 0x40;
/// v0.9.41: dict_id sentinel marking an LZMA2-compressed slab stream
/// (CSAVES_COLD_CODEC=lzma2). Rides in the same wire byte as the zstd dict
/// id, so every read path dispatches through the one decompress() hook with
/// zero call-site changes (the 0.9.39 raw-sentinel property). 0xFF stays
/// RAW (hot frames); dict ids for BLOBS are assigned 1..=253 from here on —
/// training stops at the 254 line, so a fresh store can never mint dict
/// version 0xFE. A pre-existing store with dict-254 files on disk would
/// misroute those blobs; reaching 254 retrains in one store lifetime is
/// already past the documented exhaustion edge, same reasoning class as
/// the 0xFF reservation.
const SLAB_CODEC_LZMA2: u8 = 0xFE;
/// v0.9.85: multithreaded LZMA2 cold slab streams. The MT encoder is the
/// .xz BLOCKED container (liblzma has no raw-LZMA2 MT encoder), so the wire
/// form differs from the raw stream above — its own codec stamp keeps old
/// stores decoding exactly as stored, and the block boundaries only trade
/// a little ratio for N-way pack parallelism.
const SLAB_CODEC_LZMA2_MT: u8 = 0xFD;
/// v0.9.90: raw LZMA2 cold slab streams with the TUNED literal filter —
/// preset 6|EXTREME plus explicit lc=4, lp=0, pb=0 (shipped 6|E is the
/// preset-6 default lc=3 lp=0 pb=2). Measured on the JJ member stream
/// (12 130 unique members, single 6.29 MiB slab group, 24 B entry rows):
/// 904 466 B vs 915 488 B shipped = -1.20% at identical encode wall
/// (4.1 s both). lc/pb are PART OF THE LZMA WIRE FORMAT, and the raw
/// stream carries no properties — so the tuned config gets its own stamp
/// and its own decoder branch; 0xFE streams keep decoding with the legacy
/// preset-6 defaults forever. The dict size is untouched (preset-6 8 MiB
/// on both stamps), so decode memory and the read-stage window are
/// identical. CSAVES_LZMA_TUNE=0 mints legacy 0xFE streams again.
const SLAB_CODEC_LZMA2_TUNE: u8 = 0xFC;
/// v0.9.91: HASHLESS canon-slab entry tables. The per-member 16 B content
/// hash inside the compressed slab stream measured -20.4% of the whole
/// stream on the JJ corpus (1 134 167 B with hashes vs 903 280 B without —
/// the 12 873 rows are ~25% of the stream and the hash column is its
/// near-incompressible part). The identity is RECOMPUTABLE at scan(): for
/// CSEC4 members the dedup key IS hash_of(stored bytes) (chunknbt re-keys
/// sections by hash_of(canonical wire bytes) and shift-ref members by
/// hash_of(ref bytes)), so the scan-side parse hashes each member raw with
/// xxh3_128 and restores the exact same map — zero reopen cost (xxh3 runs
/// at tens of GB/s over the already-decoded stream). Stamps: 0xFA = raw
/// LZMA2 (tuned lc=4/lp=0/pb=0 config) hashless canon rows, 0xF9 = the MT
/// blocked .xz form of the same, 0xF8 = zstd cold_level fallback carrying
/// hashless rows (the lzma-encode-failure path must keep rows and stamp in
/// the same family). GLOB slabs (0x80 kind bit) are OUT OF SCOPE: their
/// stored gid streams hash differently from the canonical identities the
/// write path dedups on, so they keep 0xFC/0xFD stamps and hash rows.
/// CSAVES_SLAB_HASHES=0 mints hashed rows again (ops lever).
const SLAB_CODEC_LZMA2_NH: u8 = 0xFA;
const SLAB_CODEC_LZMA2_MT_NH: u8 = 0xF9;
const SLAB_CODEC_ZSTD_NH: u8 = 0xF8;
/// v0.9.93: HASHLESS GLOB slabs — RETIRED in v0.9.95 (never minted: see the
/// glob_triple comment in the pack path; the glob form is not byte-lossless
/// for light-bearing RLE sections, so the scan-side identity recompute
/// drifts). The stamps and their decode branches STAY for containers minted
/// during the 0.9.93 window: 0xF7 = raw LZMA2 tuned glob-hashless rows,
/// 0xF6 = the MT blocked .xz form, 0xF5 = the zstd fallback; their identity
/// recompute routes 0xCB/0xCC members through the registry reconstruction
/// (best effort — content whose glob roundtrip is byte-exact resolves
/// exactly, the rest fails the invariant scan LOUDLY rather than corrupting
/// silently, and the next drain re-hashes them).
const SLAB_CODEC_LZMA2_GNH: u8 = 0xF7;
const SLAB_CODEC_LZMA2_GMT_NH: u8 = 0xF6;
const SLAB_CODEC_ZSTD_GNH: u8 = 0xF5;
/// v0.9.113: PER-MEMBER HYBRID rows — the 0xF7 family's all-or-nothing
/// GROUP gate relaxed to a PER-MEMBER one. The tab carries an n-bit bitmap
/// at the head; bitmap-0 rows are hashless (the identity is recomputed at
/// scan through the exact v0.9.97 derivation — glob members via registry
/// reconstruction + canonical re-encode, canon bytes via hash_of), bitmap-1
/// rows carry the 16 B write-time hash (the divergent class: the glob
/// roundtrip is semantic-lossless but not byte-lossless for members whose
/// section carries data the gid stream cannot express — dead palette
/// entries, RLE/light forms — so their identity is NOT derivable). Census
/// on the drained Tectonic full-dimension corpus: 912/1286 glob members
/// pass + every canon row riding the glob slab is hash-derivable -> the
/// overworld tab loses 21,225 of 34,760 raw bytes (the hash column is the
/// near-incompressible part) ~ -19.5% of the cold overworld stamp. The
/// all-stable case keeps minting 0xF7 (no bitmap), the all-divergent case
/// keeps 0xFC/0xFD (full column), CSAVES_SLAB_HASHES=0 keeps the old wire.
const SLAB_CODEC_LZMA2_HYB: u8 = 0xF4;
const SLAB_CODEC_LZMA2_MT_HYB: u8 = 0xF3;
const SLAB_CODEC_ZSTD_HYB: u8 = 0xF2;
/// v0.9.135: raw LZMA2 with the lc0/lp0/pb0 literal coder (preset 6 both
/// sides — the alt_tune_probe showed the preset window never matters for
/// batch-record-sized streams, the whole win is lc=0). The stamp rides the
/// kind-0x0E batch record byte; slab streams never mint it (the slab tune
/// ladder kept lc4 on the packed-palette member class).
const SLAB_CODEC_LZMA2_LC0: u8 = 0xFB;
/// Env opt-out for hashless canon slabs ("0" = keep the hashed 0xFC/0xFD
/// wire; unset/any other value = hashless 0xFA/0xF9).
fn slab_hashless() -> bool {
    static H: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *H.get_or_init(|| std::env::var("CSAVES_SLAB_HASHES").as_deref() != Ok("0"))
}
/// Tuned literal coder bits for the 0xFC cold streams (encoder AND decoder
/// must agree — lc+lp must stay <= 4).
const LZMA2_COLD_LC: u32 = 4;
const LZMA2_COLD_LP: u32 = 0;
/// pb=0 beats the pb=2 default by -0.38% alone; combined with lc=4 the
/// member stream lands at -1.20% (see SLAB_CODEC_LZMA2_TUNE docs).
const LZMA2_COLD_PB: u32 = 0;
/// Env opt-out for the tuned filter (ops lever): "0" keeps minting the
/// legacy 0xFE config; every other value / unset uses the tuned 0xFC.
fn cold_lzma_tuned() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("CSAVES_LZMA_TUNE").as_deref() != Ok("0"))
}
/// v0.9.139: CSAVES_LZMA_PRESET (1-6, default 6) — the cold-tier ENCODE
/// preset, the operator's pack-wall lever. preset 6 keeps the SHIPPED
/// 6|EXTREME config byte-identical; presets 1-5 run PLAIN (no EXTREME) —
/// the measured anchor: EXTREME eats the entire speed win (preset 3|E =
/// 3.1 MB/s vs preset 3 plain = 39.1 MB/s on the real corpus, 15x) while
/// buying back only 0.7% of the stream. Encoder-only: the raw decode side
/// stays pinned to the preset-6 8 MiB window, and any encode dict smaller
/// than the decode window decodes fine (LZMA distances never exceed the
/// encode dict). Presets 7-9 would need a BIGGER decode window than the
/// raw wire can carry (no dict size in the raw format) — an explicit
/// out-of-range value panics, never silently clamps (opt-in never degrades
/// silently). The MT .xz container is self-describing, so the knob rides
/// the MT path unchanged.
fn cold_lzma_preset() -> u32 {
    static T: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        match std::env::var("CSAVES_LZMA_PRESET").ok().and_then(|v| v.parse::<u32>().ok()) {
            Some(p) if (1..=6).contains(&p) => p,
            Some(p) => panic!(
                "CSAVES_LZMA_PRESET={p} outside 1..=6 — presets above 6 need a decode \
                 window the raw LZMA2 wire format cannot carry"
            ),
            None => LZMA2_COLD_PRESET,
        }
    })
}
/// The EXTREME search-depth flag rides preset 6 only — the shipped config.
/// Lower presets are the speed tier and run plain (see cold_lzma_preset).
fn cold_lzma_extreme() -> u32 {
    if cold_lzma_preset() == LZMA2_COLD_PRESET {
        LZMA2_COLD_EXTREME
    } else {
        0
    }
}
/// LZMA2 preset for cold slab streams (research probe point: -24.8% vs
/// zstd-6 on the real corpus). FIXED on both encode and decode so the raw
/// decoder's window always matches — CSAVES_COLD_LEVEL applies to the zstd
/// codec only.
///
/// v0.9.43: the ENCODER adds PRESET_EXTREME (deeper match search: nice_len
/// 273 vs 64). Measured on the real post-dedup member stream (12,130
/// members, one 6.29 MiB group): 940,873 -> 915,488 B = -2.70%, identical
/// bytes for 6e/8e/9e — the win is the search depth, NOT the window (a
/// preset-6 dict already covers the 8 MiB slab cap, and dict 64 MiB
/// measured +0.00%). EXTREME changes only encoder search params, so the
/// DECODE side stays new_preset(6): same 8 MiB window, same per-decode
/// memory, byte-compatible with every 0xFE stream ever written.
const LZMA2_COLD_PRESET: u32 = 6;
/// Encoder-only search-depth flag (lzma PRESET_EXTREME); never applied on
/// decode — the decode window comes from LZMA2_COLD_PRESET alone.
const LZMA2_COLD_EXTREME: u32 = liblzma::stream::PRESET_EXTREME;
/// chunks-map len marker: recipe lives inside a compressed kind-9 batch;
/// the real (rec_off, stream_off, len) is in `batch_idx`.
const BATCHED: u32 = u32::MAX;

/// Bucket hasher for keys that are ALREADY fingerprints: Hash (128-bit
/// content hash) and sequential u32 blob ids. Map correctness never relies
/// on the bucket hash (every probe full-key-compares), so uniformity is all
/// we need — one multiply per 64-bit half beats SipHash's ~25 ns on the
/// ~520 map ops each import chunk does in ensure_blobs.
#[derive(Default, Clone, Copy)]
pub(crate) struct RawHasher(u64);
impl std::hash::Hasher for RawHasher {
    #[inline]
    fn write_u128(&mut self, v: u128) {
        self.0 = (v as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ ((v >> 64) as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.0 = v as u64;
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0 ^ 0xcbf2_9ce4_8422_2325;
        for b in bytes {
            h = (h ^ *b as u64).wrapping_mul(0x1000_0000_01B3);
        }
        self.0 = h;
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}
/// BuildHasher pair for RawHasher (Default = zeroed).
#[derive(Default, Clone, Copy)]
pub(crate) struct RawBuild;
impl std::hash::BuildHasher for RawBuild {
    type Hasher = RawHasher;
    #[inline]
    fn build_hasher(&self) -> RawHasher {
        RawHasher(0)
    }
}

/// Per-thread reusable zstd compressor: zstd::bulk::compress creates a fresh
/// CCtx (workspace alloc + param setup) per call; the slab path compresses
/// one ~34 KiB frame per chunk, so the setup is pure overhead. Cached per
/// level — import threads stay on hot_level, the maintenance thread on
/// cold_level. Output is byte-identical to bulk::compress (same code path,
/// only the context lifetime differs).
thread_local! {
    static HOT_COMP: std::cell::RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> =
        const { std::cell::RefCell::new(None) };
}
// v0.9.41: tests must NOT set CSAVES_COLD_CODEC via set_var — same class
// of race as FORCE_GLOB (0.9.35): the codec resolves into a OnceLock and
// parallel tests would race it. Consulted only under cfg!(test).
pub static COLD_CODEC_TEST: (AtomicBool, AtomicU64) = (AtomicBool::new(false), AtomicU64::new(0));
// v0.9.45: the override is OWNED by the test thread that set it. Parallel
// tests serialize on ownership instead of racing: the 0.9.42 default flip
// (zstd -> lzma2) made foreign set(None) resets VISIBLE — an MT-pack test
// lost its zstd override to a concurrent lzma2 roundtrip's reset, the pack
// silently used LZMA2, and intra-frame MT (a zstd-path feature) never fired
// (CI: "MT path never fired ... mtjobs:0" on 612c4fe, 62/63 passed). Rules:
// set(Some) blocks while another thread holds the override (60 s cap steals
// it — the holder is presumed panicked-dead); set(None) releases ONLY the
// caller's own override, a foreign reset is a no-op.
#[cfg(test)]
pub(crate) fn set_cold_codec_for_tests(v: Option<&str>) {
    use std::sync::{Condvar, Mutex, MutexGuard};
    use std::thread::ThreadId;
    use std::time::Duration;
    static OWNER: Mutex<Option<ThreadId>> = Mutex::new(None);
    static CV: Condvar = Condvar::new();
    let me = std::thread::current().id();
    let mut owner: MutexGuard<'_, Option<ThreadId>> =
        OWNER.lock().unwrap_or_else(|e| e.into_inner());
    match v {
        Some(v) => {
            while owner.map(|h| h != me).unwrap_or(false) {
                let (g, t) = CV
                    .wait_timeout(owner, Duration::from_secs(60))
                    .unwrap_or_else(|e| e.into_inner());
                owner = g;
                if t.timed_out() {
                    break; // steal: the holder died without releasing
                }
            }
            *owner = Some(me);
            let id = match v {
                "lzma2" => 1u64,
                _ => 0u64,
            };
            COLD_CODEC_TEST.1.store(id, Ordering::Relaxed);
            COLD_CODEC_TEST.0.store(true, Ordering::Relaxed);
        }
        None => {
            if *owner == Some(me) {
                *owner = None;
                COLD_CODEC_TEST.0.store(false, Ordering::Relaxed);
                CV.notify_all();
            }
            // foreign reset: no-op — must not clear a concurrent holder
        }
    }
}

/// Resolved ONCE: cold slab streams go through LZMA2 (preset 6) instead of
/// zstd. v0.9.42: LZMA2 IS THE DEFAULT — the research probe measured -24.8%
/// vs zstd-6 on the real corpus, the real-container bench -20.5% (1.70 ->
/// 1.35 MiB, x0.11 -> x0.08 vs anvil), the cold-read verify wall measured
/// NEUTRAL (25.8 s vs 28.2 s on the 1661-chunk verify — the 20% smaller
/// container buys back the decode), and the pack wall stays background /
/// watermark-throttled by design (8.4 s vs 1.0 s on the bench scale, per-
/// stream parallel). CSAVES_COLD_CODEC=zstd opts back out; the per-record
/// codec stamp (0xFE vs dict_id) makes both containers readable either way.
fn cold_codec_lzma2() -> bool {
    static LZ: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if cfg!(test) && COLD_CODEC_TEST.0.load(Ordering::Relaxed) {
        return COLD_CODEC_TEST.1.load(Ordering::Relaxed) == 1;
    }
    *LZ.get_or_init(|| match std::env::var("CSAVES_COLD_CODEC").as_deref() {
        Ok("zstd") => false,
        _ => true, // default LZMA2 ("lzma2" explicit or unset)
    })
}

/// Raw LZMA2 stream (no xz container — the slab record already carries
/// framing + CRC). Returns None on any error so the caller falls back to
/// the zstd path with the correct per-record codec stamp (never silently
/// mislabel a stream).
fn lzma2_compress(data: &[u8]) -> Option<(u8, Vec<u8>)> {
    let stamp = if cold_lzma_tuned() { SLAB_CODEC_LZMA2_TUNE } else { SLAB_CODEC_LZMA2 };
    lzma2_compress_as(data, stamp)
}

/// Same encoder, explicit wire stamp (the row-format family must match the
/// stamp: hashless canon rows ride 0xFA, hashed rows ride 0xFC/0xFE).
fn lzma2_compress_as(data: &[u8], stamp: u8) -> Option<(u8, Vec<u8>)> {
    // v0.9.43: 6 | EXTREME — measured -2.70% on the real member stream for
    // 1.66x encode wall on the (parallel, background) pack path; the decode
    // side is untouched (see LZMA2_COLD_PRESET docs).
    // v0.9.90: + explicit lc=4 lp=0 pb=0 under the 0xFC stamp (-1.20% on the
    // same stream, identical encode wall); CSAVES_LZMA_TUNE=0 keeps the
    // legacy 0xFE config. The stamp follows the ACTUAL config minted.
    // v0.9.135: + lc=0 lp=0 pb=0 under the 0xFB stamp — the batch-record
    // tune ladder re-priced on the 0.9.134 wire (alt_tune_probe): the whole
    // ladder win is the literal-context width (lc0 == lc4 output delta),
    // encode wall identical, decode window identical. Varint-dense column
    // streams are pointer-dense and binary-shaped; lc0 widens the literal
    // coder's context reach.
    // v0.9.128 LATENT-CORRUPTION FIX: process_vec runs ONE pass over the
    // output Vec's SPARE CAPACITY — a stream whose compressed size exceeds
    // the initial capacity (len/3 + 64) came back Ok with the input only
    // PARTIALLY consumed: the wire carried a valid chunk header declaring
    // the full unpacked size over a truncated payload (the decoder hit the
    // zero end-marker early and returned short — the 0x0D batch record
    // class, which compresses only ~1.76:1, was the first caller to cross
    // the line; every slab stream so far compressed 3:1+ and always fit).
    // The encode now loops until total_in() covers the whole input (each
    // iteration reserves fresh output capacity), refuses on no-progress,
    // and Finish runs under the same room guarantee. This hardens every
    // lzma2_compress* caller (slabs AND batches) against low-ratio inputs.
    let mut opts = liblzma::stream::LzmaOptions::new_preset(cold_lzma_preset() | cold_lzma_extreme())
        .ok()?;
    if stamp == SLAB_CODEC_LZMA2_TUNE || stamp == SLAB_CODEC_LZMA2_NH || stamp == SLAB_CODEC_LZMA2_GNH
        || stamp == SLAB_CODEC_LZMA2_HYB
    {
        opts.literal_context_bits(LZMA2_COLD_LC)
            .literal_position_bits(LZMA2_COLD_LP)
            .position_bits(LZMA2_COLD_PB);
    } else if stamp == SLAB_CODEC_LZMA2_LC0 {
        opts.literal_context_bits(0).literal_position_bits(0).position_bits(0);
    } else if stamp != SLAB_CODEC_LZMA2 {
        return None; // unknown raw stamp — never mint garbage
    }
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut stream = liblzma::stream::Stream::new_raw_encoder(&f).ok()?;
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    let mut consumed = 0usize;
    while consumed < data.len() {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let before = stream.total_in() as usize;
        stream
            .process_vec(&data[consumed..], &mut out, liblzma::stream::Action::Run)
            .ok()?;
        let now = stream.total_in() as usize;
        if now == before {
            return None; // no progress even with fresh room — never mint garbage
        }
        consumed = now;
    }
    // Finish MUST loop to StreamEnd: one call may flush only part of the
    // encoder's internal buffer and return Ok with more output pending.
    loop {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let st = stream
            .process_vec(&[], &mut out, liblzma::stream::Action::Finish)
            .ok()?;
        if matches!(st, liblzma::stream::Status::StreamEnd) {
            break;
        }
    }
    Some((stamp, out))
}

/// Multithreaded LZMA2 (blocked .xz container). The filter chain matches
/// the raw encoder exactly (preset 6|EXTREME lzma2 filter), so the ratio
/// differs only by the block boundaries: `block_size` is scaled to give
/// every worker at least one block without cutting the 8 MiB preset dict
/// more than necessary. Decode is the auto-detecting .xz stream decoder.
/// Returns (codec stamp, bytes) — the stamp follows the ACTUAL wire form:
/// small streams take the raw encoder (0xFE legacy / 0xFC tuned), big ones
/// the blocked .xz
/// container (0xFD). The caller must never stamp independently: a raw
/// stream carrying the MT stamp would land in the .xz decoder and corrupt.
fn lzma2_compress_maybe_mt(data: &[u8], threads: u32) -> Option<(u8, Vec<u8>)> {
    let st_raw = if cold_lzma_tuned() { SLAB_CODEC_LZMA2_TUNE } else { SLAB_CODEC_LZMA2 };
    lzma2_compress_maybe_mt_as(data, threads, st_raw, SLAB_CODEC_LZMA2_MT)
}

/// v0.9.120: the ST cross-over. The MT container's block boundaries reset
/// the LZMA2 context — measured on the real Tectonic overworld g26 frame
/// (10.26 MB, 4,994 lex-clustered narrow members): the single-context raw
/// frame encodes to 118.3 KB while the shipped MT frame took 166.9 KB on a
/// 2-core box (+41% — every block restarts the literal/probability state
/// and rips the cross-member matches the lex walk earned). The block-count
/// curve prices the loss: 2 blocks +5.1%, 4 +9.9%, 8 +13.0%, 16 +17.8%.
/// Streams at or below MT_ST_CROSS go ST raw (full window, one context):
/// at ~3.5 s/10 MB encode on the (background, pack-thread) path the wall
/// cost is noise against the bytes saved; bigger streams keep MT with a
/// 4 MB block floor so a 100 MB stream cannot degrade below the curve's
/// flat region.
const MT_ST_CROSS: usize = 16 * 1024 * 1024;
const MT_BLOCK_MIN: u64 = 4 * 1024 * 1024;

/// Stamp-aware variant: `st_raw` rides small/raw streams, `st_mt` the
/// blocked .xz container. Caller pairs the stamp with the ROW FORMAT it
/// built (hashless canon rows -> (0xFA, 0xF9); hashed rows -> (0xFC, 0xFD)).
fn lzma2_compress_maybe_mt_as(data: &[u8], threads: u32, st_raw: u8, st_mt: u8) -> Option<(u8, Vec<u8>)> {
    if threads < 2 || data.len() <= MT_ST_CROSS {
        return lzma2_compress_as(data, st_raw);
    }
    // v0.9.90: the MT .xz container is self-describing, so the tuned filter
    // rides the same builder with no stamp change (old readers decode any
    // lc/lp/pb the container declares).
    let mut opts = liblzma::stream::LzmaOptions::new_preset(cold_lzma_preset() | cold_lzma_extreme())
        .ok()?;
    if st_mt == SLAB_CODEC_LZMA2_MT_NH
        || st_mt == SLAB_CODEC_LZMA2_MT
        || st_mt == SLAB_CODEC_LZMA2_GMT_NH
        || st_mt == SLAB_CODEC_LZMA2_MT_HYB
    {
        if cold_lzma_tuned() {
            opts.literal_context_bits(LZMA2_COLD_LC)
                .literal_position_bits(LZMA2_COLD_LP)
                .position_bits(LZMA2_COLD_PB);
        }
    } else {
        return None;
    }
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut b = liblzma::stream::MtStreamBuilder::new();
    b.threads(threads);
    b.filters(f);
    // at least one block per worker, never below the 4 MB floor (v0.9.120),
    // never above the stream itself
    // v0.9.120: the block floor rises to 4 MB (was 1 MB) — the block-count
    // curve above prices a 1 MB block at +17.8% over the single context;
    // 4 MB blocks keep even heavily-threaded runs near the flat region.
    let per = (data.len() as u64 / threads as u64).clamp(MT_BLOCK_MIN, 64 * 1024 * 1024);
    b.block_size(per);
    let mut stream = b.encoder().ok()?;
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    // v0.9.128: the SAME completion contract as lzma2_compress_as — Run must
    // be re-called until the input is fully consumed (a pass stops at the
    // output's spare capacity) and Finish must loop to StreamEnd (one call
    // may flush only part of the encoder's internal buffer).
    let mut consumed = 0usize;
    while consumed < data.len() {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let before = stream.total_in() as usize;
        stream
            .process_vec(&data[consumed..], &mut out, liblzma::stream::Action::Run)
            .ok()?;
        let now = stream.total_in() as usize;
        if now == before {
            return None;
        }
        consumed = now;
    }
    loop {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let st = stream
            .process_vec(&[], &mut out, liblzma::stream::Action::Finish)
            .ok()?;
        if matches!(st, liblzma::stream::Status::StreamEnd) {
            break;
        }
    }
    Some((st_mt, out))
}

/// Decode an .xz-container MT LZMA2 slab stream (auto-detecting decoder —
/// the container is self-describing, no pinned window needed).
fn lzma2_mt_decompress(data: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let mut stream = liblzma::stream::Stream::new_stream_decoder(u64::MAX, 0).ok()?;
    let mut out = Vec::with_capacity(raw_len);
    stream.process_vec(data, &mut out, liblzma::stream::Action::Run).ok()?;
    stream.process_vec(&[], &mut out, liblzma::stream::Action::Finish).ok()?;
    Some(out)
}

/// Decode a raw LZMA2 slab stream. The decoder window is pinned to
/// LZMA2_COLD_PRESET's dict on both ends (the raw format does not carry the
/// dict size — see the const docs).
fn lzma2_decompress(data: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let opts = liblzma::stream::LzmaOptions::new_preset(LZMA2_COLD_PRESET).ok()?;
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut stream = liblzma::stream::Stream::new_raw_decoder(&f).ok()?;
    let mut out = Vec::with_capacity(raw_len);
    stream.process_vec(data, &mut out, liblzma::stream::Action::Run).ok()?;
    Some(out)
}

/// Decode a 0xFC raw LZMA2 slab stream: same preset-6 dict window as the
/// legacy 0xFE branch, but the literal coder must mirror the tuned encoder
/// exactly (lc=4 lp=0 pb=0 are wire-format parts; see SLAB_CODEC_LZMA2_TUNE).
/// EXTREME stays encoder-only (search depth never reaches the wire).
fn lzma2_decompress_tuned(data: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let mut opts = liblzma::stream::LzmaOptions::new_preset(LZMA2_COLD_PRESET).ok()?;
    opts.literal_context_bits(LZMA2_COLD_LC)
        .literal_position_bits(LZMA2_COLD_LP)
        .position_bits(LZMA2_COLD_PB);
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut stream = liblzma::stream::Stream::new_raw_decoder(&f).ok()?;
    let mut out = Vec::with_capacity(raw_len);
    stream.process_vec(data, &mut out, liblzma::stream::Action::Run).ok()?;
    Some(out)
}

/// Decode a 0xFB raw LZMA2 stream (kind-0x0E batch records): the lc0/lp0/pb0
/// literal coder, same preset-6 dict window as the shipped decode. lc is a
/// wire-format part of raw LZMA2 — the decoder MUST mirror the encoder's
/// literal coder or the stream misdecodes from the first literal.
fn lzma2_decompress_lc0(data: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let mut opts = liblzma::stream::LzmaOptions::new_preset(LZMA2_COLD_PRESET).ok()?;
    opts.literal_context_bits(0).literal_position_bits(0).position_bits(0);
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut stream = liblzma::stream::Stream::new_raw_decoder(&f).ok()?;
    let mut out = Vec::with_capacity(raw_len);
    stream.process_vec(data, &mut out, liblzma::stream::Action::Run).ok()?;
    Some(out)
}

fn bulk_compress(data: &[u8], level: i32) -> (u8, Vec<u8>) {
    HOT_COMP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let hit = matches!(slot.as_ref(), Some((lv, _)) if *lv == level);
        if hit {
            let (_, comp) = slot.as_mut().unwrap();
            match comp.compress(data) {
                Ok(out) => (0, out),
                Err(_) => (0, data.to_vec()),
            }
        } else {
            match zstd::bulk::Compressor::new(level) {
                Ok(mut comp) => {
                    let r = comp.compress(data);
                    *slot = Some((level, comp));
                    match r {
                        Ok(out) => (0, out),
                        Err(_) => (0, data.to_vec()),
                    }
                }
                Err(_) => (0, data.to_vec()),
            }
        }
    })
}

/// One-shot multi-threaded zstd (pack pass): nbWorkers = workers inside ONE
/// standard zstd frame. The frame bytes differ from the single-threaded
/// encoder (job boundaries + per-job overlap) but are deterministic per
/// (input, level, worker count) and decode with the stock single-threaded
/// decoder — dedup hashes are content-based (uncompressed) and every
/// downstream gate is semantic, so the wire stays fully compatible. The
/// pack wall is the LONGEST single-stream compression (one 12 MB GLOB
/// variant = 4-5 s of serial zstd-19 that no per-stream pool can touch);
/// intra-frame workers divide exactly that pole. Returns None on any
/// error so the caller falls back to the single-threaded bulk path (raw
/// store on its failure — same safety ladder as bulk_compress).
fn mt_compress(data: &[u8], level: i32, workers: u32) -> Option<Vec<u8>> {
    let mut sink = Vec::with_capacity(data.len() / 3 + 1024);
    let mut enc = zstd::stream::Encoder::new(&mut sink, level).ok()?;
    enc.multithread(workers).ok()?;
    // pledged size lets zstd size the job grid up front (deterministic
    // output, no resync passes); a fresh Encoder per call is fine here —
    // the MT path only fires on multi-megabyte streams where the frame
    // itself costs seconds and the pool setup is noise.
    enc.set_pledged_src_size(Some(data.len() as u64)).ok()?;
    std::io::Write::write_all(&mut enc, data).ok()?;
    enc.finish().ok()?;
    Some(sink)
}

// ------------------------------------------------------------- config -----

#[derive(Clone, Debug)]
pub struct Cfg {
    /// zstd level on the write path (hot tier).
    pub hot_level: i32,
    /// zstd level for background recompression (cold tier).
    pub cold_level: i32,
    /// zstd level for recipe-batch flushes (write-path critical section;
    /// measured on the JJ corpus: z19 compression of the 64-192 KiB batch
    /// stream ate ~49% of fresh-import wall time in sync flush pauses,
    /// while z6 costs only a few % more container bytes — the pack pass
    /// re-tiers the underlying section/BE bytes anyway).
    pub recipe_level: i32,
    /// v0.9.44 pristine-chunk elision (OPT-IN, region stores only): the
    /// FIRST-EVER write of a key becomes a regeneration CONTRACT instead of
    /// stored content — recipe mode 7 carries ONLY the payload hash (zero
    /// blobs, 17 B on disk) and read_chunk returns None, which the shim's
    /// vanilla fallback turns into ReadResult::NO_DATA → Paper regenerates
    /// the chunk from the seed (the exact semantics of a missing chunk).
    /// Safety: any later write of DIFFERENT content flows through the
    /// normal pipeline and supersedes the contract (flip-on-mismatch);
    /// an identical-content re-save hits the pristine fast path (O(1)).
    /// Residual risk (documented, accepted by the operator who opts in):
    /// mutations between chunk generation and its first-ever durable save
    /// are captured IN the contract hash and get reverted on regeneration —
    /// the same semantics the Bedrock Editor chunk-reset / community
    /// chunk-regen flows accept. CSAVES_PRISTINE=1 opts in.
    pub pristine: bool,
    /// v0.9.45 pristine IMPORT contracts (requires `pristine` too): the
    /// import/strip write path (`write_chunk_import` — the background Anvil
    /// drain that ingests huge pregenerated worlds) may also form
    /// regeneration contracts. This is the huge-world lever: a pure-worldgen
    /// 262k-chunk ingest collapses to ~17 B of contract per chunk instead of
    /// ~x0.45-anvil slabs. Strictly opt-in because imported content is NOT
    /// provably seed-reproducible (generator version drift, pre-import
    /// edits): the operator ASSERTS "this world is pure worldgen under the
    /// seed it will be restored with". On restore, any re-save that hashes
    /// differently (fresh light after relight, serializer drift, generator
    /// version drift) flips that chunk to normal storage — SAFE, the
    /// regenerated content is stored — so erosion is bounded to the chunks
    /// the server actually loads; the untouched pristine mass stays
    /// contracted. CSAVES_PRISTINE=import|2, or CSAVES_PRISTINE_IMPORT=1
    /// alongside pristine=1.
    pub pristine_import: bool,
    /// v0.9.46: strip-canonical contract legends (requires `pristine`).
    /// When on (default), mode-7 contracts carry a second hash — the
    /// order-free structural digest of the payload minus derived light and
    /// root timers (chunknbt::canonical_contract_hash, 33 B contracts) —
    /// and the write path keeps the contract when a byte-different
    /// re-save matches it (Paper relight, InhabitedTime/lastUpdate churn,
    /// compound-key-order drift). CSAVES_PRISTINE_CANON=0 restores the
    /// raw-only 0.9.44/0.9.45 flip semantics (17 B contracts); contracts
    /// formed before this version behave identically either way.
    pub pristine_canon: bool,
    /// v0.9.47 shim-evidence gating (requires `pristine`): a LIVE-path
    /// contract (strip=false) additionally requires the shim's per-write
    /// freshness evidence — the chunk tag itself certifies
    /// "Status=minecraft:full && InhabitedTime==0", i.e. fully generated
    /// and never player-inhabited at the moment of its FIRST durable save.
    /// This closes the documented 0.9.44 residual risk: a player edit (or
    /// any pre-first-save mutation that leaves tick evidence) that landed
    /// between worldgen and the first autosave used to be hashed INTO the
    /// contract and silently reverted on regeneration. With the gate, such
    /// a first write stores normally (the edit survives); the pure-pregen
    /// mass — autosaved untouched chunks — still contracts, so the
    /// huge-world win is unchanged (the CI pure-pregen gate pins it).
    /// Direct-API callers without an evidence channel (`write_chunk`)
    /// assert freshness — the gate is enforced at the JNI boundary where
    /// Paper's tag is in hand (n_write_chunk -> write_chunk_fresh).
    /// The import/strip path is unaffected: pregen worlds carry no runtime
    /// tag evidence, contracts there stay operator-asserted
    /// (cfg.pristine_import). CSAVES_PRISTINE_FRESH=0 restores the 0.9.44-
    /// 0.9.46 unconditional first-write semantics.
    pub pristine_fresh: bool,
    /// v0.9.52 REGION-granular pristine asserts (requires `pristine` +
    /// `pristine_import`). The per-chunk contract legend is information-
    /// theoretically floored at ~33 B/chunk (two random 128-bit hashes a
    /// chunk — hashes do not compress). The only way below is to drop the
    /// per-chunk legend: the import of a region file records ONE region
    /// assert — "every slot set in this 1024-bit presence bitmap is
    /// seed-reproducible" (136 B per region, ~0.13 B/chunk — ~260x harsher
    /// than the legend tier). Trade-off, accepted by the operator who opts
    /// in: with no per-chunk raw/canonical legend an identical re-save
    /// CANNOT be verified O(1), so ANY write of an asserted key (identical
    /// re-save included) supersedes the assert for that key and stores
    /// honestly — the erosion semantics of the 0.9.45 import-assert tier
    /// at region grain: bounded to the chunks the server actually re-saves,
    /// data never lost, the untouched mass stays a 136-byte record.
    /// CSAVES_PRISTINE_REGION=1 opts in.
    pub pristine_region: bool,
    /// v0.9.133 AUTO-REGEN serve fallback (OPT-IN, default OFF). When a
    /// read hits a key that is totally ABSENT (no contract, no stored
    /// chunk — the semantics of a missing region file) and this flag is
    /// set, the store asks its registered regeneration source for the
    /// chunk, STORES the result through the normal import pipeline and
    /// serves it — the miss self-heals and never repeats. With the flag
    /// off (the default) a miss is a miss, byte-for-byte today's contract;
    /// with the flag on but NO source registered the behavior is identical
    /// to off. The source is pluggable (set_autoregen_source): the probe
    /// harness wires the wgen generator, a future bridge can wire
    /// c-chunkky's native vanilla-exact generator. The registered function
    /// must not touch the store (no reads/writes inside — it runs while no
    /// store lock is held, but re-entrancy is not supported). Note this is
    /// a DIFFERENT lever from the v0.9.44 pristine contracts (which defer
    /// regeneration to Paper's worldgen and store nothing): autoregen
    /// stores the regenerated chunk on first touch. CSAVES_AUTOREGEN=1.
    pub autoregen: bool,
    /// Min segment size before compaction considers it.
    pub compact_min: u64,
    /// v0.9.114: physically-dead bytes that make a segment UNDER compact_min
    /// a compaction candidate anyway (the last-segment blind spot: a drained
    /// store's tail segment can be 95% dead at 42 KiB and never reclaim).
    pub compact_dead_min: u64,
    /// Slab member cap for whole-mode stores (entity/POI payloads).
    /// Real JJThunder entity chunks average ~40 KiB, so the cap must admit
    /// whole entity chunks as slab members: batched 4 MiB slabs reach the
    /// concatenated z19 floor (x24 vs per-blob x9).
    pub slab_max_member_whole: u32,
    /// Dead-byte ratio that triggers compaction.
    pub compact_ratio: f64,
    /// Hot-tier bytes accumulated since the last pack before an auto-pack
    /// is requested (keeps fresh data slab-packed + cold-tiered without
    /// relying on dead bytes appearing).
    pub auto_pack_bytes: u64,
    /// Shared dictionary size cap.
    pub dict_max: usize,
    /// Samples collected before (re)training the dictionary.
    pub dict_train: usize,
    /// Tails with compressed size >= this become dedup blobs.
    pub tail_blob_min: usize,
    /// Blobs with raw size <= this become slab members at compaction.
    pub slab_max_member: u32,
    /// Target decompressed size of one slab record. Bigger frames = longer
    /// zstd windows; 4 MiB section slabs roughly halve window-boundary losses
    /// vs 2 MiB at unchanged cache budget (8 hot slabs in 32 MiB).
    pub slab_max_raw: usize,
    /// Target decompressed size of one whole-mode (entity/POI) slab record.
    /// Bigger frames = longer zstd windows = closer to the concatenated
    /// floor for highly repetitive entity corpora.
    pub slab_max_raw_whole: usize,
    /// Decompressed-slab read cache budget (bytes).
    pub slab_cache: u64,
    /// GLOB→canonical section conversion cache budget (bytes). Conversions
    /// are pure functions of immutable content-addressed member bytes, so
    /// each member decodes once per process instead of once per read.
    pub canon_cache: u64,
    /// decompressed tail/small-blob cache cap (v0.9.77; 0 = off)
    pub tail_cache: u64,
    /// Writer segment roll threshold. 64 MiB in production; tests shrink it
    /// to force rolls while the append buffer is guaranteed non-empty (the
    /// exact window of the roll-hole corruption this once caused).
    pub seg_roll: u64,
    /// Pack-pass zstd-MT admission threshold (bytes). Variant streams at
    /// least this big compress with nbWorkers inside ONE zstd frame; the
    /// pack wall is the longest single-stream compression, so this divides
    /// the pole no per-stream pool can touch. 0 disables.
    pub pack_mt_min: usize,
    /// Explicit worker count for pack-MT frames. 0 = auto: the cores
    /// concentrate on the k = cores/2 longest big streams (cores/k workers
    /// each, total budget == cores). < 2 keeps the single-threaded bulk
    /// path.
    pub pack_mt_workers: usize,
    /// v0.9.106: content-similarity member walk for the SECTION slab pool —
    /// members sort lexicographically by body inside each slab group before
    /// the variant streams build. Canonical members lead with palette+form
    /// bytes and glob members share the registry frame, so lex clusters
    /// same-palette / same-shape members adjacently and LZMA2 matches their
    /// long identical prefixes (Tectonic strata corpus: csec3 -6.5%
    /// standalone; JJ glob_g7 -16.6%, glob_g6 -2.9%; NN chains price a
    /// further ~-3% ceiling but are O(n^2) — parked). Tails keep arrival
    /// order (lex priced +0.26% there). 0/CSAVES_SLAB_LEX=0 opts out.
    pub slab_lex: bool,
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg {
            // hot tier = write path. Level 3 measured 2.1x faster than 12 on
            // the real JJThunder corpus (import 34.8 vs 16.8 MB/s, write
            // p99.9 10ms vs 30ms) with IDENTICAL steady-state size — the
            // background pack pass recompresses everything at the cold tier
            // anyway, so the hot level only bounds transient disk usage.
            // v0.9.24: the same argument pushes all the way into the zstd
            // fast levels (-3 = 3x faster-than-1): back-to-back corpus runs
            // measured import 96.5 (L3) -> 109.1 MB/s (L-3), ensure stage
            // 79.2 -> 50.1 us/chunk (-37%), p50 75.6 -> 65.8 us — and the
            // DRAINED container is byte-identical (x3.36/x7.51, verify
            // 946/946), because the pack pass decompresses hot slabs and
            // re-compresses at cold_level from the same content. Fast -5/-7
            // bottom the ensure stage out at the same ~50 us (zstd is no
            // longer the term) without further import gains, so -3 keeps the
            // best speed at the smallest transient size of the winners.
            hot_level: -3,
            // v0.9.27 sweep on the JJ corpus (MT off, warmup-first): cold 19
            // pack 8.39 s comp 7.62 s container 1.66 MiB (x7.51) / cold 15
            // 2.53 s comp 1.77 s 1.86 MiB (x6.70) / cold 12 1.23 s comp
            // 0.52 s 1.88 MiB (x6.62). z12 = 6.8x pack at +13% container on
            // the noisiest corpus; the size gates did not move (survival
            // x4.01 identical, bench_size compact x0.08 identical, jj
            // x3.36 at +0.6%). Pack is the background drain rate competing
            // with tick threads for cores — 6.8x less maintenance CPU is
            // the point. CSAVES_COLD_LEVEL=19 for the size-obsessed.
            // v0.9.29 re-sweep AFTER the palette memo cut the build phase
            // 4x (build no longer hides comp): cold 12 pack 0.79 s comp
            // 538 ms container 1.88 MiB (x6.61) / cold 8 0.56 s comp
            // 297 ms 1.89 MiB (x6.59) / cold 6 0.45 s comp 213 ms 1.94 MiB
            // (x6.42) / cold 4 0.29 s comp 60 ms 2.15 MiB (x5.81). z6 =
            // -43% pack for +3% container with every size gate byte-flat
            // (bench_size compact x0.10 unchanged, jj TOTAL unchanged,
            // verify 946/946); below z6 the wall is the BUILD phase again
            // (z4: comp 60 ms vs build 158 ms), so the extra -16% pack at
            // v0.9.33 dropped cold to z4 (pack 0.30 s vs 0.44 s, -32%) on
            // the strength of the local compact gate (x0.10 -> x0.11 vs
            // 0.15). CI verdict: the JJThunder corpora disagree — z4 pushed
            // survival 3.13x -> 2.50x (floor 3.0) and jj 2.86x -> 2.59x
            // (floor 2.6). z5 interpolates below the survival floor too;
            // z6 is the fastest level that clears both gates with real
            // margin. The local dim corpus is GLOB-flat and hides this —
            // survival/jj section data is where cold level actually bites.
            cold_level: 6,
            recipe_level: 6,
            pristine: false,
            pristine_import: false,
            pristine_canon: true,
            // v0.9.47: shim-evidence gate ON by default — it only sharpens
            // when contracts may form; with the evidence channel absent
            // (direct-API callers) freshness is asserted by the caller.
            pristine_fresh: true,
            pristine_region: false,
            autoregen: false,
            compact_min: 64 * 1024,
            compact_dead_min: 8 * 1024,
            compact_ratio: 0.25,
            auto_pack_bytes: 4 * 1024 * 1024,
            slab_max_member_whole: 1024 * 1024,
            dict_max: 112 * 1024,
            dict_train: 200,
            tail_blob_min: 512,
            slab_max_member: 64 * 1024,
            slab_max_raw: 16 * 1024 * 1024,
            slab_max_raw_whole: 4 * 1024 * 1024,
            slab_cache: 32 * 1024 * 1024,
            canon_cache: 16 * 1024 * 1024,
            tail_cache: 16 * 1024 * 1024,
            seg_roll: 64 * 1024 * 1024,
            pack_mt_min: 1024 * 1024,
            pack_mt_workers: 0,
            slab_lex: true,
        }
    }
}

fn env_parse<T: std::str::FromStr>(key: &str, dflt: T) -> T {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(dflt)
}

/// Exclusive flock guarding one store directory against a second live
/// opener in ANOTHER process (concurrent scan+truncate from a second
/// process destroys the container). Re-entrant within this process via a
/// global registry: reopening the same dir shares the held flock.
fn take_flock(dir: &Path) -> std::io::Result<Option<File>> {
    use std::collections::HashSet;
    use std::os::unix::io::AsRawFd;
    use std::sync::{Arc, Mutex, OnceLock};
    static REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    static HELD: OnceLock<Mutex<Vec<Arc<File>>>> = OnceLock::new();
    let key = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut reg = REGISTRY
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !reg.insert(key.clone()) {
        // already locked by this process
        return Ok(None);
    }
    let path = key.join("lock");
    let f = OpenOptions::new().create(true).write(true).truncate(false).open(path)?;
    const LOCK_EX: i32 = 2;
    let rc = unsafe { libc_flock(f.as_raw_fd(), LOCK_EX) };
    if rc != 0 {
        reg.remove(&key);
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "c-saves: store already opened by another process",
            ));
        }
        return Err(err);
    }
    // keep the fd alive for the process lifetime (flock holds until exit)
    HELD
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(Arc::new(f));
    Ok(None)
}

extern "C" {
    #[link_name = "flock"]
    fn libc_flock(fd: i32, op: i32) -> i32;
}

impl Cfg {
    pub fn from_env() -> Cfg {
        Cfg {
            hot_level: env_parse("CSAVES_HOT_LEVEL", -3),
            cold_level: env_parse("CSAVES_COLD_LEVEL", 6),
            recipe_level: env_parse("CSAVES_RECIPE_LEVEL", 6),
            compact_min: env_parse("CSAVES_COMPACT_MIN_BYTES", 64 * 1024),
            compact_dead_min: env_parse("CSAVES_COMPACT_DEAD_MIN_BYTES", 8 * 1024),
            compact_ratio: env_parse("CSAVES_COMPACT_DEAD_RATIO", 0.25),
            auto_pack_bytes: env_parse("CSAVES_AUTO_PACK_BYTES", 4 * 1024 * 1024),
            slab_max_member_whole: env_parse("CSAVES_SLAB_MAX_MEMBER_WHOLE", 1024 * 1024),
            dict_max: env_parse("CSAVES_DICT_MAX_BYTES", 112 * 1024),
            dict_train: env_parse("CSAVES_DICT_TRAIN_BLOBS", 200),
            tail_blob_min: env_parse("CSAVES_TAIL_BLOB_MIN", 512),
            slab_max_member: env_parse("CSAVES_SLAB_MAX_MEMBER", 64 * 1024),
            slab_max_raw: env_parse("CSAVES_SLAB_MAX_RAW", 16 * 1024 * 1024),
            slab_max_raw_whole: env_parse("CSAVES_SLAB_MAX_RAW_WHOLE", 4 * 1024 * 1024),
            slab_cache: env_parse("CSAVES_SLAB_CACHE", 32 * 1024 * 1024),
            canon_cache: env_parse("CSAVES_CANON_CACHE", 16 * 1024 * 1024),
            tail_cache: env_parse("CSAVES_TAIL_CACHE", 16 * 1024 * 1024),
            seg_roll: env_parse("CSAVES_SEG_ROLL", 64 * 1024 * 1024),
            pack_mt_min: env_parse("CSAVES_PACK_MT_MIN", 1024 * 1024),
            pack_mt_workers: env_parse("CSAVES_PACK_MT_WORKERS", 0),
            slab_lex: std::env::var("CSAVES_SLAB_LEX")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true),
            pristine: std::env::var("CSAVES_PRISTINE")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(false),
            pristine_import: std::env::var("CSAVES_PRISTINE")
                .map(|v| v == "import" || v == "2")
                .unwrap_or(false)
                || std::env::var("CSAVES_PRISTINE_IMPORT")
                    .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                    .unwrap_or(false),
            pristine_canon: std::env::var("CSAVES_PRISTINE_CANON")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true),
            pristine_fresh: std::env::var("CSAVES_PRISTINE_FRESH")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true),
            pristine_region: std::env::var("CSAVES_PRISTINE_REGION")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(false),
            autoregen: std::env::var("CSAVES_AUTOREGEN")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(false),
        }
    }
}

// ------------------------------------------------------------- varint -----

/// Wall-clock ms since the Unix epoch (the live-traffic stamp's timebase).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn put_u64(v: &mut Vec<u8>, mut x: u64) {
    loop {
        let b = (x & 0x7f) as u8;
        x >>= 7;
        if x == 0 {
            v.push(b);
            break;
        }
        v.push(b | 0x80);
    }
}

fn get_u64(b: &[u8], p: &mut usize) -> Option<u64> {
    let mut x = 0u64;
    let mut shift = 0;
    loop {
        let byte = *b.get(*p)?;
        *p += 1;
        x |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(x);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn zigzag(x: i64) -> u64 {
    ((x << 1) ^ (x >> 63)) as u64
}

fn unzigzag(x: u64) -> i64 {
    ((x >> 1) as i64) ^ -((x & 1) as i64)
}

// -------------------------------------------------------------- blobs -----

#[derive(Clone, Copy, Debug)]
struct BlobLoc {
    seg: u32,
    off: u64,
    comp_len: u32,
    raw_len: u32,
    dict_id: u8,
    refs: u32,
    id: u32, // NO_ID for legacy kind-1 records
    // slab membership (kind-5 records): the blob lives inside a packed slab
    slab: bool,
    /// true when the record was written at the cold tier (background pack);
    /// hot-tier records are pack candidates (recompress + slab).
    cold: bool,
    share: u32,        // exact on-disk byte share incl. framing
    slab_off: u32,     // own offset within the decompressed slab
    slab_raw: u32,     // total decompressed slab size
    slab_comp: u32,    // compressed slab size
}

impl BlobLoc {
    fn header_len(&self) -> u64 {
        if self.id == NO_ID { 26 } else { 30 }
    }
    /// Exact on-disk bytes attributable to this blob, framing included.
    fn body_len(&self) -> u64 {
        if self.slab {
            self.share as u64
        } else {
            8 + self.header_len() + self.comp_len as u64
        }
    }
}

struct Seg {
    /// v0.9.132 bounded-fd lifecycle: the stored read handle is a CACHE, not
    /// a requirement. Every segment ever rolled used to hold its rfile open
    /// forever (2 fds/segment with the writer handle) — a huge-world import
    /// at the shipped 64 MiB roll rate broke the 1024-fd default mid-import
    /// ("Too many open files" on the batcher commit, observed at 1,536
    /// rolled segments). The mmap alone covers all sealed reads (file-backed
    /// clean pages persist after the fd closes); the fd reopens transiently
    /// for the rare unsealed pread on a closed segment. Steady state: the
    /// writer segment's handles + transient opens, regardless of roll count.
    path: PathBuf,
    file: std::sync::RwLock<Option<File>>,
    /// Lazily-mapped read view for SEALED segments. OnceLock: lock-free after
    /// the first successful map (one Mutex acquire per blob read was measured
    /// as real contention under Moonrise's parallel IO workers).
    mmap: std::sync::OnceLock<Option<Arc<Mmap>>>,
    total: AtomicU64,
    live: AtomicU64,
    /// v0.9.103: the batch-commit VIRTUAL credit (kind-9/0x0B records credit
    /// live with the per-entry logical bytes Σ(8+rl) minus the record's
    /// physical size — per-entry supersedes retire exactly that amount).
    /// Fat inline-tail bodies make the credit EXCEED the segment's physical
    /// total, the dead-ratio went NEGATIVE and dead-ratio compaction never
    /// fired again: a Tectonic-shaped 9216-chunk import retained ~964 KB of
    /// dead per-blob section records for the whole container life (the
    /// huge-world import path's weight bug). The credit is tracked here and
    /// added to the denominator of the dead-ratio — logical dead bytes then
    /// compare against the logical total and compaction fires exactly when
    /// the physically-dead share crosses the threshold.
    virt_extra: AtomicU64,
    /// Set when a full-rewrite pack had to skip unreadable victims: the
    /// segment is then NEVER removed (removal would turn those victims into
    /// permanent dangling references — the 23,380-chunk bigworld loss class).
    /// Compaction stops considering poisoned segments.
    pack_broken: AtomicBool,
}

impl Seg {
    /// Map the segment once (transient fd — the map itself holds the data
    /// alive) and drop the stored handle on success. Failure caches None and
    /// the pread fallback takes over, byte-for-byte today's contract.
    fn ensure_mmap(&self) {
        let mapped = self.mmap.get_or_init(|| {
            let Ok(f) = OpenOptions::new().read(true).open(&self.path) else {
                return None;
            };
            unsafe { Mmap::map(&f) }.ok().map(Arc::new)
        });
        if mapped.is_some() {
            if let Ok(mut g) = self.file.write() {
                *g = None;
            }
        }
    }

    fn read_at(&self, off: u64, len: usize, sealed: bool) -> Option<Vec<u8>> {
        if sealed {
            self.ensure_mmap();
            if let Some(mm) = self.mmap.get().and_then(|m| m.as_ref()) {
                if let Some(s) = mm.get(off as usize..off as usize + len) {
                    return Some(s.to_vec());
                }
                // v0.9.132 HOTFIX: beyond the mapped length the seg GREW
                // after the map was taken (a formerly-writer segment mapped
                // while still appending). Fall through to the pread arm —
                // the early `?` exit served None ("unreadable") for records
                // the file actually holds (bench_size/serve-bench caught
                // it as missing chunks after the pack).
            }
        }
        // pread: positional read on a shared fd -- seek()+read() here would
        // race with concurrent IO threads moving the shared file offset and
        // return garbage (observed as infinite spawn-load retries).
        let mut buf = vec![0u8; len];
        use std::os::unix::fs::FileExt;
        {
            let g = self.file.read().unwrap();
            if let Some(f) = g.as_ref() {
                f.read_exact_at(&mut buf, off).ok()?;
                return Some(buf);
            }
        }
        // fd closed (bounded-fd lifecycle): transient open, pread, drop —
        // no caching, so the fd count stays bounded no matter how many
        // segments roll.
        let mut f = OpenOptions::new().read(true).open(&self.path).ok()?;
        f.read_exact_at(&mut buf, off).ok()?;
        Some(buf)
    }

    /// fsync through the cached handle, or transiently when the fd is
    /// closed (fsync is per-inode; the handle identity is irrelevant).
    fn sync_data_seg(&self) {
        {
            let g = self.file.read().unwrap();
            if let Some(f) = g.as_ref() {
                let _ = f.sync_data();
                return;
            }
        }
        if let Ok(f) = OpenOptions::new().read(true).open(&self.path) {
            let _ = f.sync_data();
        }
    }
}

struct Writer {
    file: File,
    seg_id: u32,
    written: u64,
    buf: Vec<u8>,
}

// ---- v0.9.71: the flusher thread — no disk write ever holds the writer
// mutex ---------------------------------------------------------------

/// A full append buffer handed to the flusher. `off` is the disk offset the
/// buffer starts at; the data is immutable once handed off (readers slice it
/// in place — read-your-writes survives the handoff).
struct Handoff {
    seg: u32,
    off: u64,
    data: Arc<Vec<u8>>,
    /// a clone of the writer fd the buffer was built on — the flusher
    /// writes THROUGH it (positional write_all_at), never re-opening the
    /// path: a segment whose directory was removed mid-flight (tests drop
    /// the dir before the store) keeps its open inode writable, exactly
    /// like the inline write_all it replaced. A per-job fd also makes the
    /// roll trivially correct: jobs of the old segment carry the old fd.
    fd: File,
}

/// The handoff queue + its writer thread. append() hands full buffers off
/// under the writer mutex WITHOUT waiting; the flusher does the disk write
/// on its own fd, outside every lock. Readers resolve ranges through
/// (flushed, queue, active buffer) in writer_read_at; sync/seal/roll drain
/// under the writer mutex (the flusher never takes that mutex, so the wait
/// cannot deadlock). The front entry STAYS in the queue while it is being
/// written — a reader either slices it or preads over landed bytes; the
/// boundary is `flushed`, updated only after a write completes.
struct FlushCtl {
    /// unwritten buffers, append order. Roll drains before detaching, so
    /// every entry always belongs to the CURRENT writer segment.
    q: Mutex<VecDeque<Handoff>>,
    /// signaled after every landed write, on every push, and on stop
    cv: Condvar,
    /// disk position the flusher has written up to (current segment)
    flushed: AtomicU64,
    /// handoff boundary: every buffer handed off is stamped at this offset
    /// and the counter advances by its length — INFLIGHT JOBS INCLUDED.
    /// Deriving the offset from `flushed`/queue-tail raced the pop-at-take
    /// flusher (a popped still-writing job made an empty queue reuse its
    /// range). Reset at segment roll/creation.
    handed_to: AtomicU64,
    stop: AtomicBool,
    /// drained buffers come back here — append reuses them, zero
    /// steady-state allocation (bounded: at most 4 × 1 MiB parked)
    free: Mutex<Vec<Arc<Vec<u8>>>>,
}

impl FlushCtl {
    fn new() -> Self {
        FlushCtl {
            q: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            flushed: AtomicU64::new(0),
            handed_to: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            free: Mutex::new(Vec::new()),
        }
    }
}

/// The flusher body: pop the front entry (ownership), write it through the
/// job's fd clone (positional write_all_at — no path re-open, no shared
/// seek position), land it (flushed += len, recycle, notify). Write errors
/// retry forever with a loud log — queued bytes must land, the drain sites
/// (sync/seal/roll) hang otherwise exactly as an inline write_all error
/// used to fail the append.
fn flusher_loop(ctl: Arc<FlushCtl>) {
    loop {
        let job = {
            let mut q = ctl.q.lock();
            ctl.cv.wait_while(&mut q, |qd| {
                qd.front().is_none() && !ctl.stop.load(Ordering::Acquire)
            });
            match q.pop_front() {
                Some(h) => h,
                // stop stamped and queue drained
                None => return,
            }
        };
        let off = job.off;
        let len = job.data.len() as u64;
        loop {
            use std::os::unix::fs::FileExt;
            let ok = job.fd.write_all_at(&job.data, off).is_ok();
            if ok {
                break;
            }
            eprintln!(
                "[c-saves] flusher: seg-{:05} write failed (off={}, {} B) — retrying",
                job.seg, off, len
            );
            if ctl.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        {
            let mut q = ctl.q.lock();
            ctl.flushed.store(off + len, Ordering::Release);
            let mut free = ctl.free.lock();
            if free.len() < 4 {
                free.push(job.data);
            }
            ctl.cv.notify_all();
        }
    }
}

// ------------------------------------------------------------- recipe -----

// ---- v0.9.72: the batcher thread — recipe-batch compression off the write
// path ---------------------------------------------------------------

/// One handed-off recipe batch: the keys, their Arc'd pending bodies (the
/// commit retires exactly these — a newer pending write survives the
/// ptr_eq check), the per-entry stream offsets and the built raw stream.
struct BatchJob {
    keys: Vec<u64>,
    arcs: Vec<Arc<Vec<u8>>>,
    starts: Vec<u32>,
    /// v0.9.102: number of UNIQUE bodies in the stream (body dedup —
    /// identical recipes share one slice; pregen oceans collapse).
    m: u32,
    stream: Arc<Vec<u8>>,
    /// v0.9.112: the record kind — 0x0B (fixed-width key/index columns,
    /// zstd-6) or 0x0C (varint delta-key column + varint body index,
    /// zstd-19; measured -38% on the real nether batch stream: 15,141 ->
    /// 9,420 B for 7,776 entries). v0.9.128 adds 0x0D: the SAME varint-dense
    /// column layout with a raw LZMA2 tuned payload (the slab codec, preset
    /// 6|EXTREME lc4/lp0/pb0) — the batch ladder priced it -13.5% across the
    /// real three-dimension record corpus (144,545 -> 125,045 B); the
    /// commit gates per record (only mints 0x0D when it is smaller).
    /// Old containers decode forever.
    kind: u8,
}

/// v0.9.128: batch record kind 0x0D — varint-dense columns + raw LZMA2
/// tuned payload. The codec stamp rides the KIND byte (no dict id column):
/// the three decode sites (scan arm, load_batched, prefetch_batch_body)
/// route 0x0D payloads to lzma2_decompress_tuned.
const BATCH_KIND_LZ: u8 = 0x0D;
/// v0.9.135: batch record kind 0x0E — the SAME varint-dense column layout
/// with a raw LZMA2 payload under the lc0/lp0/pb0 literal coder. The
/// alt_tune_probe re-pricing on the 0.9.134 wire isolated the whole ladder
/// win to lc=0 (6|E lc0 == 9|E lc0 byte-exact on every record — the preset
/// window never matters at the 192 KiB record cap), so the candidate ships
/// at preset 6 with a ZERO encode-wall increase and an UNCHANGED decode
/// window. The win is CLASS-DEPENDENT and the three-way gate adapts: on the
/// pointer-dense tectonic classes lc0 wins (192²: overworld -1.60%,
/// nether -0.84%, end -2.29% of the class; 0x0E minted on 10/12, 9/13, 7/7
/// records; confirmed at 64²: -1.55/-0.47/-0.93%), while on the NBT-text
/// wgen class lc0 LOSES (+1.06%) and the gate keeps 0x0D — a per-record
/// min gate can never lose on any corpus. Decode routes 0x0E to the lc0
/// literal coder (lc is a wire-format part of raw LZMA2).
const BATCH_KIND_LZ_LC0: u8 = 0x0E;

/// The batch handoff queue + its thread. The write path pushes at the
/// 192 KiB crossing WITHOUT waiting (the pending entries stay readable);
/// the batcher compresses ~1.5-4 ms per job OFF the critical path and
/// commits FIFO on its own thread. The job is POPPED at take (ownership)
/// and `inflight` marks it as being committed — the blocking wait covers
/// the queue AND the in-flight job. On a commit failure the job goes back
/// to the FRONT (order preserved); when the store is dropping
/// (Weak::upgrade fails — the strong count is already 0 inside
/// Drop::drop) the job is restored and the thread exits, and Drop drains
/// the queue inline after `exited`.
struct BatchCtl {
    q: Mutex<VecDeque<BatchJob>>,
    cv: Condvar,
    stop: AtomicBool,
    inflight: AtomicBool,
    exited: AtomicBool,
}

impl BatchCtl {
    fn new() -> Self {
        BatchCtl {
            q: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            inflight: AtomicBool::new(false),
            exited: AtomicBool::new(false),
        }
    }
}

fn batcher_loop(weak: std::sync::Weak<Store>, ctl: Arc<BatchCtl>) {
    loop {
        let job = {
            let mut q = ctl.q.lock();
            ctl.cv.wait_while(&mut q, |qd| {
                qd.front().is_none() && !ctl.stop.load(Ordering::Acquire)
            });
            match q.pop_front() {
                Some(j) => {
                    ctl.inflight.store(true, Ordering::Release);
                    j
                }
                None => {
                    ctl.exited.store(true, Ordering::Release);
                    ctl.cv.notify_all();
                    return;
                }
            }
        };
        let done = {
            let ctl = ctl.clone();
            move || {
                ctl.inflight.store(false, Ordering::Release);
                ctl.cv.notify_all();
            }
        };
        match weak.upgrade() {
            Some(st) => {
                let res = st.commit_batch_job(&job);
                // v0.9.102 FIX (latent 0.9.72 race): the strong Arc MUST be
                // released BEFORE done() notifies. done() sets inflight=false
                // and wakes a flush_recipe_batch waiter; if the Arc outlived
                // the notify, a waiter that immediately drops the LAST
                // external Arc<Store> decremented 2 -> 1 and Store::drop —
                // the flush of the writer buffer — NEVER RAN (empty segment
                // file, silent data loss on the tick-durability path). The
                // error arm re-queues while holding no Arc either.
                drop(st);
                match res {
                    Ok(()) => done(),
                    Err(e) => {
                        done();
                        let mut q = ctl.q.lock();
                        q.push_front(job);
                        drop(q);
                        ctl.cv.notify_all();
                        if ctl.stop.load(Ordering::Acquire) {
                            ctl.exited.store(true, Ordering::Release);
                            ctl.cv.notify_all();
                            return;
                        }
                        eprintln!("[c-saves] batcher: commit failed ({e}) — retrying");
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
            None => {
                // the store is dropping: restore the job, exit, and let the
                // Drop drain commit the queue inline
                done();
                let mut q = ctl.q.lock();
                q.push_front(job);
                drop(q);
                ctl.cv.notify_all();
                ctl.exited.store(true, Ordering::Release);
                ctl.cv.notify_all();
                return;
            }
        }
    }
}

#[derive(Clone, Debug)]
enum Tail {
    None,
    Inline { dict: u8, comp: Vec<u8>, raw: u32 },
    Blob(Hash),
}

#[derive(Clone, Debug)]
enum FieldVal {
    /// Unnamed-value bytes inlined in the recipe (≤255B).
    Inline { raw: Vec<u8> },
    /// Blob reference (always a BLOB2 with an id).
    Hash(Hash),
}

#[derive(Clone, Debug)]
struct Recipe {
    whole: Option<Hash>,
    sections: Vec<Hash>,
    tail: Tail,
    /// Mode-5 field split (whole-mode payloads): (key id, value).
    fields: Vec<(u16, FieldVal)>,
    /// Mode-5: the Position marker was key-redundant and stripped.
    pos_from_key: bool,
    /// v0.9.105: the key-verified chunkX/chunkZ pairs were stripped from
    /// EVERY structure start (vanilla stores a start in its owning chunk).
    /// The read path reinserts them before join (modes 8/10 flags bit1).
    starts_from_key: bool,
    /// Mode 7 (v0.9.44): pristine regeneration contract — the payload hash
    /// of a first-ever write under cfg.pristine. ZERO blobs (blob_hashes
    /// stays empty, so chunk_intact is trivially true), read_chunk returns
    /// None (shim → vanilla fallback → NO_DATA → Paper regenerates). Any
    /// different-content write supersedes the contract through the normal
    /// pipeline (flip-on-mismatch). Never coexists with whole/sections/tail
    /// by construction.
    pristine: Option<Hash>,
    /// v0.9.46: strip-canonical contract hash ([mode 7][raw 16B][canon
    /// 16B] = 33 B). Order-free structural digest minus derived light and
    /// root timers (chunknbt::canonical_contract_hash): a re-save that
    /// differs in bytes only through relit light / InhabitedTime /
    /// lastUpdate / compound key order keeps the contract. None = raw-only
    /// contract (0.9.44/0.9.45 semantics; canonical form refused to parse).
    pristine_canon: Option<Hash>,
}

/// v0.9.46: the contract legend of a pristine key — the raw payload hash
/// (O(1) fast path) plus the optional strip-canonical hash (the erosion
/// defense that decides byte-different re-saves).
struct PristineLegend {
    raw: Hash,
    canon: Option<Hash>,
}

fn crc_of(b: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(b);
    c.finalize()
}

impl Recipe {
    /// Parse any recipe mode. `id2h` resolves BLOB2 ids (pass-1 complete);
    /// `keytab` resolves mode-5 interned key ids.
    fn parse<S: std::hash::BuildHasher>(
        b: &[u8],
        id2h: &HashMap<u32, Hash, S>,
        keytab: &[String],
    ) -> Option<Recipe> {
        const EMPTY: Recipe = Recipe {
            whole: None,
            sections: Vec::new(),
            tail: Tail::None,
            fields: Vec::new(),
            pos_from_key: false,
            starts_from_key: false,
            pristine: None,
            pristine_canon: None,
        };
        let mut p = 0usize;
        let mode = *b.first()?;
        p += 1;
        let rd4 = |p: &mut usize| -> u32 {
            let v = u32::from_le_bytes(b[*p..*p + 4].try_into().unwrap());
            *p += 4;
            v
        };
        let rd8 = |p: &mut usize| -> u64 {
            let v = u64::from_le_bytes(b[*p..*p + 8].try_into().unwrap());
            *p += 8;
            v
        };
        let rd_hash = |p: &mut usize| -> Hash { ((rd8(p) as u128) << 64) | rd8(p) as u128 };
        let parse_tail = |p: &mut usize| -> Option<Tail> {
            let kind = *b.get(*p)?;
            *p += 1;
            match kind {
                0 => Some(Tail::None),
                1 => {
                    if *p + 9 > b.len() {
                        return None;
                    }
                    let dict = b[*p];
                    *p += 1;
                    let cl = rd4(p) as usize;
                    let raw = rd4(p);
                    if *p + cl > b.len() {
                        return None;
                    }
                    let comp = b[*p..*p + cl].to_vec();
                    *p += cl;
                    Some(Tail::Inline { dict, comp, raw })
                }
                2 => {
                    let id = get_u64(b, p)? as u32;
                    Some(Tail::Blob(*id2h.get(&id)?))
                }
                3 => Some(Tail::Blob(rd_hash(p))),
                _ => None,
            }
        };
        match mode {
            0 => Some(Recipe { whole: Some(rd_hash(&mut p)), ..EMPTY }),
            1 => {
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n);
                for _ in 0..n {
                    sections.push(rd_hash(&mut p));
                }
                if p + 9 > b.len() {
                    return None;
                }
                let dict = b[p];
                p += 1;
                let cl = rd4(&mut p) as usize;
                let raw = rd4(&mut p);
                if p + cl > b.len() {
                    return None;
                }
                let comp = b[p..p + cl].to_vec();
                p += cl;
                Some(Recipe {
                    whole: None,
                    sections,
                    tail: Tail::Inline { dict, comp, raw },
                    ..EMPTY
                })
            }
            2 => {
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n);
                let mut prev: i64 = 0;
                for _ in 0..n {
                    let d = unzigzag(get_u64(b, &mut p)?);
                    prev += d;
                    match id2h.get(&(prev as u32)) {
                        Some(h) => sections.push(*h),
                        None => return None,
                    }
                }
                let tail = parse_tail(&mut p)?;
                Some(Recipe { whole: None, sections, tail, ..EMPTY })
            }
            8 => {
                // v0.9.102: mode 2 + [flags] — pos-aware split recipe. The
                // xPos/zPos pair was key-verified at split and stripped from
                // the tail; the read path reinserts both ints from the key.
                let flags = *b.get(p)?;
                p += 1;
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n);
                let mut prev: i64 = 0;
                for _ in 0..n {
                    let d = unzigzag(get_u64(b, &mut p)?);
                    prev += d;
                    match id2h.get(&(prev as u32)) {
                        Some(h) => sections.push(*h),
                        None => return None,
                    }
                }
                let tail = parse_tail(&mut p)?;
                Some(Recipe {
                    whole: None,
                    sections,
                    tail,
                    pos_from_key: flags & 1 != 0,
                    starts_from_key: flags & 2 != 0,
                    ..EMPTY
                })
            }
            3 => {
                let id = get_u64(b, &mut p)? as u32;
                Some(Recipe {
                    whole: Some(*id2h.get(&id)?),
                    ..EMPTY
                })
            }
            5 => {
                let flags = *b.get(p)?;
                p += 1;
                let n = *b.get(p)? as usize;
                p += 1;
                let mut fields = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    let kid = get_u64(b, &mut p)? as u16;
                    let kind = *b.get(p)?;
                    p += 1;
                    let val = match kind {
                        0 => {
                            let l = *b.get(p)? as usize;
                            p += 1;
                            let raw = b.get(p..p + l)?.to_vec();
                            p += l;
                            FieldVal::Inline { raw }
                        }
                        1 => {
                            let id = get_u64(b, &mut p)? as u32;
                            FieldVal::Hash(*id2h.get(&id)?)
                        }
                        2 => FieldVal::Hash(rd_hash(&mut p)),
                        _ => return None,
                    };
                    fields.push((kid, val));
                }
                if fields.iter().any(|(k, _)| *k as usize >= keytab.len()) {
                    return None;
                }
                Some(Recipe { fields, pos_from_key: flags & 1 != 0, ..EMPTY })
            }
            4 => {
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n);
                for _ in 0..n {
                    sections.push(rd_hash(&mut p));
                }
                let tail = parse_tail(&mut p)?;
                Some(Recipe { whole: None, sections, tail, ..EMPTY })
            }
            6 => {
                // mode 6: run-length over the mode-2 delta-id stream —
                // (zigzag delta, run count) pairs. Extreme-height worlds have
                // long Y-runs of the same uniform section hash, so ~131 refs
                // collapse to a dozen pairs.
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n.min(255));
                let mut prev: i64 = 0;
                let mut total = 0usize;
                while total < n {
                    let d = unzigzag(get_u64(b, &mut p)?);
                    let run = get_u64(b, &mut p)? as usize;
                    if run == 0 || total + run > n {
                        return None;
                    }
                    prev += d;
                    let h = match id2h.get(&(prev as u32)) {
                        Some(h) => *h,
                        None => return None,
                    };
                    for _ in 0..run {
                        sections.push(h);
                    }
                    total += run;
                }
                let tail = parse_tail(&mut p)?;
                Some(Recipe { whole: None, sections, tail, ..EMPTY })
            }
            10 => {
                // v0.9.102: mode 6 + [flags] — the run-length pos-aware form.
                let flags = *b.get(p)?;
                p += 1;
                let n = *b.get(p)? as usize;
                p += 1;
                let mut sections = Vec::with_capacity(n.min(255));
                let mut prev: i64 = 0;
                let mut total = 0usize;
                while total < n {
                    let d = unzigzag(get_u64(b, &mut p)?);
                    let run = get_u64(b, &mut p)? as usize;
                    if run == 0 || total + run > n {
                        return None;
                    }
                    prev += d;
                    let h = match id2h.get(&(prev as u32)) {
                        Some(h) => *h,
                        None => return None,
                    };
                    for _ in 0..run {
                        sections.push(h);
                    }
                    total += run;
                }
                let tail = parse_tail(&mut p)?;
                Some(Recipe {
                    whole: None,
                    sections,
                    tail,
                    pos_from_key: flags & 1 != 0,
                    starts_from_key: flags & 2 != 0,
                    ..EMPTY
                })
            }
            7 => {
                // v0.9.44 pristine regeneration contract: [7][hash 16B].
                // v0.9.46 strip-canonical legend: [7][raw 16B][canon 16B]
                // (exact lengths; anything else is malformed). Nothing is
                // stored — the seed regenerates the content.
                if b.len() != 17 && b.len() != 33 {
                    return None;
                }
                let h = ((rd8(&mut p) as u128) << 64) | rd8(&mut p) as u128;
                let canon = if b.len() == 33 {
                    Some(((rd8(&mut p) as u128) << 64) | rd8(&mut p) as u128)
                } else {
                    None
                };
                Some(Recipe { pristine: Some(h), pristine_canon: canon, ..EMPTY })
            }
            _ => None,
        }
    }

    fn blob_hashes(&self) -> Vec<Hash> {
        let mut v = Vec::with_capacity(self.sections.len() + self.fields.len() + 1);
        if let Some(h) = self.whole {
            v.push(h);
        }
        v.extend_from_slice(&self.sections);
        for (_, f) in &self.fields {
            if let FieldVal::Hash(h) = f {
                v.push(*h);
            }
        }
        if let Tail::Blob(h) = &self.tail {
            v.push(*h);
        }
        v
    }

    /// Encode choosing the smallest compatible mode.
    /// `id_of` returns the BLOB2 id of a live blob hash (None for legacy).
    fn encode(&self, id_of: impl Fn(Hash) -> Option<u32>) -> Vec<u8> {
        let mut v = Vec::with_capacity(64);
        // mode 7 first: the contract is always the smallest form (17 B
        // raw-only, 33 B with the v0.9.46 canonical legend) and must never
        // silently degrade into content storage.
        if let Some(h) = self.pristine {
            v.push(7u8);
            v.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
            v.extend_from_slice(&(h as u64).to_le_bytes());
            if let Some(c) = self.pristine_canon {
                v.extend_from_slice(&((c >> 64) as u64).to_le_bytes());
                v.extend_from_slice(&(c as u64).to_le_bytes());
            }
            return v;
        }
        if let Some(h) = self.whole {
            match id_of(h) {
                Some(id) => {
                    v.push(3u8);
                    put_u64(&mut v, id as u64);
                }
                None => {
                    v.push(0u8);
                    v.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                    v.extend_from_slice(&(h as u64).to_le_bytes());
                }
            }
            return v;
        }
        let ids: Option<Vec<u32>> =
            self.sections.iter().map(|h| id_of(*h)).collect();
        let tail_kind = match &self.tail {
            Tail::None => 0u8,
            Tail::Inline { .. } => 1u8,
            Tail::Blob(h) => match id_of(*h) {
                Some(_) => 2u8,
                None => 3u8,
            },
        };
        let can_id = ids.is_some();
        match (can_id, ids, &self.tail) {
            (true, Some(ids), tail) => {
                // v0.9.102: a position-free tail (key-verified xPos/zPos
                // stripped at split) MUST ride a flags-carrying mode — the
                // read path reinserts coords from the key exactly when the
                // flag says so. Modes 8/10 are the pos-aware analogs of 2/6
                // ([flags][n][ids...]/runs + tail); +1 byte per recipe, and
                // the whole recipe becomes coordinate-invariant so identical
                // chunks share one batch body. Modes 2/6 keep their LEGACY
                // bytes (no flags) so old containers parse forever.
                let mut m2 = Vec::with_capacity(3 + ids.len() * 2 + 16);
                // v0.9.105: bit1 = starts_from_key (the structure starts'
                // chunkX/chunkZ pairs were key-verified and stripped)
                if self.pos_from_key || self.starts_from_key {
                    m2.push(8u8);
                    m2.push((self.pos_from_key as u8) | ((self.starts_from_key as u8) << 1));
                } else {
                    m2.push(2u8);
                }
                m2.push(self.sections.len() as u8);
                let mut prev: i64 = 0;
                for id in &ids {
                    put_u64(&mut m2, zigzag(*id as i64 - prev));
                    prev = *id as i64;
                }
                push_tail(&mut m2, tail, &id_of);
                // run-length form of the same stream (repeated id =>
                // (delta, run) pairs). Smaller wins, deterministic.
                let mut m6 = Vec::with_capacity(3 + ids.len() / 2 + 16);
                if self.pos_from_key || self.starts_from_key {
                    m6.push(10u8);
                    m6.push((self.pos_from_key as u8) | ((self.starts_from_key as u8) << 1));
                } else {
                    m6.push(6u8);
                }
                m6.push(self.sections.len() as u8);
                let mut prev: i64 = 0;
                let mut i = 0usize;
                while i < ids.len() {
                    let d = ids[i] as i64 - prev;
                    let mut run = 1usize;
                    while i + run < ids.len() && ids[i + run] == ids[i] {
                        run += 1;
                    }
                    put_u64(&mut m6, zigzag(d));
                    put_u64(&mut m6, run as u64);
                    prev = ids[i] as i64;
                    i += run;
                }
                push_tail(&mut m6, tail, &id_of);
                if m6.len() < m2.len() {
                    v.extend_from_slice(&m6);
                } else {
                    v.extend_from_slice(&m2);
                }
            }
            _ => {
                v.push(4u8);
                v.push(self.sections.len() as u8);
                for h in &self.sections {
                    v.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                    v.extend_from_slice(&((*h as u64).to_le_bytes()));
                }
                push_tail(&mut v, &self.tail, id_of);
            }
        }
        v
    }

    /// Encode mode 5 (field split).
    fn encode_fields(&self, id_of: impl Fn(Hash) -> Option<u32> + Copy) -> Option<Vec<u8>> {
        if self.fields.is_empty() || self.fields.len() > 255 {
            return None;
        }
        let mut v = Vec::with_capacity(48);
        v.push(5u8);
        v.push(if self.pos_from_key { 1u8 } else { 0u8 });
        v.push(self.fields.len() as u8);
        for (kid, val) in &self.fields {
            put_u64(&mut v, *kid as u64);
            match val {
                FieldVal::Inline { raw } => {
                    if raw.len() > 255 {
                        return None;
                    }
                    v.push(0u8);
                    v.push(raw.len() as u8);
                    v.extend_from_slice(raw);
                }
                FieldVal::Hash(h) => match id_of(*h) {
                    Some(id) => {
                        v.push(1u8);
                        put_u64(&mut v, id as u64);
                    }
                    None => {
                        v.push(2u8);
                        v.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                        v.extend_from_slice(&((*h as u64).to_le_bytes()));
                    }
                },
            }
        }
        Some(v)
    }
}

fn push_tail(v: &mut Vec<u8>, tail: &Tail, id_of: impl Fn(Hash) -> Option<u32>) {
    match tail {
        Tail::None => v.push(0u8),
        Tail::Inline { dict, comp, raw } => {
            v.push(1u8);
            v.push(*dict);
            v.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            v.extend_from_slice(&raw.to_le_bytes());
            v.extend_from_slice(comp);
        }
        Tail::Blob(h) => match id_of(*h) {
            Some(id) => {
                v.push(2u8);
                put_u64(v, id as u64);
            }
            None => {
                v.push(3u8);
                v.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                v.extend_from_slice(&((*h as u64).to_le_bytes()));
            }
        },
    }
}

// ------------------------------------------------------- zstd contexts ----

struct CompCtx {
    // (store uid, dict id, level). Dict ids are PER-STORE, so the store uid
    // must be part of the key: multiple stores on one thread must never share
    // a codec loaded with another store's dictionary.
    key: (u64, u8, i32),
    comp: zstd::bulk::Compressor<'static>,
}

struct DecCtx {
    key: (u64, u8),
    dec: zstd::bulk::Decompressor<'static>,
}

thread_local! {
    static HOT_C: RefCell<Option<CompCtx>> = const { RefCell::new(None) };
    static COLD_C: RefCell<Option<CompCtx>> = const { RefCell::new(None) };
    static DEC_C: RefCell<Option<DecCtx>> = const { RefCell::new(None) };
}

fn build_comp(level: i32, dict: Option<&[u8]>) -> std::io::Result<zstd::bulk::Compressor<'static>> {
    match dict {
        Some(d) => {
            let mut c = zstd::bulk::Compressor::new(level)?;
            c.set_dictionary(level, d)?;
            Ok(c)
        }
        None => zstd::bulk::Compressor::new(level),
    }
}

fn build_dec(dict: Option<&[u8]>) -> std::io::Result<zstd::bulk::Decompressor<'static>> {
    let mut d = zstd::bulk::Decompressor::new()?;
    let _ = d.set_parameter(zstd_safe::DParameter::WindowLogMax(27));
    if let Some(dd) = dict {
        d.set_dictionary(dd)?;
    }
    Ok(d)
}

// ------------------------------------------------------------ slab cache --

/// Bounded FIFO cache of decompressed slab records (read path).
struct SlabCache {
    map: HashMap<(u32, u64), Arc<Vec<u8>>>,
    order: VecDeque<((u32, u64), u64)>, // key + approx size
    total: u64,
    cap: u64,
}
impl SlabCache {
    fn new(cap: u64) -> Self {
        SlabCache { map: HashMap::new(), order: VecDeque::new(), total: 0, cap }
    }
    fn get(&self, k: &(u32, u64)) -> Option<Arc<Vec<u8>>> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: (u32, u64), v: Arc<Vec<u8>>) {
        let sz = v.len() as u64;
        if sz > self.cap {
            return;
        }
        if self.map.insert(k, v).is_none() {
            self.order.push_front((k, sz));
            self.total += sz;
            while self.total > self.cap {
                if let Some((ek, esz)) = self.order.pop_back() {
                    if self.map.remove(&ek).is_some() {
                        self.total -= esz;
                    }
                } else {
                    break;
                }
            }
        }
    }
}

/// GLOB→canonical section conversion results, keyed by the member blob's
/// content hash. Stored member bytes are immutable (content-addressed) and
/// the state registry is append-only, so a conversion is a pure function:
/// decode once per member per process, not once per read (39 us x 3.7
/// members x every chunk read was 92% of warm sectload).
struct CanonCache {
    map: HashMap<u128, Arc<Vec<u8>>>,
    order: VecDeque<(u128, u64)>,
    total: u64,
    cap: u64,
}
impl CanonCache {
    fn new(cap: u64) -> Self {
        CanonCache { map: HashMap::new(), order: VecDeque::new(), total: 0, cap }
    }
    fn get(&self, k: &u128) -> Option<Arc<Vec<u8>>> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: u128, v: Arc<Vec<u8>>) {
        let sz = v.len() as u64;
        if sz > self.cap {
            return;
        }
        if self.map.insert(k, v).is_none() {
            self.order.push_front((k, sz));
            self.total += sz;
            while self.total > self.cap {
                if let Some((ek, esz)) = self.order.pop_back() {
                    if self.map.remove(&ek).is_some() {
                        self.total -= esz;
                    }
                } else {
                    break;
                }
            }
        }
    }
}

/// v0.9.82: warm RESULT cache — the decoded chunk payload keyed by the
/// chunk key and stamped with the recipe record's (seg, off, len). A
/// record's location is fixed at commit and segments are append-only with
/// monotonically increasing ids, so the triple is a version stamp: any
/// rewrite lands at a new record location and the stale entry can never
/// match. Pending (batched) recipes skip the cache — no location yet and
/// the Arc body path is already cheap. This collapses the whole warm
/// decode (tail + slab slices + glob conversion + shift resolve + join)
/// into one lookup + one memcpy for re-read chunks.
struct ResEnt {
    seg: u32,
    off: u64,
    len: u32,
    val: Arc<Vec<u8>>,
}
struct ResCache {
    map: HashMap<u64, ResEnt>,
    order: VecDeque<(u64, u64)>,
    total: u64,
    cap: u64,
}
impl ResCache {
    fn new(cap: u64) -> Self {
        ResCache { map: HashMap::new(), order: VecDeque::new(), total: 0, cap }
    }
    fn probe(&self, k: u64, seg: u32, off: u64, len: u32) -> Option<Arc<Vec<u8>>> {
        let e = self.map.get(&k)?;
        if e.seg == seg && e.off == off && e.len == len {
            Some(e.val.clone())
        } else {
            None
        }
    }
    fn put(&mut self, k: u64, seg: u32, off: u64, len: u32, v: Arc<Vec<u8>>) {
        let sz = v.len() as u64;
        if sz > self.cap {
            return;
        }
        match self.map.insert(k, ResEnt { seg, off, len, val: v }) {
            Some(old) => {
                self.total = self.total + sz - old.val.len() as u64;
            }
            None => {
                self.order.push_front((k, sz));
                self.total += sz;
            }
        }
        while self.total > self.cap {
            if let Some((ek, esz)) = self.order.pop_back() {
                if self.map.remove(&ek).is_some() {
                    self.total -= esz;
                }
            } else {
                break;
            }
        }
    }
}

// ------------------------------------------------------- recipe batch -----

/// Pending chunk recipes queued as one kind-9 batch record on flush.
/// The O(1) index + running byte total replace the per-write linear scans
/// that made the save path quadratic under autosave storms.
struct RecipeBatch {
    entries: Vec<(u64, Arc<Vec<u8>>)>,
    index: HashMap<u64, usize>,
    bytes: usize,
}

impl Default for RecipeBatch {
    fn default() -> Self {
        RecipeBatch { entries: Vec::new(), index: HashMap::new(), bytes: 0 }
    }
}

impl RecipeBatch {
    /// Queue a recipe; a pending entry for the same key is superseded
    /// (last write wins — matches the chunks-map behavior at flush).
    /// v0.9.72: bodies are Arc'd so the batcher thread can hold its handoff
    /// snapshot while PENDING READS keep hitting the same bytes.
    fn push(&mut self, key: u64, bare: Vec<u8>) {
        let arc = Arc::new(bare);
        if let Some(&i) = self.index.get(&key) {
            // v0.9.74: supersede REPLACES the Arc IN PLACE (position kept) —
            // a handed-off job commits pointers ONLY while its snapshot is
            // still the live pending version (ptr_eq gate in commit)
            self.bytes = self.bytes.saturating_sub(10 + self.entries[i].1.len());
            let alen = arc.len();
            self.entries[i].1 = arc;
            self.bytes += 10 + alen;
            return;
        }
        self.index.insert(key, self.entries.len());
        self.bytes += 10 + arc.len();
        self.entries.push((key, arc));
    }
    /// Remove one pending entry (swap_remove; the moved entry's index slot
    /// is fixed up). Returns the removed recipe body.
    fn remove(&mut self, key: u64) -> Option<Arc<Vec<u8>>> {
        let i = *self.index.get(&key)?;
        self.index.remove(&key);
        // saturating: the batcher's commit-retire removes entries whose
        // bytes were already reset at handoff (bytes counts only entries
        // that were never handed off)
        self.bytes = self.bytes.saturating_sub(10 + self.entries[i].1.len());
        let last = self.entries.len() - 1;
        let (_, bare) = self.entries.swap_remove(i);
        if i != last {
            let moved = self.entries[i].0;
            self.index.insert(moved, i);
        }
        Some(bare)
    }
    fn get(&self, key: u64) -> Option<&Arc<Vec<u8>>> {
        self.entries.get(*self.index.get(&key)?).map(|(_, b)| b)
    }
}

// ----------------------------------------------------- stage timers -------

/// Read-path stage timers (nanos + call count). Always on: two relaxed
/// atomic adds per stage are noise next to the IO work itself, and this is
/// the CI "stall point" recorder (dump via read_stage_json).
pub static ST_RECIPE: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
static ST_GLOB_CONV_FAIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ST_GLOB_SLABS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
// pack-phase census (diagnostic): cumulative ns in each pack sub-stage
pub static PK_VICTIMS_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_BUILD_NS: AtomicU64 = AtomicU64::new(0);
// v0.9.33 build sub-census: where the serial Phase A wall goes —
// bglob = the GLOB variant block (registry lock + section_to_glob +
// glob stream build), btab = the entry-table + raw-concatenation build()
// closure calls (canon + glob)
pub static PK_B_GLOB_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_B_TAB_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_COMP_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_APPEND_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_RECIPES_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_READBLOB_NS: AtomicU64 = AtomicU64::new(0);
// zstd-MT sub-census: how many frames went intra-frame multi-threaded,
// their cumulative compress ns and uncompressed bytes
pub static PK_MT_JOBS: AtomicU64 = AtomicU64::new(0);
pub static PK_MT_NS: AtomicU64 = AtomicU64::new(0);
pub static PK_MT_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn pack_census_json() -> String {
    format!(
        "{{victims:{},build:{},comp:{},append:{},recipes:{},readblob:{},mtjobs:{},mtns:{},mtbytes:{},bglob:{},btab:{}}}",
        PK_VICTIMS_NS.load(Ordering::Relaxed),
        PK_BUILD_NS.load(Ordering::Relaxed),
        PK_COMP_NS.load(Ordering::Relaxed),
        PK_APPEND_NS.load(Ordering::Relaxed),
        PK_RECIPES_NS.load(Ordering::Relaxed),
        PK_READBLOB_NS.load(Ordering::Relaxed),
        PK_MT_JOBS.load(Ordering::Relaxed),
        PK_MT_NS.load(Ordering::Relaxed),
        PK_MT_BYTES.load(Ordering::Relaxed),
        PK_B_GLOB_NS.load(Ordering::Relaxed),
        PK_B_TAB_NS.load(Ordering::Relaxed),
    )
}

pub fn pack_census_reset() {
    for st in [&PK_VICTIMS_NS, &PK_BUILD_NS, &PK_COMP_NS, &PK_APPEND_NS, &PK_RECIPES_NS, &PK_READBLOB_NS, &PK_MT_JOBS, &PK_MT_NS, &PK_MT_BYTES, &PK_B_GLOB_NS, &PK_B_TAB_NS] {
        st.store(0, Ordering::Relaxed);
    }
}
/// Unchanged-chunk autosave skips (hash match against the last write).
pub static ST_WRITE_SKIP: AtomicU64 = AtomicU64::new(0);
/// v0.9.133 auto-regen fallback: (attempts, stored-and-served). Attempts
/// count every absent-key read while the flag+source are armed; successes
/// count chunks the import pipeline actually accepted.
pub static ST_AUTOREGEN: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
/// v0.9.46: re-saves of contracted chunks that kept the contract through
/// the strip-canonical legend (raw hash differed, canonical hash matched —
/// relit light / timer churn / key-order drift, zero bytes stored).
pub static ST_PRISTINE_CANON: AtomicU64 = AtomicU64::new(0);
/// v0.9.47: live first writes stored honestly because the shim's freshness
/// evidence said not-fresh (would have contracted under 0.9.44-0.9.46).
/// The audit story number: every count is a mutation class the contract
/// path can no longer silently revert on regeneration.
pub static ST_PRISTINE_UNFRESH: AtomicU64 = AtomicU64::new(0);
pub static ST_TAIL: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.81: inline-tail cache — count-only meters (ns already in ST_TAIL):
// how many tail stages were served by the hash-keyed RAM copy vs inflated
pub static ST_TAILC_HIT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_TAILC_MISS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.82: result-cache counters (count-only; the decode ns stays in the
// per-stage meters, a hit costs one lookup + one memcpy)
pub static ST_RESC_HIT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_RESC_MISS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.90: tail-stage sub-meters (count-only, ns in .1) — the scale meters
// showed the tail read at 10.76 ms/chunk in CI vs 18 us locally; split the
// stage into pread / decomp / cache-put to find where the wall goes
pub static ST_TAIL_PREAD: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_TAIL_DEC: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_TAIL_PUT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_SECTLOAD: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_JOIN_FUSED: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_JOIN_LEGACY: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_PARSE: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// read-path diagnostics: slab cache hit/miss (miss = full frame decompress),
// decompress ns+bytes, GLOB member conversion ns+count, shift resolve ns
pub static ST_SLAB_HIT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_SLAB_MISS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ST_DECOMP: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.70 writer-buffer read-through: (reads served by the buffer slice,
// bytes copied out) — these reads used to pay a flush_writer seek +
// write_all of the whole buffered tail FIRST, and the concurrent appends
// stalled behind that write under the writer mutex
pub static ST_BUFREAD: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
static ST_GLOB_CONV: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.117 diagnostics: canon-cache hit/miss split + rebuild ns — the cold
// read profile showed 95k conversion calls for ~2k unique members; these
// name the share that rebuilt instead of hit.
pub static ST_GLOB_HIT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// v0.9.125 TEMP scan diagnostics: the GLOB identity recompute split
pub static SCAN_CONV_NS: AtomicU64 = AtomicU64::new(0);
pub static SCAN_RE_NS: AtomicU64 = AtomicU64::new(0);
pub static SCAN_HASH_NS: AtomicU64 = AtomicU64::new(0);
pub static SCAN_CONV_N: AtomicU64 = AtomicU64::new(0);
// v0.9.128: batch LZ-gate telemetry — records where the whole-record raw
// LZMA2 tuned stream beat the zstd-19 fact (kind 0x0D minted).
pub static BATCH_LZ_WINS: AtomicU64 = AtomicU64::new(0);
// v0.9.135: the lc0 literal-coder gate telemetry — records where the lc0
// raw LZMA2 stream is the smallest of the three (kind 0x0E minted).
pub static BATCH_LC0_WINS: AtomicU64 = AtomicU64::new(0);
pub fn reset_scan_diag() {
    SCAN_CONV_NS.store(0, Ordering::Relaxed);
    SCAN_RE_NS.store(0, Ordering::Relaxed);
    SCAN_HASH_NS.store(0, Ordering::Relaxed);
    SCAN_CONV_N.store(0, Ordering::Relaxed);
    chunknbt::SCAN_RE_DEC.store(0, Ordering::Relaxed);
    chunknbt::SCAN_RE_VIEW.store(0, Ordering::Relaxed);
    chunknbt::SCAN_RE_ENC.store(0, Ordering::Relaxed);
}
pub static ST_GLOB_MISS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
static ST_SHIFT_RES: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// write path
pub static WST_SPLIT: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static WST_ENS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static WST_RECIPE: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// ensure decomposition (ensx): where the ensure stage ns actually goes
pub static ENSX_MAP: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_SLAB: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_TBLOB: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_TINL: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_PERB: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_DSMP: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_SBUILD: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_SCOMP: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
pub static ENSX_SAPPND: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
// MT lock census: cumulative ns spent INSIDE each exclusive section across
// ALL threads. In MT, cumulative-inside ~= serialized wall contributed by
// that section (threads cannot overlap inside an exclusive guard).
pub static MT_APPEND_NS: AtomicU64 = AtomicU64::new(0);
pub static MT_SLABINS_NS: AtomicU64 = AtomicU64::new(0);
pub static MT_BUMP_NS: AtomicU64 = AtomicU64::new(0);
pub static MT_DROP_NS: AtomicU64 = AtomicU64::new(0);
pub static MT_LASTW_NS: AtomicU64 = AtomicU64::new(0);
pub static MT_BLOBSR_NS: AtomicU64 = AtomicU64::new(0);

// v0.9.35: tests must NOT set CSAVES_FORCE_GLOB via std::env::set_var —
// the pack path resolves it into a OnceLock (setenv races the resolution
// and other tests' getenv reads; UB). The override is consulted only under
// cfg!(test), so release builds pay a single always-false branch.
pub static FORCE_GLOB_TEST: (AtomicBool, AtomicU64) = (AtomicBool::new(false), AtomicU64::new(0));
#[cfg(test)]
pub(crate) fn set_force_glob_for_tests(v: Option<bool>) {
    match v {
        Some(v) => {
            FORCE_GLOB_TEST.1.store(v as u64, Ordering::Relaxed);
            FORCE_GLOB_TEST.0.store(true, Ordering::Relaxed);
        }
        None => FORCE_GLOB_TEST.0.store(false, Ordering::Relaxed),
    }
}

pub fn mt_lock_census_json() -> String {
    format!(
        "{{append:{},slabins:{},bump:{},drop:{},lastw:{},blobsr:{}}}",
        MT_APPEND_NS.load(Ordering::Relaxed),
        MT_SLABINS_NS.load(Ordering::Relaxed),
        MT_BUMP_NS.load(Ordering::Relaxed),
        MT_DROP_NS.load(Ordering::Relaxed),
        MT_LASTW_NS.load(Ordering::Relaxed),
        MT_BLOBSR_NS.load(Ordering::Relaxed),
    )
}

pub fn mt_lock_census_reset() {
    for st in [&MT_APPEND_NS, &MT_SLABINS_NS, &MT_BUMP_NS, &MT_DROP_NS, &MT_LASTW_NS, &MT_BLOBSR_NS] {
        st.store(0, Ordering::Relaxed);
    }
}

pub fn write_stage_reset() {
    for st in [&WST_SPLIT, &WST_ENS, &WST_RECIPE, &ENSX_MAP, &ENSX_SLAB, &ENSX_TBLOB, &ENSX_TINL, &ENSX_PERB, &ENSX_DSMP, &ENSX_SBUILD, &ENSX_SCOMP, &ENSX_SAPPND] {
        st.0.store(0, Ordering::Relaxed);
        st.1.store(0, Ordering::Relaxed);
    }
}

/// ensx: ensure-stage decomposition (ns/call per block).
pub fn ensure_stage_json() -> String {
    let fmt = |name: &str, st: &(AtomicU64, AtomicU64)| {
        let (ns, n) = (st.0.load(Ordering::Relaxed), st.1.load(Ordering::Relaxed));
        format!("\"{}\":{{ns:{},n:{},per_call:{}}}", name, ns, n, if n > 0 { ns / n } else { 0 })
    };
    format!(
        "{{{},{},{},{},{},{},{},{},{}}}",
        fmt("slab", &ENSX_SLAB),
        fmt("map", &ENSX_MAP),
        fmt("tail_blob", &ENSX_TBLOB),
        fmt("tail_inline", &ENSX_TINL),
        fmt("per_blob", &ENSX_PERB),
        fmt("dict_sample", &ENSX_DSMP),
        fmt("slab_build", &ENSX_SBUILD),
        fmt("slab_comp", &ENSX_SCOMP),
        fmt("slab_append", &ENSX_SAPPND),
    )
}

/// Human/CI-readable stage snapshot: ns/call per stage.
pub fn read_stage_json() -> String {
    let fmt = |name: &str, st: &(AtomicU64, AtomicU64)| {
        let (ns, n) = (st.0.load(Ordering::Relaxed), st.1.load(Ordering::Relaxed));
        format!("\"{}\":{{ns:{},n:{},per_call:{}}}", name, ns, n, if n > 0 { ns / n } else { 0 })
    };
    format!(
        "{{{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}}}",
        fmt("recipe", &ST_RECIPE),
        fmt("tail", &ST_TAIL),
        fmt("tailc_hit", &ST_TAILC_HIT),
        fmt("tailc_miss", &ST_TAILC_MISS),
        fmt("resc_hit", &ST_RESC_HIT),
        fmt("resc_miss", &ST_RESC_MISS),
        fmt("tail_pread", &ST_TAIL_PREAD),
        fmt("tail_dec", &ST_TAIL_DEC),
        fmt("tail_put", &ST_TAIL_PUT),
        fmt("sectload", &ST_SECTLOAD),
        fmt("join_fused", &ST_JOIN_FUSED),
        fmt("join_legacy", &ST_JOIN_LEGACY),
        fmt("fastnbt_parse", &ST_PARSE),
        fmt("slab_hit", &ST_SLAB_HIT),
        fmt("slab_miss", &ST_SLAB_MISS),
        fmt("decomp", &ST_DECOMP),
        fmt("glob_conv", &ST_GLOB_CONV),
        fmt("glob_hit", &ST_GLOB_HIT),
        fmt("glob_miss", &ST_GLOB_MISS),
        fmt("grb_pre", &chunknbt::ST_GRB_PRE),
        fmt("grb_sort", &chunknbt::ST_GRB_SORT),
        fmt("grb_scan", &chunknbt::ST_GRB_SCAN),
        fmt("grb_mat", &chunknbt::ST_GRB_MAT),
        fmt("shift_res", &ST_SHIFT_RES),
    )
}

pub fn write_stage_json() -> String {
    let fmt = |name: &str, st: &(AtomicU64, AtomicU64)| {
        let (ns, n) = (st.0.load(Ordering::Relaxed), st.1.load(Ordering::Relaxed));
        format!("\"{}\":{{ns:{},n:{},per_call:{}}}", name, ns, n, if n > 0 { ns / n } else { 0 })
    };
    format!(
        "{{{},{},{}}}",
        fmt("split_parse_encode", &WST_SPLIT),
        fmt("ensure_blobs", &WST_ENS),
        fmt("recipe_batch", &WST_RECIPE),
    )
}

pub fn read_stage_reset() {
    for st in [&ST_RECIPE, &ST_TAIL, &ST_TAILC_HIT, &ST_TAILC_MISS, &ST_RESC_HIT, &ST_RESC_MISS, &ST_TAIL_PREAD, &ST_TAIL_DEC, &ST_TAIL_PUT, &ST_SECTLOAD, &ST_JOIN_FUSED, &ST_JOIN_LEGACY, &ST_PARSE, &ST_SLAB_HIT, &ST_SLAB_MISS, &ST_DECOMP, &ST_GLOB_CONV, &ST_GLOB_HIT, &ST_GLOB_MISS, &ST_SHIFT_RES] {
        st.0.store(0, Ordering::Relaxed);
        st.1.store(0, Ordering::Relaxed);
    }
    for st in [&chunknbt::ST_GRB_PRE, &chunknbt::ST_GRB_SORT, &chunknbt::ST_GRB_SCAN, &chunknbt::ST_GRB_MAT] {
        st.0.store(0, Ordering::Relaxed);
        st.1.store(0, Ordering::Relaxed);
    }
}

// --------------------------------------------------------------- store ----

/// Result of a batched section load: owned decompressed buffers plus per-
/// section (buffer index, start, end) references into them.
struct LoadedSections {
    keep: Vec<Arc<Vec<u8>>>,
    refs: Vec<(usize, u32, u32)>,
}

pub struct Store {
    uid: u64,
    /// Exclusive flock on `<dir>/lock` — refuses a second live opener of the
    /// same store (concurrent scan+truncate from a second process destroys
    /// the container).
    _lock: Option<File>,
    dir: PathBuf,
    cfg: Cfg,
    segs: RwLock<HashMap<u32, Arc<Seg>>>,
    blobs: RwLock<HashMap<Hash, BlobLoc, RawBuild>>,
    ids: RwLock<HashMap<u32, Hash, RawBuild>>,
    chunks: RwLock<HashMap<u64, (u32, u64, u32)>>,
    /// Interned recipe key names (mode 5); persisted as kind-6 records.
    keys_tab: RwLock<Vec<String>>,
    /// On-disk kind-6 record count per key name (a key whose last record
    /// would die with a compacted segment is re-recorded first).
    key_refcnt: RwLock<HashMap<String, u32>>,
    /// Pending chunk recipes batched into one kind-7 record (saves the
    /// 8-byte record frame + 2 header bytes per chunk). Read-your-writes is
    /// served from the pending map until the batch is flushed.
    recipe_batch: Mutex<RecipeBatch>,
    /// Index into COMPRESSED kind-9 recipe batches. The chunks map stores
    /// len=BATCHED for these keys; (record body off, stream off, entry len)
    /// lives here. Rebuilt by scan on reopen.
    batch_idx: Mutex<HashMap<u64, (u64, u32, u32)>>,
    /// active append state — v0.9.71: `buf` is handed to the flusher thread
    /// at BUF_CAP; no disk write ever runs under this mutex
    writer: Mutex<Option<Writer>>,
    /// the flusher queue + thread control (see FlushCtl)
    flush_ctl: Arc<FlushCtl>,
    /// the batch handoff queue + thread control (see BatchCtl)
    batch_ctl: Arc<BatchCtl>,
    next_seg: AtomicU64,
    next_blob_id: AtomicU64,
    dicts: RwLock<HashMap<u8, Arc<Vec<u8>>>>,
    slab_cache: Mutex<SlabCache>,
    canon_cache: Mutex<CanonCache>,
    /// v0.9.77: decompressed tail/small-blob cache, keyed by content hash —
    /// the slab cache covers slab frames, but single (non-slab) blobs —
    /// chunk tails (block entities), whole-mode payloads, small fields —
    /// decompressed on EVERY read before this (stages-warm: tail 33.7 us x
    /// 3858 = 130 ms = 22% of the warm read wall). Blob bytes are
    /// immutable (content-addressed) and zstd dictionaries are content-
    /// pinned, so the decoded form is a pure function of the hash.
    tail_cache: Mutex<CanonCache>,
    /// v0.9.82: warm result cache — decoded payloads stamped by recipe loc
    res_cache: Mutex<ResCache>,
    cur_dict: AtomicU8,
    next_dict_ver: AtomicU8,
    /// v0.9.107: per-dict-version reference counts from RECIPE INSTANCES
    /// whose tail rode Tail::Inline{dict} — the compressed bytes live inside
    /// recipe wires (pending entries, batch records, kind-2/3 records),
    /// invisible to the blobs map. This is the accounting that makes dict
    /// FILE deletion structurally safe: the 11,819-missing bigworld loss
    /// (see gc_dicts) came from deleting a file that inline tails still
    /// referenced; now that state is observable. Bumped at write time
    /// (bump_recipe_refs), dropped at every retire, rebuilt by the reopen
    /// ref sweep.
    dict_refs: Mutex<HashMap<u8, u64>>,
    /// v0.9.30: content-hash bucket representatives for dictionary
    /// training. The old Vec pool froze at the first 2*dict_train
    /// arrivals — which payloads arrive first depends on fs::read_dir
    /// order (bench) or player spawn direction (production), and a
    /// uniform startup region then starves the trainer into a degenerate
    /// dictionary (measured 1662-7773 B installs vs 83-100 KB from the
    /// same corpora with full coverage). Buckets key on the FULL 64-bit
    /// content hash; each keeps its LARGEST member (arrival-independent).
    /// Training iterates bucket representatives in hash order —
    /// deterministic given the sample content set.
    dict_samples: Mutex<HashMap<u64, Vec<u8>>>,
    dict_enabled: AtomicBool,
    /// bucket count at the last successful training; retrain only after
    /// +25% coverage growth (same content would retrain an identical dict)
    dict_last_train_n: AtomicUsize,
    /// new-or-grown buckets since the last training — a generation of
    /// fresh material (>= dict_train/4) also authorizes a retrain
    dict_fresh: AtomicUsize,

    pub writes: AtomicU64,
    pub reads: AtomicU64,
    /// v0.9.66: ms-timestamp of the last SERVED read — the maintenance
    /// thread defers pack steps while the live path is actively fetching
    /// (a pack step steals 50-300 ms of CPU on small hosts and the fetch
    /// meters pay for it in outliers).
    last_read_ms: AtomicU64,
    /// v0.9.66: ms-timestamp of the last maintenance pack step — the
    /// starvation cap that keeps deferred compaction from never running.
    last_pack_ms: AtomicU64,
    pub dedup_hits: AtomicU64,
    /// per-store write-skip count: the global ST_WRITE_SKIP is shared by
    /// every Store in the process, so parallel tests cannot assert on it
    pub write_skips: AtomicU64,
    /// v0.9.50: live writes that SUPERSEDED a pristine regeneration
    /// contract on this store (the flip-on-mismatch event — the write's
    /// content matched neither the raw nor the strip-canonical legend).
    /// Per-store (race-free) face of the §12 operator surface "the flip
    /// events themselves": a flip is a chunk the server actually changed
    /// beyond the absorbed class, i.e. exactly what the elision chose not
    /// to risk. Surfaced in stats_json as pristine.flips. Process-lifetime
    /// (RAM) counter, like write_skips.
    pub pristine_flips: AtomicU64,
    /// v0.9.52: region-granular pristine asserts (one 136 B record per
    /// region instead of 1024 per-chunk legends). Key = region pair packed
    /// as ((rx as u64) << 32) | (rz as u32 as u64); value = the 1024-bit
    /// presence bitmap (bit i = region-file slot i: i>>5 = lz, i&31 = lx).
    /// Persisted in `pristine-regions.bin` (tmp+rename, same scheme as the
    /// states registry) — deliberately OUTSIDE the segment/recipe system:
    /// region keys share the u64 space with chunk keys, so a recipe-batch
    /// entry could collide with a real chunk key; a side file cannot.
    pristine_regions: RwLock<HashMap<u64, [u64; 16]>>,
    /// v0.9.133: the registered regeneration source for the auto-regen
    /// serve fallback (Cfg::autoregen). Pluggable — the engine does not
    /// hardcode a generator; callers wire one explicitly. `None` (default)
    /// = the fallback is inert even when the flag is on.
    autoregen_src:
        RwLock<Option<std::sync::Arc<dyn Fn(u64) -> Option<Vec<u8>> + Send + Sync>>>,
    pub disk_written: AtomicU64,
    pub logical_bytes: AtomicU64,
    /// Whole-mode stores (entities/POI) hold raw NBT payloads whose repeated
    /// strings benefit from the shared dictionary in slab streams; section
    /// stores hold canonical CSEC bytes where the dict only dilutes matches.
    whole_mode: AtomicBool,
    /// v0.9.53 POI-store elision (opt-in, poi stores only). The points-of-
    /// interest store is a DERIVED index, not primary world data: on chunk
    /// load vanilla re-derives POIs from the chunk's block states
    /// (PoiManager.checkConsistencyWithBlocks / Yarn initForPalette;
    /// Moonrise redirects the same call), so persisting poi bytes buys
    /// nothing across restarts. With the flag on, whole-mode writes are
    /// ACKed and held ONLY in a bounded volatile scratchpad (read-your-
    /// writes within the session, never on disk); after a reopen the
    /// payloads are gone and vanilla rebuilds from block states — the
    /// exact semantics of a missing poi file. Entities are NOT
    /// regenerable (mob spawn randomness) and never elide.
    poi_elide: AtomicBool,
    /// The session scratchpad itself: key -> last written poi payload.
    /// Bounded by `elide_cap` bytes (LRU by last write); payloads above
    /// the cap are ACKed and dropped entirely (regenerable either way).
    elide_map: Mutex<HashMap<u64, Vec<u8>>>,
    /// Insertion/rewrite order for the LRU eviction.
    elide_order: Mutex<VecDeque<u64>>,
    /// Current scratchpad RAM footprint (kept == sum of map values).
    elide_ram: AtomicU64,
    /// Scratchpad byte cap (env CSAVES_POI_ELIDE_CAP, default 64 MiB).
    elide_cap: AtomicU64,
    /// §12-style telemetry: writes/bytes ACKed by the elision (never stored).
    pub elide_writes: AtomicU64,
    pub elide_bytes: AtomicU64,
    /// Set when a pack (slab + cold tier) pass was explicitly requested
    /// (e.g. right after an Anvil import).
    pack_requested: AtomicBool,
    /// disk_bytes() watermark at the last completed pack pass.
    pack_watermark: AtomicU64,
    /// Content hash of the last successful write_chunk per key: Paper
    /// autosaves re-serialize UNCHANGED chunks every cycle; Anvil pays a
    /// full inflate+deflate for each, we return O(1) when the payload hash
    /// matches. Bounded by unique keys ever written (~24 B/chunk).
    last_written: Mutex<HashMap<u64, Hash>>,
    /// Parsed blob-hash sets per batched recipe location, for the
    /// chunk_intact probe: decompressing a 192 KiB batch record per skip
    /// check thrashes the 32 MiB slab cache on large worlds (each miss is a
    /// full z6 decompress); the parsed hash set turns the probe into map
    /// lookups. Cap-cleared (entries are content-derived: blob ids are
    /// monotonic and segments append-only, so a parsed set never goes stale
    /// short of data loss — which the membership check itself detects).
    probe_cache: Mutex<HashMap<(u32, u64, u32, u32), Arc<Vec<Hash>>>>,
    /// Global block-state registry for the 0xCB GLOB slab form (jj_exp5:
    /// x2.16 on the like-for-like dense content of the vanilla-terrain
    /// bigworld). Append-only, monotonic gids; persisted in states-1.bin
    /// BEFORE any slab that introduced new states lands on disk (a missing
    /// registry entry after a crash would misresolve gids silently).
    glob_reg: Mutex<chunknbt::StateRegistry>,
    reg_dirty: AtomicBool,
}

impl Store {
    /// DIAGNOSTIC: a clone of the persisted GLOB state registry (probe
    /// access for identity-derivation experiments).
    pub fn glob_reg_snapshot(&self) -> chunknbt::StateRegistry {
        self.glob_reg.lock().clone()
    }
}

impl Drop for Store {
    /// v0.9.70: a graceful close is durable. Live reads no longer flush the
    /// append buffer (they read through it), so without this Drop the only
    /// thing pushing buffered records to the OS was an explicit sync() —
    /// and the old accidental durability (any writer-segment READ flushed
    /// as a side effect) is gone. delete_and_dedup's reopen caught the
    /// regression: a store dropped without sync() lost its buffered tail.
    /// v0.9.71: the drop also drains the flusher thread and stamps stop —
    /// the thread owns nothing but its FlushCtl, so it neither leaks the
    /// store nor touches a closed dir after this point. No fsync — crash
    /// durability stays sync()'s job (Paper syncs every save cycle; the
    /// final sync precedes shutdown).
    /// v0.9.72: the batcher CANNOT commit during a drop (Weak::upgrade
    /// fails — the strong count is already 0 inside Drop::drop). Stop it
    /// first, wait for `exited` (it restores any job it had taken), then
    /// drain the batch queue INLINE on this thread — FIFO preserved, no
    /// concurrency.
    fn drop(&mut self) {
        self.flush_recipe_batch_async();
        self.batch_ctl.stop.store(true, Ordering::Release);
        self.batch_ctl.cv.notify_all();
        {
            let mut q = self.batch_ctl.q.lock();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !self.batch_ctl.exited.load(Ordering::Acquire) {
                if std::time::Instant::now() > deadline {
                    eprintln!("[c-saves] batcher exit wait stuck — draining inline anyway");
                    break;
                }
                self.batch_ctl.cv.wait_while_for(
                    &mut q,
                    |_| !self.batch_ctl.exited.load(Ordering::Acquire),
                    std::time::Duration::from_secs(1),
                );
            }
            // the batcher is gone: drain inline, FIFO
            for job in q.drain(..) {
                if let Err(e) = self.commit_batch_job(&job) {
                    eprintln!("[c-saves] drop: batch commit failed ({e}) — data stays pending");
                    break;
                }
            }
        }
        self.flush_writer();
        self.flush_ctl.stop.store(true, Ordering::Release);
        self.flush_ctl.cv.notify_all();
        self.batch_ctl.cv.notify_all();
        // v0.9.107: the close-time dict prune. After the batcher drain and
        // the writer flush there are no concurrent writers (Drop owns the
        // store), so the refcounts are final: a dict version with zero
        // recipe references (dict_refs) and zero blob references
        // (dict_id columns) — INCLUDING the current training target — is
        // pure dead weight in the shipped container (measured 18.6 KB of a
        // 289.6 KB Tectonic drain; the JJ dict can reach ~112 KiB). The
        // live path keeps cur alive (gc_dicts' v != cur guard — a concurrent
        // hot write could fetch the dict before an unlink and mint a
        // dangling blob reference), but a CLOSE has no such window: the
        // next open re-trains on demand and the hot tier falls back to
        // dict-less zstd until then. CSAVES_DICT_GC=0 disables this too.
        if std::env::var("CSAVES_DICT_GC").as_deref() != Ok("0") {
            let used: std::collections::HashSet<u8> =
                self.blobs.read().values().map(|l| l.dict_id).collect();
            let dead: Vec<u8> = {
                let refs = self.dict_refs.lock();
                let mut dicts = self.dicts.write();
                let dead: Vec<u8> = dicts
                    .keys()
                    .copied()
                    .filter(|v| !used.contains(v) && refs.get(v).copied().unwrap_or(0) == 0)
                    .collect();
                for v in &dead {
                    dicts.remove(v);
                }
                dead
            };
            for v in dead {
                let _ = fs::remove_file(self.dict_dir().join(format!("dict-{v}.bin")));
            }
        }
    }
}

/// Hashless stamp families (row format has no 16 B hash column).
fn slab_stamp_hashless(stamp: u8) -> bool {
    matches!(
        stamp,
        SLAB_CODEC_LZMA2_NH
            | SLAB_CODEC_LZMA2_MT_NH
            | SLAB_CODEC_ZSTD_NH
            | SLAB_CODEC_LZMA2_GNH
            | SLAB_CODEC_LZMA2_GMT_NH
            | SLAB_CODEC_ZSTD_GNH
    )
}

/// Content-derived member class for the diagnostic walks (slab-only view;
/// the same bytes the identity recompute dispatches on).
fn slab_member_class(body: &[u8]) -> String {
    match body.first().copied().unwrap_or(0) {
        0xC7 => "csec3".into(),
        0xC8 | 0xC9 => {
            // v4: [magic][f1][f2][f3?][y]; data form from f2 order bits 4/5
            // (bs) — dense (0), rle (1/3), rle-transposed (2). 0xC9 =
            // shift-ref family. Light collapse bits: skylight uni=f1 bit4,
            // skylight all-0=f1 bit5, blocklight uni=f1 bit0, blocklight
            // all-0=f3 bit0 (v4).
            let f1 = body.get(1).copied().unwrap_or(0);
            let f2 = body.get(2).copied().unwrap_or(0);
            let f3 = if body.first() == Some(&0xC8) {
                body.get(3).copied().unwrap_or(0)
            } else {
                0
            };
            let mut cl = String::new();
            if f1 & 0x10 != 0 || f1 & 0x20 != 0 {
                cl.push_str("+sk");
            }
            if f1 & 0x01 != 0 || f3 & 0x01 != 0 {
                cl.push_str("+bl");
            }
            if body.first() == Some(&0xC9) {
                "shift".to_string() + &cl
            } else {
                let base = match (f2 >> 4) & 3 {
                    0 => "c4_dense",
                    2 => "c4_rleT",
                    _ => "c4_rle",
                };
                base.to_string() + &cl
            }
        }
        0xCB => "glob_g0".into(), // legacy wire: raw u8 stream
        0xCC => {
            // [0xCC][f1][f2c][f3][y][gform][payload] — gform at index 5
            let gf = body.get(5).copied().unwrap_or(0);
            format!("glob_g{gf}")
        }
        0x0A => "tail_nbt".into(),
        _ => "other".into(),
    }
}

/// One on-disk slab walked to member level (diagnostics only).
struct SlabMemberWalk {
    seg: u32,
    off: u64,
    stamp: u8,
    comp_len: usize,
    raw_total: u32,
    n: usize,
    /// real bytes the entry-table rows consumed (varints + hash columns)
    table_len: usize,
    failed: bool,
    members: Vec<(String, Vec<u8>)>, // (class, body)
    /// per-member stored identity hash (hashed stamps only; 0 for
    /// hashless rows and when the column is absent)
    hashes: Vec<u128>,
}

impl Store {
    pub fn open(dir: &Path, dict_enabled: bool) -> std::io::Result<Arc<Store>> {
        Self::open_cfg(dir, dict_enabled, Cfg::from_env())
    }

    pub fn open_cfg(dir: &Path, dict_enabled: bool, cfg: Cfg) -> std::io::Result<Arc<Store>> {
        fs::create_dir_all(dir)?;
        static NEXT_UID: AtomicU64 = AtomicU64::new(1);
        let lock = take_flock(dir)?;
        let st = Arc::new(Store {
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            _lock: lock,
            dir: dir.to_path_buf(),
            cfg,
            segs: RwLock::new(HashMap::new()),
            blobs: RwLock::new(HashMap::with_hasher(RawBuild)),
            ids: RwLock::new(HashMap::with_hasher(RawBuild)),
            chunks: RwLock::new(HashMap::new()),
            keys_tab: RwLock::new(Vec::new()),
            key_refcnt: RwLock::new(HashMap::new()),
            recipe_batch: Mutex::new(RecipeBatch::default()),
            batch_idx: Mutex::new(HashMap::new()),
            writer: Mutex::new(None),
            flush_ctl: Arc::new(FlushCtl::new()),
            batch_ctl: Arc::new(BatchCtl::new()),
            slab_cache: Mutex::new(SlabCache::new(32 * 1024 * 1024)),
            canon_cache: Mutex::new(CanonCache::new(16 * 1024 * 1024)),
            tail_cache: Mutex::new(CanonCache::new(16 * 1024 * 1024)),
            // v0.9.82: 64 MiB — the speed-bench corpus alone cycles 24.6 MB
            // of chunk payloads; a 16 MiB cap thrashed (resc_hit=0, the
            // put+clone overhead made warm reads SLOWER). 64 MiB holds a
            // full server view-distance hot set (~1900 chunks); 0 disables.
            res_cache: Mutex::new(ResCache::new(env_parse("CSAVES_RESULT_CACHE", 64 * 1024 * 1024))),
            next_seg: AtomicU64::new(0),
            next_blob_id: AtomicU64::new(1),
            dicts: RwLock::new(HashMap::new()),
            cur_dict: AtomicU8::new(0),
            next_dict_ver: AtomicU8::new(1),
            dict_refs: Mutex::new(HashMap::new()),
            dict_samples: Mutex::new(HashMap::new()),
            dict_enabled: AtomicBool::new(dict_enabled),
            dict_last_train_n: AtomicUsize::new(0),
            dict_fresh: AtomicUsize::new(0),
            writes: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            last_read_ms: AtomicU64::new(0),
            last_pack_ms: AtomicU64::new(0),
            dedup_hits: AtomicU64::new(0),
            write_skips: AtomicU64::new(0),
            pristine_flips: AtomicU64::new(0),
            pristine_regions: RwLock::new(HashMap::new()),
            autoregen_src: RwLock::new(None),
            disk_written: AtomicU64::new(0),
            logical_bytes: AtomicU64::new(0),
            whole_mode: AtomicBool::new(false),
            poi_elide: AtomicBool::new(false),
            elide_map: Mutex::new(HashMap::new()),
            elide_order: Mutex::new(VecDeque::new()),
            elide_ram: AtomicU64::new(0),
            elide_cap: AtomicU64::new(env_parse("CSAVES_POI_ELIDE_CAP", 64 * 1024 * 1024)),
            elide_writes: AtomicU64::new(0),
            elide_bytes: AtomicU64::new(0),
            pack_requested: AtomicBool::new(false),
            pack_watermark: AtomicU64::new(0),
            last_written: Mutex::new(HashMap::new()),
            probe_cache: Mutex::new(HashMap::new()),
            glob_reg: Mutex::new(chunknbt::StateRegistry::new()),
            reg_dirty: AtomicBool::new(false),
        });
        *st.slab_cache.lock() = SlabCache::new(st.cfg.slab_cache);
        *st.canon_cache.lock() = CanonCache::new(st.cfg.canon_cache);
        *st.tail_cache.lock() = CanonCache::new(st.cfg.tail_cache);
        st.load_dicts()?;
        st.load_glob_reg();
        st.scan()?;
        st.load_pristine_regions();
        // attach diagnostics: the CI paper gate keys off served reads; a
        // served=0 red run must show WHERE the recovered state went
        if std::env::var("CSAVES_ATTACH_DIAG").map(|v| v == "1").unwrap_or(false) {
            eprintln!(
                "[c-saves] diag: dir={} chunks={} batched={} batch_idx={} blobs={} pristine_regions={} segs={}",
                st.dir.display(),
                st.chunks.read().len(),
                st.chunks.read().values().filter(|v| v.2 == BATCHED).count(),
                st.batch_idx.lock().len(),
                st.blobs.read().len(),
                st.pristine_regions.read().len(),
                st.segs.read().len()
            );
        }
        // attach diagnostics: the CI paper gate keys off served reads; a
        // served=0 red run must show WHERE the recovered state went
        if std::env::var("CSAVES_ATTACH_DIAG").map(|v| v == "1").unwrap_or(false) {
            eprintln!(
                "[c-saves] diag: dir={} chunks={} batched={} batch_idx={} blobs={} pristine_regions={} segs={}",
                st.dir.display(),
                st.chunks.read().len(),
                st.chunks.read().values().filter(|v| v.2 == BATCHED).count(),
                st.batch_idx.lock().len(),
                st.blobs.read().len(),
                st.pristine_regions.read().len(),
                st.segs.read().len()
            );
        }
        // v0.9.71/72: the flusher + batcher threads — one per store, owning
        // only their control blocks (the batcher holds a Weak — never keeps
        // the store alive; Drop drains first, then stops it)
        {
            let ctl = st.flush_ctl.clone();
            if std::thread::Builder::new()
                .name("csaves-flush".into())
                .spawn(move || flusher_loop(ctl))
                .is_err()
            {
                eprintln!("[c-saves] flusher thread spawn failed — aborting open");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "flusher thread spawn failed",
                ));
            }
            let bctl = st.batch_ctl.clone();
            let weak = Arc::downgrade(&st);
            if std::thread::Builder::new()
                .name("csaves-batch".into())
                .spawn(move || batcher_loop(weak, bctl))
                .is_err()
            {
                eprintln!("[c-saves] batcher thread spawn failed — aborting open");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "batcher thread spawn failed",
                ));
            }
        }
        Ok(st)
    }

    // ---- global state registry (0xCB GLOB slabs) ----

    fn states_path(&self) -> PathBuf {
        self.dir.join("states-1.bin")
    }

    fn load_glob_reg(&self) {
        let Ok(bytes) = fs::read(self.states_path()) else { return };
        match chunknbt::StateRegistry::decode_container(&bytes) {
            Some(r) => *self.glob_reg.lock() = r,
            None => eprintln!("[c-saves] states-1.bin unparseable — starting an empty registry (old GLOB slabs would misresolve; re-import needed)"),
        }
    }

    /// Persist the registry atomically (tmp + rename). Called BEFORE any
    /// slab that introduced new gids is appended, and on sync/seal.
    fn persist_glob_reg(&self) -> std::io::Result<()> {
        // v0.9.107: the container picks the smaller of raw GSV1 / GSV2
        // zstd-19 (real registries are repetitive state-name strings — JJ
        // 15.5 KB raw -> ~3 KB); tiny registries stay raw, old files parse
        // forever (the magic dispatches).
        let bytes = self.glob_reg.lock().encode_container();
        let tmp = self.dir.join("states-1.tmp");
        {
            use std::io::Write as _;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_data()?;
        }
        fs::rename(&tmp, self.states_path())
    }

    // ---- v0.9.52 region-granular pristine asserts ----

    fn regions_path(&self) -> PathBuf {
        self.dir.join("pristine-regions.bin")
    }

    /// Region-pair key: ((rx as u64) << 32) | (rz as u32 as u64). This key
    /// lives OUTSIDE the per-key recipe maps (where it would collide with
    /// real chunk keys) — only the side file + this RAM map carry it.
    fn region_key(rx: i32, rz: i32) -> u64 {
        ((rx as u64) << 32) | (rz as u64 & 0xffff_ffff)
    }

    /// The region pair + slot index of a chunk key: slot i = (lz << 5) | lx
    /// with lx = cx & 31, lz = cz & 31 — exactly the region-file slot order
    /// the Anvil import walks.
    fn region_slot_of(key: u64) -> (u64, usize) {
        let cx = (key >> 32) as i32;
        let cz = key as u32 as i32;
        let rk = Self::region_key(cx >> 5, cz >> 5);
        let slot = (((cz & 31) << 5) | (cx & 31)) as usize;
        (rk, slot)
    }

    fn region_enabled(&self) -> bool {
        self.cfg.pristine && self.cfg.pristine_import && self.cfg.pristine_region
    }

    /// Is this chunk key covered by a region assert (the slot bit is set)?
    /// Pure RAM lookup; storage/pending state is the caller's concern.
    fn region_assert_has(&self, key: u64) -> bool {
        if !self.cfg.pristine_region || self.pristine_regions.read().is_empty() {
            return false;
        }
        let (rk, slot) = Self::region_slot_of(key);
        match self.pristine_regions.read().get(&rk) {
            Some(bits) => bits[slot / 64] >> (slot % 64) & 1 == 1,
            None => false,
        }
    }

    pub fn pristine_region_count(&self) -> usize {
        self.pristine_regions.read().len()
    }

    /// v0.9.52: record a region-granular pristine assert after a region
    /// file import. `slots` = the region-file slot indices whose chunks
    /// were contracted by this import (first-ever writes of an
    /// operator-asserted pure-worldgen region). One 136 B record replaces
    /// the per-chunk legends of the whole slot set; the write path will
    /// store ANY later write of a covered key honestly (no legend to
    /// verify against).
    pub fn pristine_region_assert(&self, rx: i32, rz: i32, slots: &[usize]) -> Result<(), String> {
        if !self.region_enabled() {
            return Err("region asserts require pristine + pristine_import + pristine_region".into());
        }
        let mut bits = [0u64; 16];
        for &s in slots {
            if s >= 1024 {
                return Err(format!("slot {s} out of region range"));
            }
            bits[s / 64] |= 1u64 << (s % 64);
        }
        let rk = Self::region_key(rx, rz);
        self.pristine_regions.write().insert(rk, bits);
        if let Err(e) = self.persist_pristine_regions() {
            self.pristine_regions.write().remove(&rk);
            return Err(format!("persist region assert: {e}"));
        }
        Ok(())
    }

    fn persist_pristine_regions(&self) -> std::io::Result<()> {
        let map = self.pristine_regions.read();
        let mut bytes = Vec::with_capacity(map.len() * 136);
        for (&rk, bits) in map.iter() {
            bytes.extend_from_slice(&rk.to_le_bytes());
            for w in bits {
                bytes.extend_from_slice(&w.to_le_bytes());
            }
        }
        drop(map);
        let tmp = self.dir.join("pristine-regions.tmp");
        {
            use std::io::Write as _;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_data()?;
        }
        fs::rename(&tmp, self.regions_path())
    }

    fn load_pristine_regions(&self) {
        let Ok(bytes) = fs::read(self.regions_path()) else { return };
        const REC: usize = 8 + 128;
        let mut p = 0usize;
        {
            let mut map = self.pristine_regions.write();
            while p + REC <= bytes.len() {
                let rk = u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap());
                let mut bits = [0u64; 16];
                for (i, w) in bits.iter_mut().enumerate() {
                    *w = u64::from_le_bytes(bytes[p + 8 + i * 8..p + 16 + i * 8].try_into().unwrap());
                }
                map.insert(rk, bits);
                p += REC;
            }
        }
        if p != bytes.len() {
            eprintln!(
                "[c-saves] pristine-regions.bin truncated at {p}/{} — ignoring the torn tail",
                bytes.len()
            );
        }
        let n = self.pristine_regions.read().len();
        if n > 0 {
            eprintln!("[c-saves] loaded {n} pristine region assert(s)");
        }
    }

    /// v0.9.52 tooling/anvil hook: is the region-assert tier active?
    pub fn pristine_region_enabled(&self) -> bool {
        self.region_enabled()
    }

    /// Number of slabs stored in the 0xCB GLOB form (probe/statistic).
    pub fn glob_slab_count() -> u64 {
        ST_GLOB_SLABS.load(Ordering::Relaxed)
    }

    /// GLOB conversion admission: section stores only (whole-mode payloads
    /// are not CSEC sections) and a registry small enough for the 1-byte
    /// gid stream. ON by default: the jj_exp5 entropy measurements put the
    /// global-id form at x2.16 on vanilla-terrain dense streams, and the
    /// natural per-slab size choice measured x2.99 -> x3.08 on the real JJ
    /// corpus. The former natural-choice corruption was the glob_to_section
    /// palette-order divergence (shift-ref permutations against rebuilt
    /// targets) — fixed and CI-regressed by
    /// glob_rebuild_keeps_shiftref_target_order. CSAVES_GLOB=0 opts out
    /// (emergency switch / A-B benches).
    fn glob_enabled(&self) -> bool {
        !self.whole_mode.load(Ordering::Relaxed)
            && std::env::var("CSAVES_GLOB").as_deref() != Ok("0")
    }

    // ---- dictionaries ----

    fn dict_dir(&self) -> PathBuf {
        self.dir.join("dicts")
    }

    fn load_dicts(&self) -> std::io::Result<()> {
        let ddir = self.dict_dir();
        fs::create_dir_all(&ddir)?;
        // migrate legacy dict.bin -> dicts/dict-1.bin
        let legacy = self.dir.join("dict.bin");
        if legacy.exists() && !ddir.join("dict-1.bin").exists() {
            let _ = fs::rename(&legacy, ddir.join("dict-1.bin"));
        }
        let mut vers = Vec::new();
        for e in fs::read_dir(&ddir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix("dict-").and_then(|r| r.strip_suffix(".bin")) {
                if let Ok(v) = rest.parse::<u8>() {
                    vers.push(v);
                }
            }
        }
        vers.sort_unstable();
        let mut dicts = self.dicts.write();
        let mut maxv = 0u8;
        for v in vers {
            if let Ok(d) = fs::read(ddir.join(format!("dict-{v}.bin"))) {
                if d.len() >= 512 {
                    maxv = maxv.max(v);
                    dicts.insert(v, Arc::new(d));
                }
            }
        }
        if maxv > 0 {
            self.cur_dict.store(maxv, Ordering::Relaxed);
            self.next_dict_ver.store(maxv.saturating_add(1), Ordering::Relaxed);
        }
        Ok(())
    }

    fn current_dict(&self) -> Option<(u8, Arc<Vec<u8>>)> {
        let v = self.cur_dict.load(Ordering::Relaxed);
        if v == 0 {
            return None;
        }
        let d = self.dicts.read().get(&v)?.clone();
        Some((v, d))
    }

    /// Collect a raw payload as dictionary-training material.
    /// v0.9.30: content-hash bucket reservoir. Every raw lands in its
    /// full-64-bit-hash bucket; identical content collapses into ONE
    /// bucket, so uniform sections cannot flood the pool and tiny RLE
    /// forms of homogeneous columns are admitted like any other raw (the
    /// old Vec pool counted raw ARRIVALS, which is why homogeneous
    /// regions could starve it). Each
    /// bucket keeps its LARGEST member (arrival-independent), so the
    /// pool converges to a content-determined representative set as the
    /// store fills, instead of freezing on whichever 400 payloads
    /// happened to arrive first (the old behavior trained 1662-7773 B
    /// degenerate dictionaries on this corpus after a sandbox recycle,
    /// vs 83-100 KB from full coverage).
    fn dict_sample(&self, raw: &[u8]) {
        if !self.dict_enabled.load(Ordering::Relaxed) {
            return;
        }
        let n = raw.len().min(16 * 1024);
        // hash the TRUNCATED bytes (what gets stored/trained): the bucket
        // key then depends only on the trained representation, and the
        // train-time hash-order iteration reproduces the offline-measured
        // order (83 KB dict vs 49 KB when hashing the untruncated raw).
        // v0.9.40: xxh3_64 replaces SipHash — DefaultHasher ran ~1.5 GB/s,
        // which was the entire 17.6 us/frame dict_sample cost; xxh3 covers
        // the same truncated bytes at an order of magnitude more. Bucket
        // keys shift (dict content moves within its determinism contract:
        // same content set -> same dict); member raws, enc_fp and the
        // drained container are untouched.
        let h = xxhash_rust::xxh3::xxh3_64(&raw[..n]);
        let mut s = self.dict_samples.lock();
        // memory bound: 16 x dict_train buckets (~13 MB typical, 51 MB
        // worst case at 16 KiB samples). Beyond the cap the set is frozen:
        // any 3200-bucket representative subset is far more coverage than
        // the old 400-arrival pool ever had.
        if s.len() >= self.cfg.dict_train.max(1) * 16 && !s.contains_key(&h) {
            return;
        }
        match s.entry(h) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(raw[..n].to_vec());
                self.dict_fresh.fetch_add(1, Ordering::Relaxed);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if raw.len() > e.get().len() {
                    e.insert(raw[..n].to_vec());
                    self.dict_fresh.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Train a fresh shared dictionary from collected samples (if enough).
    /// Called from the maintenance thread (NOT the write path — training
    /// costs CPU). Returns true when a new dictionary version was installed.
    ///
    /// v0.9.30: trains over ALL bucket representatives in ascending hash
    /// order — deterministic given the content set, no arrival dependence,
    /// no truncation to a lucky subset (offline study on the JJ stream:
    /// subset selections of 200 swung the dictionary 4.6-53 KB for the
    /// same material, while the full 982-sample hash-ordered stream gave
    /// a stable 83 KB). Retrains only after +25% bucket growth, since
    /// identical coverage would reproduce an identical dictionary.
    pub fn train_dict_if_needed(&self) -> bool {
        if !self.dict_enabled.load(Ordering::Relaxed) {
            return false;
        }
        // v0.9.41: stop at the 253 line — 0xFE is the LZMA2 slab sentinel
        // and must never be minted as a dict version (see SLAB_CODEC_LZMA2).
        if self.next_dict_ver.load(Ordering::Relaxed) >= 254 {
            return false; // version space exhausted
        }
        let refs: Vec<Vec<u8>> = {
            let s = self.dict_samples.lock();
            let n = s.len();
            if n < self.cfg.dict_train.max(1) {
                return false;
            }
            let last = self.dict_last_train_n.load(Ordering::Relaxed);
            let fresh = self.dict_fresh.load(Ordering::Relaxed);
            if last > 0
                && fresh * 4 < self.cfg.dict_train.max(1)
                && n * 4 < last * 5
            {
                // neither a fresh generation of material nor +25% total
                // coverage: the same content would retrain the same dict
                return false;
            }
            let mut keyed: Vec<(u64, &Vec<u8>)> =
                s.iter().map(|(k, v)| (*k, v)).collect();
            keyed.sort_by_key(|(k, _)| *k);
            // trainer-input bound: the COVER optimizer's time scales with
            // sample count x bytes (worse than linearly), and it runs
            // inside compact_step — on the pack wall. Cut the hash-ordered
            // (== uniform random w.r.t. content: the diversity the arrival
            // pool could never guarantee) prefix at dict_train/2 samples
            // and 256 KiB — measured 74 ms at 200x259 KiB vs ~25 ms for
            // the old arrival pool, which the drain wall cannot afford.
            // Deterministic given the bucket set.
            let mut acc = 0usize;
            let n_cap = 32.max(self.cfg.dict_train.max(2) / 8);
            let cut = keyed
                .iter()
                .take(n_cap)
                .position(|(_, v)| {
                    acc += v.len();
                    acc >= 256 * 1024
                })
                .map(|p| p + 1)
                .unwrap_or(n_cap);
            keyed.truncate(cut.max(32.min(keyed.len())));
            self.dict_last_train_n.store(n, Ordering::Relaxed);
            keyed.into_iter().map(|(_, v)| v.clone()).collect()
        };
        let ref_slices: Vec<&[u8]> = refs.iter().map(|v| v.as_slice()).collect();
        let in_bytes: usize = ref_slices.iter().map(|v| v.len()).sum();
        let tt = std::time::Instant::now();
        let Ok(d) = zstd::dict::from_samples(&ref_slices, self.cfg.dict_max) else {
            return false;
        };
        let train_ms = tt.elapsed().as_millis();
        if d.len() < 512 {
            return false;
        }
        let v = self.next_dict_ver.fetch_add(1, Ordering::Relaxed);
        let ddir = self.dict_dir();
        let _ = fs::create_dir_all(&ddir);
        if fs::write(ddir.join(format!("dict-{v}.bin")), &d).is_err() {
            self.next_dict_ver.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        self.dicts.write().insert(v, Arc::new(d));
        self.cur_dict.store(v, Ordering::Relaxed);
        self.dict_fresh.store(0, Ordering::Relaxed);
        eprintln!(
            "[c-saves] trained shared dictionary v{v} ({} bytes) in {train_ms} ms from {} samples / {in_bytes} B",
            {
                let d = self.dicts.read();
                d.get(&v).map(|x| x.len()).unwrap_or(0)
            },
            ref_slices.len()
        );
        true
    }

    fn gc_dicts(&self) {
        // RAM-cache trim: dict versions neither current nor referenced by
        // any blob leave the RAM map. Files are NOT deleted here anymore
        // for the versions that still carry references — the v0.9.107
        // refcount (dict_refs, per recipe instance) makes the previously
        // invisible inline-tail references observable, so FILE deletion is
        // now structurally safe below. The 11,819-missing bigworld loss
        // came from deleting a file that kind-2 inline tails (Tail::Inline
        // {dict,..}) still referenced — blob-only accounting could not see
        // them; the refcount closes exactly that hole.
        let used: std::collections::HashSet<u8> =
            self.blobs.read().values().map(|l| l.dict_id).collect();
        let cur = self.cur_dict.load(Ordering::Relaxed);
        let (dead, dead_files): (Vec<u8>, Vec<u8>) = {
            let refs = self.dict_refs.lock();
            let mut dicts = self.dicts.write();
            // ONE predicate for both the RAM trim and the file GC — a version
            // neither current, nor blob-referenced, nor recipe-referenced is
            // dead in both senses at once.
            let dead: Vec<u8> = dicts
                .keys()
                .copied()
                .filter(|v| *v != cur && !used.contains(v) && refs.get(v).copied().unwrap_or(0) == 0)
                .collect();
            for v in &dead {
                dicts.remove(v);
            }
            // v0.9.107: FILE GC over the SAME dead set. A version with ZERO
            // recipe references and ZERO blob references is pure dead weight
            // on disk — the drained container carries it forever (measured:
            // 18.6 KB of a 289.6 KB Tectonic drain = 6.4%). The read path
            // lazy-loads files, so a file may only leave when nothing can
            // name its version:
            // - refs (inline tails in committed recipes + pending entries) == 0,
            // - no blob's dict_id points at it,
            // - and it is not the current training target (v != cur), which
            //   future hot writes would reuse; everything else re-trains.
            // CSAVES_DICT_GC=0 disables file deletion entirely (audit mode).
            let df: Vec<u8> = if std::env::var("CSAVES_DICT_GC").as_deref() != Ok("0") {
                dead.clone()
            } else {
                Vec::new()
            };
            drop(dicts);
            (dead, df)
        };
        for v in dead_files {
            let _ = fs::remove_file(self.dict_dir().join(format!("dict-{v}.bin")));
        }
    }

    /// v0.9.107: the HONEST container weight — segments PLUS the dict files
    /// and persisted state/registry files that live next to them. disk_bytes
    /// counts only segment bytes (GC/pack accounting semantics, unchanged);
    /// the drained container the operator ships is the full directory, and
    /// the dict files were invisible there (measured: 18.6 KB of a 289.6 KB
    /// Tectonic drain). Diagnostics/benches report both.
    pub fn full_disk_bytes(&self) -> u64 {
        let mut total = self.disk_bytes();
        if let Ok(rd) = fs::read_dir(self.dict_dir()) {
            for e in rd.flatten() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("states-") && name.ends_with(".bin") {
                    total += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        total
    }

    /// v0.9.107: tail census over the committed recipes — kind counts,
    /// inline raw/comp mass and per-dict-version reference counts (the
    /// number that gates gc_dicts file deletion). Diagnostic JSON, same
    /// spirit as slab_member_attribution_json.
    pub fn tail_census_json(&self) -> String {
        let entries: Vec<(u64, u32, u64, u32)> = self
            .chunks
            .read()
            .iter()
            .map(|(k, (s, o, l))| (*k, *s, *o, *l))
            .collect();
        let (mut none, mut inline, mut blob, mut pristine) = (0u64, 0u64, 0u64, 0u64);
        let (mut inline_raw, mut inline_comp) = (0u64, 0u64);
        let mut dict_use: HashMap<u8, u64> = HashMap::new();
        let mut blob_raw = 0u64;
        for (k, seg, off, len) in entries {
            let rec = if len == BATCHED {
                self.recipe_at(k, seg, off, len)
            } else {
                self.load_recipe(seg, off, len)
            };
            let Some(rec) = rec else { continue };
            if rec.pristine.is_some() {
                pristine += 1;
                continue;
            }
            match &rec.tail {
                Tail::None => none += 1,
                Tail::Inline { dict, comp, raw } => {
                    inline += 1;
                    inline_raw += *raw as u64;
                    inline_comp += comp.len() as u64;
                    if *dict != 0 {
                        *dict_use.entry(*dict).or_default() += 1;
                    }
                }
                Tail::Blob(h) => {
                    blob += 1;
                    if let Some(loc) = self.blobs.read().get(h) {
                        blob_raw += loc.raw_len as u64;
                    }
                }
            }
        }
        let mut refs: Vec<(u8, u64)> = self.dict_refs.lock().iter().map(|(k, v)| (*k, *v)).collect();
        refs.sort_unstable();
        let mut dicts_on_disk = 0u64;
        let mut dict_bytes = 0u64;
        if let Ok(rd) = fs::read_dir(self.dict_dir()) {
            for e in rd.flatten() {
                dicts_on_disk += 1;
                dict_bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        let mut s = String::with_capacity(512);
        s.push_str("{");
        s.push_str(&format!(
            r#""tails":{{"none":{none},"inline":{inline},"blob":{blob},"pristine":{pristine}}},"#
        ));
        s.push_str(&format!(
            r#""inline":{{"raw":{inline_raw},"comp":{inline_comp}}},"blob_raw":{blob_raw},"#
        ));
        s.push_str(&format!(r#""dict_use":{{"#));
        for (i, (v, c)) in refs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(r#""v{v}":{c}"#));
        }
        s.push_str(&format!(
            r#"}}, "dict_files":{dicts_on_disk},"dict_file_bytes":{dict_bytes}}}"#
        ));
        s
    }

    /// Lazy (re)load a dictionary version from its on-disk file into the RAM
    /// cache. Called from decompress() on a cache miss so reads survive any
    /// trim/GC of the RAM map. v0.9.107: gc_dicts may now DELETE the file of
    /// a version with zero references — a read can only reach this path for
    /// a version something still names, and the refcounts (blobs' dict_id +
    /// dict_refs from inline tails) hold the file alive in exactly those
    /// cases; a missing file here degrades to None (the caller's failure
    /// path), never to wrong bytes. Also covers stores reopened after a
    /// crash where the open-time loader skipped a small/short file: the
    /// file is the source of truth.
    fn load_dict_from_disk(&self, v: u8) -> Option<Arc<Vec<u8>>> {
        if v == 0 {
            return None;
        }
        let d = fs::read(self.dict_dir().join(format!("dict-{v}.bin"))).ok()?;
        if d.len() < 512 {
            return None;
        }
        let a = Arc::new(d);
        let mut dicts = self.dicts.write();
        dicts.entry(v).or_insert_with(|| Arc::clone(&a));
        Some(a)
    }

    // ---- segments ----

    fn seg_path(&self, id: u32) -> PathBuf {
        self.dir.join(format!("seg-{id:05}.log"))
    }

    fn new_seg(&self, id: u32) -> std::io::Result<File> {
        let path = self.seg_path(id);
        let wfile = OpenOptions::new().read(true).write(true).create(true).open(&path)?;
        let rfile = OpenOptions::new().read(true).open(&path)?;
        self.segs.write().insert(
            id,
            Arc::new(Seg {
                path: path.clone(),
                file: std::sync::RwLock::new(Some(rfile)),
                mmap: std::sync::OnceLock::new(),
                total: AtomicU64::new(0),
                live: AtomicU64::new(0),
                virt_extra: AtomicU64::new(0),
                pack_broken: AtomicBool::new(false),
            }),
        );
        Ok(wfile)
    }

    fn scan(&self) -> std::io::Result<()> {
        let mut ids: Vec<u32> = Vec::new();
        for e in fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name();
            let name = name.to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix("seg-").and_then(|r| r.strip_suffix(".log")) {
                if let Ok(id) = rest.parse::<u32>() {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        let mut max_bid = 0u32;
        {
            let mut blobs = self.blobs.write();
            let mut id2h = self.ids.write();
            for id in ids.clone() {
                let path = self.seg_path(id);
                let file = OpenOptions::new().read(true).write(true).open(&path)?;
                let total = file.metadata()?.len();
                if total < 8 {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    continue;
                }
                drop(file);
                let _ = self.new_seg(id);
                {
                    let segs = self.segs.read();
                    let seg = segs.get(&id).unwrap();
                    seg.total.store(total, Ordering::Relaxed);
                    seg.live.store(total, Ordering::Relaxed);
                }
                let mut off = 0u64;
                let mut valid_end = 0u64;
                while off + 8 <= total {
                    let segs = self.segs.read();
                    let seg = segs.get(&id).unwrap();
                    let Some(hdr) = seg.read_at(off, 8, false) else { break };
                    drop(segs);
                    if hdr.len() < 8 {
                        break;
                    }
                    let blen = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
                    let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                    if blen == 0 || off + 8 + blen > total {
                        break;
                    }
                    let segs = self.segs.read();
                    let seg = segs.get(&id).unwrap();
                    let Some(body) = seg.read_at(off + 8, blen as usize, false) else { break };
                    drop(segs);
                    if crc_of(&body) != crc {
                        break;
                    }
                    let ok = match body.first().copied().unwrap_or(0) {
                        1 => {
                            // legacy blob
                            if body.len() < 26 {
                                false
                            } else {
                                let dict_id = body[1];
                                let hi = u64::from_le_bytes(body[2..10].try_into().unwrap());
                                let lo = u64::from_le_bytes(body[10..18].try_into().unwrap());
                                let raw = u32::from_le_bytes(body[18..22].try_into().unwrap());
                                let comp =
                                    u32::from_le_bytes(body[22..26].try_into().unwrap()) as usize;
                                if body.len() < 26 + comp {
                                    false
                                } else {
                                    let h = ((hi as u128) << 64) | lo as u128;
                                    blobs.insert(
                                        h,
                                        BlobLoc {
                                            seg: id,
                                            off: off + 8,
                                            comp_len: comp as u32,
                                            raw_len: raw,
                                            dict_id,
                                            refs: 0,
                                            id: NO_ID,
                                            slab: false,
                                            cold: false,
                                            share: 0,
                                            slab_off: 0,
                                            slab_raw: 0,
                                            slab_comp: 0,
                                        },
                                    );
                                    true
                                }
                            }
                        }
                        4 => {
                            // BLOB2: [dict][id][hi][lo][raw][cl][comp]
                            if body.len() < 30 {
                                false
                            } else {
                                let dict_id = body[1];
                                let bid = u32::from_le_bytes(body[2..6].try_into().unwrap());
                                let hi = u64::from_le_bytes(body[6..14].try_into().unwrap());
                                let lo = u64::from_le_bytes(body[14..22].try_into().unwrap());
                                let raw = u32::from_le_bytes(body[22..26].try_into().unwrap());
                                let comp =
                                    u32::from_le_bytes(body[26..30].try_into().unwrap()) as usize;
                                if body.len() < 30 + comp {
                                    false
                                } else {
                                    let h = ((hi as u128) << 64) | lo as u128;
                                    blobs.insert(
                                        h,
                                        BlobLoc {
                                            seg: id,
                                            off: off + 8,
                                            comp_len: comp as u32,
                                            raw_len: raw,
                                            dict_id,
                                            refs: 0,
                                            id: bid,
                                            slab: false,
                                            cold: false,
                                            share: 0,
                                            slab_off: 0,
                                            slab_raw: 0,
                                            slab_comp: 0,
                                        },
                                    );
                                    id2h.insert(bid, h);
                                    max_bid = max_bid.max(bid);
                                    true
                                }
                            }
                        }
                        5 => {
                            // SLAB v1: [dict][cl][raw_total][n][comp]; entries
                            // 24B fixed (id u32, len u32, hash 16B)
                            if body.len() < 12 {
                                false
                            } else {
                                let dict_id = body[1];
                                let cl = u32::from_le_bytes(body[2..6].try_into().unwrap()) as usize;
                                let raw_total = u32::from_le_bytes(body[6..10].try_into().unwrap());
                                let n = u16::from_le_bytes(body[10..12].try_into().unwrap()) as usize;
                                if body.len() < 12 + cl || n == 0 {
                                    false
                                } else {
                                    let body_start = off + 8;
                                    let share = ((8 + blen) as u64 / n as u64).min(u32::MAX as u64) as u32;
                                    let last_share = (8 + blen) as u64 - share as u64 * (n as u64 - 1) as u64;
                                    match self.parse_slab(dict_id, &body[12..12 + cl], raw_total, n) {
                                        Some(entries) => {
                                            let mut idx = 0usize;
                                            let mut cursor = (n * 24) as u32; // raws start after the entry table
                                            let cnt = entries.len();
                                            for (bid, rl, h) in entries {
                                                idx += 1;
                                                let sh = if idx == cnt { last_share.min(u32::MAX as u64) as u32 } else { share };
                                                blobs.insert(h, BlobLoc {
                                                    seg: id,
                                                    off: body_start,
                                                    comp_len: rl,
                                                    raw_len: rl,
                                                    dict_id,
                                                    refs: 0,
                                                    id: bid,
                                                    slab: true,
                                                    cold: body[0] & SLAB_KIND_HOT == 0,
                                                    share: sh,
                                                    slab_off: cursor,
                                                    slab_raw: raw_total,
                                                    slab_comp: cl as u32,
                                                });
                                                id2h.insert(bid, h);
                                                max_bid = max_bid.max(bid);
                                                cursor += rl;
                                            }
                                            true
                                        }
                                        None => false,
                                    }
                                }
                            }
                        }
                        k if k & 0x3f == 8 => {
                            // SLAB v2: same header layout; entries are varint
                            // zigzag id-delta + varint len + 16B hash, raws after.
                            // GLOB slabs (kind | 0x80) carry one extra header
                            // byte (reg_w); the member raws are 0xCB global-id
                            // sections, converted back by the read paths.
                            if body.len() < 12 {
                                false
                            } else {
                                let dict_id = body[1];
                                let cl = u32::from_le_bytes(body[2..6].try_into().unwrap()) as usize;
                                let raw_total = u32::from_le_bytes(body[6..10].try_into().unwrap());
                                let n = u16::from_le_bytes(body[10..12].try_into().unwrap()) as usize;
                                let ghdr = if body[0] & 0x80 != 0 { 13usize } else { 12usize };
                                if body.len() < ghdr + cl || n == 0 {
                                    false
                                } else {
                                    let body_start = off + 8;
                                    let share = ((8 + blen) as u64 / n as u64).min(u32::MAX as u64) as u32;
                                    let last_share = (8 + blen) as u64 - share as u64 * (n as u64 - 1) as u64;
                                    match self.parse_slab_v2(dict_id, &body[ghdr..ghdr + cl], raw_total, n) {
                                        Some((entries, tab_len)) => {
                                            let mut idx = 0usize;
                                            let mut cursor = tab_len as u32;
                                            let cnt = entries.len();
                                            for (bid, rl, h) in entries {
                                                idx += 1;
                                                let sh = if idx == cnt { last_share.min(u32::MAX as u64) as u32 } else { share };
                                                blobs.insert(h, BlobLoc {
                                                    seg: id,
                                                    off: body_start,
                                                    comp_len: rl,
                                                    raw_len: rl,
                                                    dict_id,
                                                    refs: 0,
                                                    id: bid,
                                                    slab: true,
                                                    cold: body[0] & SLAB_KIND_HOT == 0,
                                                    share: sh,
                                                    slab_off: cursor,
                                                    slab_raw: raw_total,
                                                    slab_comp: cl as u32,
                                                });
                                                id2h.insert(bid, h);
                                                max_bid = max_bid.max(bid);
                                                cursor += rl;
                                            }
                                            true
                                        }
                                        None => {
                                            // v0.9.113: a slab parse failure used to
                                            // fall into the torn-tail truncation
                                            // SILENTLY — one bad record erased every
                                            // record after it and the reopen looked
                                            // like a partial-loss heisenbug. Name the
                                            // record LOUDLY (seg/off/stamp/n) so the
                                            // operator sees exactly which slab and
                                            // stamp refused to parse.
                                            eprintln!(
                                                "[c-saves] scan: slab record refused to parse seg={id} off={off} stamp={dict_id:#04x} n={n} raw_total={raw_total} cl={cl} — truncating the segment here"
                                            );
                                            false
                                        }
                                    }
                                }
                            }
                        }
                        2 => {
                            if body.len() < 13 {
                                false
                            } else {
                                let key = u64::from_le_bytes(body[1..9].try_into().unwrap());
                                self.chunks.write().insert(key, (id, off + 8, blen as u32));
                                true
                            }
                        }
                        6 => {
                            // interned recipe key: [6][u16 len][bytes]
                            if body.len() < 3 {
                                false
                            } else {
                                let l = u16::from_le_bytes(body[1..3].try_into().unwrap()) as usize;
                                if body.len() < 3 + l {
                                    false
                                } else {
                                    let k = String::from_utf8_lossy(&body[3..3 + l]).to_string();
                                    *self.key_refcnt.write().entry(k.clone()).or_default() += 1;
                                    self.keys_tab.write().push(k);
                                    true
                                }
                            }
                        }
                        7 => {
                            // legacy uncompressed batch: [7][u32 n]{[u64 key][u16 rl][0xFF][recipe]}
                            if body.len() < 5 {
                                false
                            } else {
                                let n = u32::from_le_bytes(body[1..5].try_into().unwrap()) as usize;
                                let mut p = 5usize;
                                let base = off + 8;
                                let mut ok = true;
                                for _ in 0..n {
                                    if p + 10 > body.len() {
                                        ok = false;
                                        break;
                                    }
                                    let k = u64::from_le_bytes(body[p..p + 8].try_into().unwrap());
                                    p += 8;
                                    let rl =
                                        u16::from_le_bytes(body[p..p + 2].try_into().unwrap()) as usize;
                                    p += 2;
                                    if rl < 2 || p + rl > body.len() || body[p] != 0xFF {
                                        ok = false;
                                        break;
                                    }
                                    self.chunks.write().insert(k, (id, base + p as u64, rl as u32));
                                    p += rl;
                                }
                                ok
                            }
                        }
                        9 => {
                            // compressed batch: [9][u32 n][u32 cl][u32 raw]{stream}
                            // stream = [u64 key]×n ++ [u16 rl]×n ++ concat entries
                            if body.len() < 13 {
                                false
                            } else {
                                let n = u32::from_le_bytes(body[1..5].try_into().unwrap()) as usize;
                                let cl = u32::from_le_bytes(body[5..9].try_into().unwrap()) as usize;
                                let raw_total = u32::from_le_bytes(body[9..13].try_into().unwrap()) as usize;
                                if body.len() < 13 + cl || n == 0 {
                                    false
                                } else {
                                    match self.decompress(0, &body[13..13 + cl], raw_total as u32) {
                                        Some(raw) if raw.len() == raw_total => {
                                            let raw = Arc::new(raw);
                                            let mut ok = true;
                                            let mut keys = Vec::with_capacity(n);
                                            let mut lens = Vec::with_capacity(n);
                                            let mut p = 0usize;
                                            for _ in 0..n {
                                                if p + 8 > raw.len() {
                                                    ok = false;
                                                    break;
                                                }
                                                keys.push(u64::from_le_bytes(
                                                    raw[p..p + 8].try_into().unwrap(),
                                                ));
                                                p += 8;
                                            }
                                            if ok {
                                                for _ in 0..n {
                                                    if p + 2 > raw.len() {
                                                        ok = false;
                                                        break;
                                                    }
                                                    lens.push(u16::from_le_bytes(
                                                        raw[p..p + 2].try_into().unwrap(),
                                                    ) as usize);
                                                    p += 2;
                                                }
                                            }
                                            if ok {
                                                let base = off + 8;
                                                let mut bidx = self.batch_idx.lock();
                                                let mut ch = self.chunks.write();
                                                for (i, k) in keys.iter().enumerate() {
                                                    let rl = lens[i];
                                                    if rl < 2 || p + rl > raw.len() || raw[p] != 0xFF {
                                                        ok = false;
                                                        break;
                                                    }
                                                    ch.insert(*k, (id, base, BATCHED));
                                                    bidx.insert(*k, (base, p as u32, rl as u32));
                                                    p += rl;
                                                }
                                                if ok && p != raw.len() {
                                                    ok = false;
                                                }
                                                if ok {
                                                    // v0.9.65: scan already paid the
                                                    // decompression — cache the body
                                                    // under the exact key load_batched
                                                    // probes, so boot-time reads (and the
                                                    // attach prefetch) never re-decompress
                                                    // a batch the scan just parsed
                                                    self.slab_cache
                                                        .lock()
                                                        .put((id, base | (1u64 << 63)), raw);
                                                }
                                            }
                                            ok
                                        }
                                        _ => false,
                                    }
                                }
                            }
                        }
                        kb @ (0x0B | 0x0C | 0x0D | 0x0E) => {
                            // v0.9.102 body-dedup batch; v0.9.112 adds the
                            // varint-dense 0x0C layout:
                            // [kind][u32 n][u32 m][u32 cl][u32 raw]{stream}
                            // 0x0B stream = [u64 key]×n ++ [u32 body_idx]×n ++
                            //   [u16 len]×m ++ concat(unique bodies).
                            // 0x0C stream = [varint key0][varint key-delta]×(n-1)
                            //   ++ [varint body_idx]×n ++ [u16 len]×m ++ concat
                            //   (unique bodies) — the group was key-sorted at
                            //   flush, so deltas are unsigned.
                            // v0.9.128: 0x0D = the SAME varint-dense column
                            // layout with a raw LZMA2 tuned payload (codec
                            // stamp rides the kind byte).
                            if body.len() < 17 {
                                false
                            } else {
                                let n = u32::from_le_bytes(body[1..5].try_into().unwrap()) as usize;
                                let m = u32::from_le_bytes(body[5..9].try_into().unwrap()) as usize;
                                let cl = u32::from_le_bytes(body[9..13].try_into().unwrap()) as usize;
                                let raw_total =
                                    u32::from_le_bytes(body[13..17].try_into().unwrap()) as usize;
                                if body.len() < 17 + cl || n == 0 {
                                    false
                                } else {
                                    let bdec = if kb == BATCH_KIND_LZ {
                                        SLAB_CODEC_LZMA2_TUNE
                                    } else if kb == BATCH_KIND_LZ_LC0 {
                                        SLAB_CODEC_LZMA2_LC0
                                    } else {
                                        0
                                    };
                                    match self.decompress(bdec, &body[17..17 + cl], raw_total as u32) {
                                        Some(raw) if raw.len() == raw_total => {
                                            let raw = Arc::new(raw);
                                            let mut ok = true;
                                            let mut keys = Vec::with_capacity(n);
                                            let mut idxs = Vec::with_capacity(n);
                                            let mut lens = Vec::with_capacity(m.min(n));
                                            let mut p = 0usize;
                                            if kb != 0x0B {
                                                // v0.9.112 varint columns: the
                                                // key column is ABSOLUTE first
                                                // value + unsigned deltas (the
                                                // flush sorts by key), the index
                                                // column is plain varint
                                                // v0.9.128: 0x0C and 0x0D share
                                                // the varint columns; only 0x0B
                                                // is fixed-width.
                                                let mut acc = 0u64;
                                                for i in 0..n {
                                                    let (v, np) = match Self::read_varint(&raw[p..]) {
                                                        Some(x) => x,
                                                        None => {
                                                            ok = false;
                                                            break;
                                                        }
                                                    };
                                                    p += np;
                                                    acc = if i == 0 {
                                                        v
                                                    } else {
                                                        acc.wrapping_add(v)
                                                    };
                                                    keys.push(acc);
                                                }
                                                if ok {
                                                    for _ in 0..n {
                                                        let (v, np) = match Self::read_varint(&raw[p..]) {
                                                            Some(x) => x,
                                                            None => {
                                                                ok = false;
                                                                break;
                                                            }
                                                        };
                                                        p += np;
                                                        idxs.push(v as u32);
                                                    }
                                                }
                                            } else {
                                                for _ in 0..n {
                                                    if p + 8 > raw.len() {
                                                        ok = false;
                                                        break;
                                                    }
                                                    keys.push(u64::from_le_bytes(
                                                        raw[p..p + 8].try_into().unwrap(),
                                                    ));
                                                    p += 8;
                                                }
                                                if ok {
                                                    for _ in 0..n {
                                                        if p + 4 > raw.len() {
                                                            ok = false;
                                                            break;
                                                        }
                                                        idxs.push(u32::from_le_bytes(
                                                            raw[p..p + 4].try_into().unwrap(),
                                                        ));
                                                        p += 4;
                                                    }
                                                }
                                            }
                                            if ok {
                                                for _ in 0..m {
                                                    if p + 2 > raw.len() {
                                                        ok = false;
                                                        break;
                                                    }
                                                    lens.push(u16::from_le_bytes(
                                                        raw[p..p + 2].try_into().unwrap(),
                                                    ) as usize);
                                                    p += 2;
                                                }
                                            }
                                            if ok {
                                                let base = off + 8;
                                                let mut bidx = self.batch_idx.lock();
                                                let mut ch = self.chunks.write();
                                                // per-body stream offsets: prefix sums
                                                let mut soffs = Vec::with_capacity(m);
                                                let mut so = p as u32; // header zone just walked
                                                for l in &lens {
                                                    soffs.push(so);
                                                    so += *l as u32;
                                                }
                                                for (i, k) in keys.iter().enumerate() {
                                                    let ix = idxs[i] as usize;
                                                    if ix >= lens.len() {
                                                        ok = false;
                                                        break;
                                                    }
                                                    let rl = lens[ix];
                                                    if rl < 2 || soffs[ix] as usize + rl > raw.len()
                                                        || raw[soffs[ix] as usize] != 0xFF
                                                    {
                                                        ok = false;
                                                        break;
                                                    }
                                                    ch.insert(*k, (id, base, BATCHED));
                                                    bidx.insert(
                                                        *k,
                                                        (base, soffs[ix], rl as u32),
                                                    );
                                                }
                                                if ok && so as usize != raw.len() {
                                                    ok = false;
                                                }
                                                if ok {
                                                    self.slab_cache
                                                        .lock()
                                                        .put((id, base | (1u64 << 63)), raw);
                                                }
                                            }
                                            ok
                                        }
                                        _ => false,
                                    }
                                }
                            }
                        }
                        3 => {
                            if body.len() < 9 {
                                false
                            } else {
                                let key = u64::from_le_bytes(body[1..9].try_into().unwrap());
                                self.chunks.write().remove(&key);
                                self.batch_idx.lock().remove(&key);
                                true
                            }
                        }
                        _ => true, // unknown: skip (forward compat)
                    };
                    if !ok {
                        break;
                    }
                    off += 8 + blen;
                    valid_end = off;
                }
                // truncate torn tail
                if valid_end < total {
                    let segs = self.segs.read();
                    if let Some(seg) = segs.get(&id) {
                        seg.total.store(valid_end, Ordering::Relaxed);
                        seg.live.store(valid_end, Ordering::Relaxed);
                    }
                    drop(segs);
                    let f = OpenOptions::new().write(true).open(&path)?;
                    f.set_len(valid_end)?;
                    f.sync_data()?;
                }
                // v0.9.132 bounded-fd lifecycle: the walk is done — map the
                // segment and drop its stored handle (one fd per rolled
                // segment used to persist for the store's whole life).
                {
                    let segs = self.segs.read();
                    if let Some(seg) = segs.get(&id) {
                        seg.ensure_mmap();
                    }
                }
            }
        }
        self.next_blob_id
            .store(max_bid as u64 + 1, Ordering::Relaxed);
        // CRITICAL: resume the segment counter AFTER the highest existing id
        // — otherwise the first post-reopen append recreates seg-00000 and
        // overwrites the container from byte 0 (observed as total data loss
        // of every chunk written before the reopen).
        let max_seg = ids.iter().copied().max().unwrap_or(0);
        self.next_seg
            .store(max_seg as u64 + 1, Ordering::Relaxed);
        // pass 2: refcounts + live accounting from live recipes
        let recipe_entries: Vec<(u64, u32, u64, u32)> = self
            .chunks
            .read()
            .iter()
            .map(|(k, (s, o, l))| (*k, *s, *o, *l))
            .collect();
        let mut live_by_seg: HashMap<u32, u64> = HashMap::new();
        {
            let blobs = self.blobs.read();
            for loc in blobs.values() {
                *live_by_seg.entry(loc.seg).or_default() += loc.body_len();
            }
        }
        for (k, seg, off, len) in recipe_entries {
            // BATCHED recipes must resolve through the kind-9 batch index —
            // load_recipe reads `len` raw bytes at `off`, and BATCHED is a
            // sentinel, not a length. Resolving them with load_recipe
            // silently dropped EVERY batched recipe's refcounts at reopen
            // (refs rebuilt as 0), so the first full rewrite cycle
            // superseded recipes down to refs=0 and evicted live blobs that
            // other still-unrewritten recipes referenced (dangling ids,
            // unreadable chunks — exposed by the unchanged-write fast path,
            // masked before it because full rewrites re-created the blobs).
            let rec = if len == BATCHED {
                self.recipe_at(k, seg, off, len)
            } else {
                self.load_recipe(seg, off, len)
            };
            if let Some(rec) = rec {
                // v0.9.107: bump_recipe_refs now covers the inline-tail dict
                // references too — the reopen sweep and the write path share
                // ONE bump so gc_dicts file deletion can key on the counts.
                self.bump_recipe_refs(&rec);
                *live_by_seg.entry(seg).or_default() += 8 + len as u64;
            }
        }
        {
            let segs = self.segs.read();
            for (id, seg) in segs.iter() {
                seg.live.store(*live_by_seg.get(id).unwrap_or(&0), Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn load_recipe(&self, seg: u32, off: u64, len: u32) -> Option<Recipe> {
        let body = self.seg_read_body(seg, off, len as usize)?;
        self.parse_recipe_body(&body)
    }

    /// Key-aware recipe load: resolves BATCHED pointers through the
    /// compressed kind-9 batch index.
    fn recipe_at(&self, key: u64, seg: u32, off: u64, len: u32) -> Option<Recipe> {
        if len != BATCHED {
            return self.load_recipe(seg, off, len);
        }
        let (boff, soff, rl) = self.batch_idx.lock().get(&key).copied()?;
        self.load_batched(seg, boff, soff, rl)
    }

    /// Load a recipe out of a compressed kind-9 batch at an exact location
    /// (v0.9.35: split from recipe_at so callers that captured a location —
    /// supersede ref-retirement — can resolve it WITHOUT re-consulting
    /// batch_idx, which a concurrent flush may have re-pointed in between).
    fn load_batched(&self, seg: u32, boff: u64, soff: u32, rl: u32) -> Option<Recipe> {
        // decompressed batch bodies live in the slab cache under a tagged key
        let ck = (seg, boff | (1u64 << 63));
        if let Some(cached) = self.slab_cache.lock().get(&ck) {
            let e = cached.get(soff as usize..(soff + rl) as usize)?;
            return self.parse_recipe_body(e);
        }
        let kind = *self.seg_read_body(seg, boff, 1)?.first()?;
        // header widths: kind 9 = [n][cl][raw] (13 B), kind 0x0B/0x0C/0x0D/0x0E adds
        // [m] (17 B). Both streams slice identically per (soff, rl). The 0x0D
        // payload is raw LZMA2 tuned (v0.9.128), 0x0E the lc0 coder (v0.9.135);
        // 0x0B/0x0C stay zstd.
        let hlen = match kind {
            9 => 13usize,
            0x0B | 0x0C | 0x0D | 0x0E => 17usize,
            _ => return None,
        };
        let hdr = self.seg_read_body(seg, boff, hlen)?;
        let cl = u32::from_le_bytes(hdr[hlen - 8..hlen - 4].try_into().ok()?) as usize;
        let raw_total = u32::from_le_bytes(hdr[hlen - 4..hlen].try_into().ok()?) as usize;
        let data = self.seg_read_body(seg, boff + hlen as u64, cl)?;
        let bdec = if kind == BATCH_KIND_LZ {
            SLAB_CODEC_LZMA2_TUNE
        } else if kind == BATCH_KIND_LZ_LC0 {
            SLAB_CODEC_LZMA2_LC0
        } else {
            0
        };
        let raw = self.decompress(bdec, &data, raw_total as u32)?;
        let e = raw.get(soff as usize..(soff + rl) as usize)?;
        let out = self.parse_recipe_body(e);
        self.slab_cache.lock().put(ck, Arc::new(raw));
        out
    }

    /// Parse a recipe from an on-disk body: either a wrapped CHUNK record
    /// `[2][key][reclen][recipe]` or a bare batched sub-recipe `[0xFF][recipe]`.
    fn parse_recipe_body(&self, body: &[u8]) -> Option<Recipe> {
        let recipe_bytes: &[u8] = if body.first() == Some(&0xFF) {
            &body[1..]
        } else {
            if body.first() != Some(&2) || body.len() < 13 {
                return None;
            }
            let rl = u32::from_le_bytes(body[9..13].try_into().unwrap()) as usize;
            if body.len() < 13 + rl {
                return None;
            }
            &body[13..13 + rl]
        };
        let id2h = self.ids.read();
        let keytab = self.keys_tab.read();
        Recipe::parse(recipe_bytes, &id2h, &keytab)
    }

    /// Drain the pending recipe batch into one COMPRESSED kind-9 record:
    /// `[9][u32 n][u32 cl][u32 raw]{stream}` where stream =
    /// `[u64 key]×n ++ [u16 len]×n ++ concat([0xFF][recipe])]`, zstd-19'd as
    /// a whole (keys/len-tables are varint-dense and recipes share mode
    /// bytes/counts across entries — measured ~2x on the JJThunder corpus).
    /// Each entry is indexed in `chunks` with len=BATCHED; the true
    /// (rec_off, stream_off, len) sits in `batch_idx`.
    ///
    /// v0.9.72: the compression MOVED OFF THE WRITE PATH. The z6 compress of
    /// a 192 KiB batch (~1.5-4 ms) ran INLINE in whichever write crossed the
    /// cap — the write p99 spike on every autosave storm. Now the crossing
    /// snapshots the pending entries (Arc clones) and hands the built stream
    /// to the batcher thread; PENDING ENTRIES STAY in the map, so reads keep
    /// hitting them for the whole compression window and the commit retires
    /// only entries that are still the handoff snapshot (ptr_eq) — a newer
    /// pending write always survives. Commit order is FIFO (single batcher),
    /// so a key that is handed off twice always commits newest-last. The
    /// commit re-points chunks + batch_idx BEFORE retiring the pending
    /// entries — a read in the interlude hits either the committed batch or
    /// the still-pending entry (same bytes): no stale window at all.
    fn flush_recipe_batch(&self) {
        self.flush_recipe_batch_async();
        // blocking variant for the drain sites (sync/seal/pack/Drop): the
        // batcher must commit everything queued AND the in-flight job before
        // this returns (pop-at-take means the queue alone does not see the
        // job being committed). The caller must NOT hold the writer mutex —
        // the batcher's append takes it. The 60 s no-progress guard returns
        // with the data still pending (safe: nothing lost, just not
        // committed) instead of hanging a shutdown on a broken disk.
        let mut q = self.batch_ctl.q.lock();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !q.is_empty() || self.batch_ctl.inflight.load(Ordering::Acquire) {
            if std::time::Instant::now() > deadline {
                eprintln!(
                    "[c-saves] batcher drain stuck: {} queued, inflight={} (data stays pending)",
                    q.len(),
                    self.batch_ctl.inflight.load(Ordering::Relaxed)
                );
                return;
            }
            self.batch_ctl.cv.wait_while_for(
                &mut q,
                |qd| {
                    !qd.is_empty()
                        || self.batch_ctl.inflight.load(Ordering::Acquire)
                },
                std::time::Duration::from_secs(5),
            );
        }
    }

    fn flush_recipe_batch_async(&self) {
        const BATCH_BYTES: usize = 192 * 1024;
        // snapshot + stream build under one short lock pass; entries STAY
        let jobs: Vec<BatchJob> = {
            let mut b = self.recipe_batch.lock();
            if b.entries.is_empty() {
                return;
            }
            let snapshot: Vec<(u64, Arc<Vec<u8>>)> =
                b.entries.iter().map(|(k, a)| (*k, a.clone())).collect();
            b.bytes = 0;
            // 0.9.130 census hook: dump the EXACT batched bodies ([0xFF]
            // prefix included) the flush is about to commit. Appended per
            // flush as [u64 key][u32 len][body..]; the census example applies
            // the same hash-dedup the grouping path uses. No-op unless
            // CSAVES_RECIPE_DUMP names a file.
            if let Ok(dump_path) = std::env::var("CSAVES_RECIPE_DUMP") {
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&dump_path)
                {
                    for (k, a) in &snapshot {
                        let _ = f.write_all(&k.to_le_bytes());
                        let _ = f.write_all(&(a.len() as u32).to_le_bytes());
                        let _ = f.write_all(a);
                    }
                }
            }
            // split into batch-sized groups (same accumulation as before)
            let mut groups: Vec<Vec<(u64, Arc<Vec<u8>>)>> = Vec::new();
            let mut cur: Vec<(u64, Arc<Vec<u8>>)> = Vec::new();
            let mut cur_bytes = 0usize;
            for (k, arc) in snapshot {
                let need = 10 + arc.len();
                if !cur.is_empty() && cur_bytes + need > BATCH_BYTES {
                    groups.push(std::mem::take(&mut cur));
                    cur_bytes = 0;
                }
                cur_bytes += need;
                cur.push((k, arc));
            }
            if !cur.is_empty() {
                groups.push(cur);
            }
            // v0.9.104: sort each batch group by chunk key. The pending map
            // iterates in HashMap order — a scrambled key column that zstd
            // cannot delta-compress (~8-9 B/key effective) and scattered
            // body indices. Key-sorted batches make the key column a delta
            // stream (consecutive keys on a pregen import differ by 1 in the
            // low word) and cluster identical bodies into constant index
            // runs — measured on the Tectonic corpus; kill-switch
            // CSAVES_BATCH_SORT=0. Also makes the drained container
            // deterministic across processes (HashMap order is not).
            if std::env::var("CSAVES_BATCH_SORT").as_deref() != Ok("0") {
                for g in groups.iter_mut() {
                    g.sort_by_key(|(k, _)| *k);
                }
            }
            groups
                .into_iter()
                .map(|group| {
                    let n = group.len();
                    // v0.9.102 body dedup: identical recipe wires (same
                    // sections + same position-free tail = the SAME chunk
                    // content at different coordinates) are stored ONCE —
                    // entries reference the shared slice. Keys stay per-entry
                    // (the emitter reinserts coords from the key), so this is
                    // the run lever for pregen worlds at zero read cost.
                    // kind-0x0B stream: [u64 key]×n ++ [u32 body_idx]×n ++
                    // [u16 len]×m ++ concat(unique [0xFF][recipe]).
                    // kind-0x0C stream (v0.9.112, CSAVES_BATCH_VARINT=0
                    // opts out): [varint key0][varint key-delta]×(n-1) ++
                    // [varint body_idx]×n ++ [u16 len]×m ++ concat(unique
                    // bodies) — the group is key-sorted, so the delta column
                    // is unsigned; measured -38% compressed on the real
                    // nether batch stream (15,141 -> 9,420 B, 7,776
                    // entries) and compressed at zstd-19 off the write path
                    // (the batcher thread owns the compression window).
                    let mut uniq: Vec<(u128, u16)> = Vec::with_capacity(n); // (body hash, len)
                    let mut seen: HashMap<u128, u32> = HashMap::with_capacity(n);
                    let mut idxs: Vec<u32> = Vec::with_capacity(n);
                    for (_, a) in &group {
                        let h = chunknbt::hash_of(a);
                        let ix = match seen.get(&h) {
                            Some(&ix) => ix,
                            None => {
                                let ix = uniq.len() as u32;
                                uniq.push((h, a.len() as u16));
                                seen.insert(h, ix);
                                ix
                            }
                        };
                        idxs.push(ix);
                    }
                    let m = uniq.len();
                    let varint = std::env::var("CSAVES_BATCH_VARINT").as_deref() != Ok("0");
                    let mut stream = Vec::with_capacity(BATCH_BYTES + 4096);
                    let header_zone = if varint {
                        // the header zone size depends on the varint column
                        // lengths — build them first, then derive the soffs
                        let mut keys_v = Vec::with_capacity(2 * n);
                        let mut prev = 0u64;
                        for (i, (k, _)) in group.iter().enumerate() {
                            let v = if i == 0 { *k } else { k.wrapping_sub(prev) };
                            let mut x = v;
                            while x >= 0x80 {
                                keys_v.push((x as u8) | 0x80);
                                x >>= 7;
                            }
                            keys_v.push(x as u8);
                            prev = *k;
                        }
                        let mut idxs_v = Vec::with_capacity(2 * n);
                        for ix in &idxs {
                            let mut x = *ix as u64;
                            while x >= 0x80 {
                                idxs_v.push((x as u8) | 0x80);
                                x >>= 7;
                            }
                            idxs_v.push(x as u8);
                        }
                        let hz = (keys_v.len() + idxs_v.len() + 2 * m) as u32;
                        stream.extend_from_slice(&keys_v);
                        stream.extend_from_slice(&idxs_v);
                        hz
                    } else {
                        let hz = (8 * n + 4 * n + 2 * m) as u32;
                        for (k, _) in &group {
                            stream.extend_from_slice(&k.to_le_bytes());
                        }
                        for ix in &idxs {
                            stream.extend_from_slice(&ix.to_le_bytes());
                        }
                        hz
                    };
                    let mut soffs = Vec::with_capacity(m);
                    let mut so = header_zone;
                    for (_, l) in &uniq {
                        soffs.push(so);
                        so += *l as u32;
                    }
                    for (_, l) in &uniq {
                        stream.extend_from_slice(&l.to_le_bytes());
                    }
                    let mut starts = Vec::with_capacity(n);
                    let mut keys = Vec::with_capacity(n);
                    let mut arcs = Vec::with_capacity(n);
                    let mut written = vec![false; m];
                    for ((k, a), ix) in group.into_iter().zip(idxs.iter()) {
                        starts.push(soffs[*ix as usize]);
                        if !written[*ix as usize] {
                            stream.extend_from_slice(&a);
                            written[*ix as usize] = true;
                        }
                        keys.push(k);
                        arcs.push(a);
                    }
                    let kind = if varint { 0x0Cu8 } else { 0x0Bu8 };
                    BatchJob { keys, arcs, starts, m: m as u32, stream: Arc::new(stream), kind }
                })
                .collect()
        };
        {
            let mut q = self.batch_ctl.q.lock();
            for j in jobs {
                q.push_back(j);
            }
            self.batch_ctl.cv.notify_one();
        }
    }

    /// v0.9.112: LEB128-style unsigned varint read for the 0x0C batch
    /// columns. Returns (value, bytes consumed); None on a truncated or
    /// overlong encoding.
    fn read_varint(buf: &[u8]) -> Option<(u64, usize)> {
        let mut v = 0u64;
        let mut sh = 0u32;
        for (i, b) in buf.iter().enumerate() {
            v |= ((b & 0x7F) as u64) << sh;
            if b & 0x80 == 0 {
                return Some((v, i + 1));
            }
            sh += 7;
            if sh >= 64 {
                return None;
            }
        }
        None
    }

    /// Commit one handed-off batch: compress, append the kind-9 record,
    /// re-point chunks + batch_idx, retire the pending entries that are
    /// still the handoff snapshot. Runs on the batcher thread. On an append
    /// failure the caller re-queues the job — pointer state was never
    /// touched and the pending entries remain readable, so the retry is
    /// self-healing.
    fn commit_batch_job(&self, job: &BatchJob) -> Result<(), String> {
        let n = job.keys.len();
        let raw_total = job.stream.len() as u32;
        // z6 for the fixed-width 0x0B streams: the recipe flush used to run
        // in the WRITE thread's critical path; z19 there ate ~49% of
        // fresh-import wall time in sync pauses (measured via SPEED
        // stages-import on the JJ corpus). v0.9.112: 0x0C streams are
        // varint-dense AND compressed on the batcher thread (off the write
        // path since v0.9.72, drain sites only wait bounded), so they take
        // z19 outright — measured -38% vs the 0x0B z6 stream.
        let lvl = if job.kind == 0x0C { 19 } else { self.cfg.recipe_level };
        let (dict_id, zstd_comp) = self.compress_tier_level(&job.stream, lvl);
        debug_assert_eq!(dict_id, 0);
        // v0.9.128: the LZ gate — the whole-record raw LZMA2 tuned stream
        // (the slab codec) vs the zstd-19 fact; the smaller one ships. ONLY
        // for the varint-dense 0x0C jobs (the 0x0D kind declares varint
        // columns; the fixed-width 0x0B layout must keep its zstd record).
        // The batch ladder measured -13.5% on the real three-dimension
        // corpus (varint-dense recipe columns are pointer-dense: LZMA's
        // long-range matches cross the key/index column boundary that
        // zstd-19's per-block literals miss). Encode cost lands on the
        // batcher thread (off the write path); decode is memoized per record.
        let (kind, comp) = if job.kind == 0x0C {
            match lzma2_compress_as(&job.stream, SLAB_CODEC_LZMA2_TUNE) {
                Some((_, lzb)) if lzb.len() < zstd_comp.len() => {
                    BATCH_LZ_WINS.fetch_add(1, Ordering::Relaxed);
                    // v0.9.135: the lc0 literal-coder gate — the re-priced
                    // ladder (alt_tune_probe) minted the smallest of the
                    // three; ties prefer the older kind (zstd < 0x0D < 0x0E)
                    // so the wire stays deterministic across processes.
                    let (lc0_kind, lc0_comp) =
                        match lzma2_compress_as(&job.stream, SLAB_CODEC_LZMA2_LC0) {
                            Some((_, c)) => (BATCH_KIND_LZ_LC0, c),
                            None => (BATCH_KIND_LZ, lzb.clone()),
                        };
                    if lc0_comp.len() < lzb.len() {
                        BATCH_LC0_WINS.fetch_add(1, Ordering::Relaxed);
                        (lc0_kind, lc0_comp)
                    } else {
                        (BATCH_KIND_LZ, lzb)
                    }
                }
                _ => (job.kind, zstd_comp),
            }
        } else {
            (job.kind, zstd_comp)
        };
        // v0.9.102/112: kind-0x0B/0x0C records — the body-dedup batch wires.
        // [kind][u32 n][u32 m][u32 cl][u32 raw]{stream}; kind 9 (per-entry
        // bodies) stays valid forever, old containers decode unchanged.
        let mut body = Vec::with_capacity(17 + comp.len());
        body.push(kind);
        body.extend_from_slice(&(n as u32).to_le_bytes());
        body.extend_from_slice(&job.m.to_le_bytes());
        body.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        body.extend_from_slice(&raw_total.to_le_bytes());
        body.extend_from_slice(&comp);
        let blen = body.len() as u64;
        let (seg, off, _) = self.append(&body).map_err(|e| e.to_string())?;
        // virtual live accounting: append added 8+blen; the per-entry
        // scheme accounts Σ(8+rl). Adjust by the difference.
        let virt: u64 = job.arcs.iter().map(|a| 8 + a.len() as u64).sum();
        // v0.9.74 contract: pointers are inserted ONLY for keys whose
        // pending entry is STILL this job's snapshot — decided atomically
        // under the batch lock together with the retire. A key rewritten
        // after the snapshot keeps its pending entry (in-place Arc
        // replace) and is committed by the job carrying the rewrite; the
        // stale job's record bytes stay on disk as harmless garbage the
        // next flush supersedes. Without this gate a stale job re-pointed
        // chunks at the OLD version on top of the writer's newer pending
        // entry and raced the supersede's ref retirement.
        let mut live: Vec<(usize, u64)> = Vec::with_capacity(job.keys.len());
        {
            let mut b = self.recipe_batch.lock();
            for (i, (k, a)) in job.keys.iter().zip(&job.arcs).enumerate() {
                if let Some(cur) = b.get(*k) {
                    if Arc::ptr_eq(cur, a) {
                        b.remove(*k);
                        live.push((i, *k));
                    }
                }
            }
        }
        if !live.is_empty() {
            let mut chunks = self.chunks.write();
            let mut bidx = self.batch_idx.lock();
            for (i, k) in &live {
                chunks.insert(*k, (seg, off, BATCHED));
                bidx.insert(*k, (off, job.starts[*i], job.arcs[*i].len() as u32));
            }
        }
        if let Some(sg) = self.segs.read().get(&seg) {
            let phys = 8 + blen;
            if phys >= virt {
                sg.live.fetch_sub(phys - virt, Ordering::Relaxed);
            } else {
                sg.live.fetch_add(virt - phys, Ordering::Relaxed);
                // v0.9.103: the virtual credit is tracked per segment so the
                // dead-ratio denominator can include it (see Seg::virt_extra)
                // — otherwise fat bodies push live above total and compaction
                // stalls forever on import-heavy workloads.
                sg.virt_extra.fetch_add(virt - phys, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn writer_seg_id(&self) -> Option<u32> {
        self.writer.lock().as_ref().map(|w| w.seg_id)
    }

    /// v0.9.89: per-tick page-cache durability — hand the writer buffer to
    /// the flusher thread (the data lands in the OS page cache in ~1 ms, so
    /// a crashed JVM loses at most one tick of writes) and hand the pending
    /// recipe batch to the batcher (its commit appends through the same
    /// writer buffer, flushed next tick). No fsync, no waiting: both
    /// handoffs are queue pushes under short locks.
    pub fn durability_tick(&self) {
        // ORDER MATTERS: the batcher's commit APPENDS the batch record into
        // the writer buffer, so the batch must be committed BEFORE the
        // buffer handoff — otherwise the record (the only pointer to the
        // tick's chunks) dies in RAM with the process. The blocking drain
        // waits for the queue AND the in-flight job (sub-ms for a tick's
        // worth of writes; the 60 s no-progress guard still applies).
        self.flush_recipe_batch();
        {
            let mut wg = self.writer.lock();
            if let Some(w) = wg.as_mut() {
                if !w.buf.is_empty() {
                    self.hand_off_buffer(w);
                }
            }
        }
    }

    /// Push the append buffer to the flusher and wait for every appended
    /// byte to land on disk. Save-cycle and maintenance flush only —
    /// v0.9.70 live reads NEVER flush (they read through the buffer and the
    /// handoff queue); v0.9.71 even the flush sites no longer write inline:
    /// the buffer goes to the flusher thread and this thread only WAITS (the
    /// flusher never takes the writer mutex, so the wait cannot deadlock).
    fn flush_writer(&self) {
        let mut wg = self.writer.lock();
        if let Some(w) = wg.as_mut() {
            self.hand_off_buffer(w);
            let target = w.written;
            self.drain_flusher(target);
        }
    }

    /// Hand the active buffer to the flusher (BUF_CAP crossing + drain
    /// sites). The writer mutex covers only the queue push; the flusher does
    /// the disk write on its own fd. The replacement buffer comes from the
    /// free list — zero steady-state allocation. Called ONLY under the
    /// writer mutex.
    fn hand_off_buffer(&self, w: &mut Writer) {
        if w.buf.is_empty() {
            return;
        }
        // the offset comes from the handed_to boundary — the inflight
        // (popped, still-writing) job's range is ALREADY consumed there
        let off = self.flush_ctl.handed_to.load(Ordering::Acquire);
        let fd = w.file.try_clone();
        if let Err(e) = fd {
            // no fd clone (fd exhaustion) — write inline like 0.9.71 did;
            // the buffer content stays ours until it is on disk
            eprintln!("[c-saves] flusher fd clone failed ({e}) — writing inline");
            let _ = w.file.write_all(&w.buf);
            w.buf.clear();
            return;
        }
        let data = Arc::new(std::mem::replace(&mut w.buf, self.take_free_buf()));
        let dlen = data.len() as u64;
        self.flush_ctl
            .q
            .lock()
            .push_back(Handoff { seg: w.seg_id, off, data, fd: fd.unwrap() });
        self.flush_ctl.handed_to.store(off + dlen, Ordering::Release);
        self.flush_ctl.cv.notify_one();
    }

    fn take_free_buf(&self) -> Vec<u8> {
        let mut free = self.flush_ctl.free.lock();
        if let Some(a) = free.pop() {
            if let Ok(mut v) = Arc::try_unwrap(a) {
                v.clear();
                return v;
            }
        }
        Vec::with_capacity(BUF_CAP)
    }

    /// Wait until every appended byte up to `target` (a disk position of the
    /// current segment) has landed. Called under the writer mutex; the
    /// flusher never takes that mutex, so the wait cannot deadlock. The 1 s
    /// timeout only breaks a lost wakeup — write errors retry inside the
    /// flusher forever (loud), the drain cannot spin past a real failure.
    fn drain_flusher(&self, target: u64) {
        let mut q = self.flush_ctl.q.lock();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let pending = self.flush_ctl.flushed.load(Ordering::Acquire) < target
                || !q.is_empty();
            if !pending {
                return;
            }
            if std::time::Instant::now() > deadline {
                eprintln!(
                    "[c-saves] flusher drain stuck: flushed={} target={} queued={}",
                    self.flush_ctl.flushed.load(Ordering::Relaxed),
                    target,
                    q.len()
                );
                return;
            }
            // the 1 s timeout only breaks a lost wakeup — write errors retry
            // inside the flusher forever (loud), the drain cannot spin past
            // a real failure
            self.flush_ctl.cv.wait_while_for(
                &mut q,
                |qd| {
                    self.flush_ctl.flushed.load(Ordering::Acquire) < target
                        || !qd.is_empty()
                },
                std::time::Duration::from_millis(1000),
            );
        }
    }

    /// v0.9.70/71: read through the writer's append state instead of
    /// flushing it. Three zones between `flushed` (disk truth, advanced only
    /// by the flusher thread after a write completes) and `written` (logical
    /// append position): the handoff queue covers [flushed, buf_start), the
    /// active buffer covers [buf_start, written). Record-aligned reads never
    /// straddle zones (append extends buffers by whole records; handoff and
    /// roll swap them whole), so:
    ///   None              — seg is not the writer segment: caller takes the
    ///                       sealed (mmap) path;
    ///   Some(Some(bytes)) — range served (pread when landed — page-cache
    ///                       coherent; queue or buffer slice otherwise);
    ///   Some(None)        — range beyond `written` (absent — the old
    ///                       flush-then-read_exact_at failed the same way).
    /// Lock order: takes the writer mutex ONLY while no segs guard is held —
    /// append() legitimately holds the writer mutex while taking
    /// segs.write() on segment creation/roll, so the reverse nesting would
    /// deadlock (RwLock: writer waits for the reader, reader waits for the
    /// writer). seg_read_body is the only sanctioned entry point.
    fn writer_read_at(&self, seg: u32, off: u64, len: usize) -> Option<Option<Vec<u8>>> {
        let mut wg = self.writer.lock();
        let w = wg.as_mut()?;
        if w.seg_id != seg {
            return None;
        }
        let end = off + len as u64;
        if end > w.written {
            return Some(None);
        }
        let buf_start = w.written - w.buf.len() as u64;
        if off >= buf_start {
            // wholly inside the active append buffer
            let s = w.buf.get((off - buf_start) as usize..(end - buf_start) as usize)?;
            let out = s.to_vec();
            ST_BUFREAD.0.fetch_add(1, Ordering::Relaxed);
            ST_BUFREAD.1.fetch_add(out.len() as u64, Ordering::Relaxed);
            return Some(Some(out));
        }
        let flushed = self.flush_ctl.flushed.load(Ordering::Acquire);
        if end <= flushed {
            // landed — positional read on the writer fd (page-cache
            // coherent with the flusher's write_all), no flush, no stall
            let mut buf = vec![0u8; len];
            use std::os::unix::fs::FileExt;
            return Some(w.file.read_exact_at(&mut buf, off).ok().map(|_| buf));
        }
        // still queued: slice it from its handoff buffer (immutable once
        // handed off; the front entry stays in the queue while the flusher
        // writes it, so the slice is valid for the whole window)
        {
            let q = self.flush_ctl.q.lock();
            for h in q.iter() {
                let he = h.off + h.data.len() as u64;
                if off >= h.off && end <= he {
                    let a = (off - h.off) as usize;
                    let b = (end - h.off) as usize;
                    let out = h.data[a..b].to_vec();
                    ST_BUFREAD.0.fetch_add(1, Ordering::Relaxed);
                    ST_BUFREAD.1.fetch_add(out.len() as u64, Ordering::Relaxed);
                    return Some(Some(out));
                }
            }
        }
        // straddle — impossible for well-formed record reads (the boundary
        // is a record boundary); wait for the flusher to land everything,
        // then pread (holds the writer mutex; the flusher never needs it)
        self.drain_flusher(w.written);
        let mut buf = vec![0u8; len];
        use std::os::unix::fs::FileExt;
        Some(w.file.read_exact_at(&mut buf, off).ok().map(|_| buf))
    }

    /// One lock-ordered read of a segment range: writer-segment ranges read
    /// through the append buffer (no flush), sealed segments mmap. NEVER
    /// call while holding the segs lock — see writer_read_at.
    fn seg_read_body(&self, seg: u32, off: u64, len: usize) -> Option<Vec<u8>> {
        match self.writer_read_at(seg, off, len) {
            None => {
                let segs = self.segs.read();
                let s = segs.get(&seg)?;
                s.read_at(off, len, true)
            }
            Some(b) => b,
        }
    }

    fn append(&self, body: &[u8]) -> std::io::Result<(u32, u64, u32)> {
        let _t = std::time::Instant::now();
        let mut wg = self.writer.lock();
        if wg.is_none() {
            let id = self.next_seg.fetch_add(1, Ordering::SeqCst) as u32;
            let file = self.new_seg(id)?;
            // v0.9.71: the new segment starts at disk position 0 — a stale
            // `flushed` from the previously sealed segment would hand the
            // first buffers off at the WRONG offset (a hole of zeros over
            // the segment head; seal() detaches without resetting it)
            self.flush_ctl.flushed.store(0, Ordering::Release);
            self.flush_ctl.handed_to.store(0, Ordering::Release);
            *wg = Some(Writer { file, seg_id: id, written: 0, buf: Vec::with_capacity(BUF_CAP) });
        }
        let w = wg.as_mut().unwrap();
        if w.written > 0 && w.written + body.len() as u64 > self.cfg.seg_roll {
            // The append buffer holds records whose bytes were already counted
            // in `written` but NOT yet on disk; they belong at
            // written - buf.len() (the file position invariant). Rolling with
            // a seek to `written` wrote them a buffer-length TOO FAR, leaving
            // a hole of zeros over the tail records: batch records decoded
            // rawlen=0 (LEAK slice fail) and blobs decompressed to garbage —
            // every pack then skipped them and the segment drop turned them
            // into permanent dangling references (23,380 missing chunks on
            // the 262k-chunk bigworld run; JJ-corpus benches never roll a
            // segment with a non-empty buffer, so they stayed clean).
            // v0.9.71: the tail goes to the flusher, and the old segment
            // MUST be complete before it detaches — sealed segments are
            // mmap-read, an unwritten tail would read back zeros. The drain
            // holds the writer mutex (the flusher never needs it), then the
            // old inode is fsynced through the writer handle. Rolls are 64
            // MiB apart — the wait costs what the inline write_all used to.
            self.hand_off_buffer(w);
            let target = w.written;
            self.drain_flusher(target);
            let _ = w.file.sync_data();
            // v0.9.132: the just-rolled segment is complete — map it and
            // drop its stored handle NOW. A long import rolls hundreds of
            // segments between sync() calls; leaving the fd open here would
            // still break the 1024-fd default mid-import.
            {
                let old_id = w.seg_id;
                let segs = self.segs.read();
                if let Some(s) = segs.get(&old_id) {
                    s.ensure_mmap();
                }
            }
            self.flush_ctl.flushed.store(0, Ordering::Release);
            self.flush_ctl.handed_to.store(0, Ordering::Release);
            let id = self.next_seg.fetch_add(1, Ordering::SeqCst) as u32;
            let file = self.new_seg(id)?;
            w.file = file;
            w.seg_id = id;
            w.written = 0;
        }
        let mut c = Crc::new();
        c.update(body);
        let crc = c.finalize();
        w.buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        w.buf.extend_from_slice(&crc.to_le_bytes());
        let body_off = w.written + 8;
        w.buf.extend_from_slice(body);
        w.written += 8 + body.len() as u64;
        if w.buf.len() >= BUF_CAP {
            // v0.9.71: the buffer goes to the flusher thread — the writer
            // mutex never covers a disk write. The appending thread used to
            // pay a ~100-300 us write_all here (and every reader stalled
            // behind the same lock for it); now it swaps buffers (memcpy of
            // the fresh one from the free list) and keeps appending.
            self.hand_off_buffer(w);
        }
        if let Some(s) = self.segs.read().get(&w.seg_id) {
            s.total.fetch_add(8 + body.len() as u64, Ordering::Relaxed);
            s.live.fetch_add(8 + body.len() as u64, Ordering::Relaxed);
        }
        self.disk_written.fetch_add(8 + body.len() as u64, Ordering::Relaxed);
        MT_APPEND_NS.fetch_add(_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok((w.seg_id, body_off, body.len() as u32))
    }

    // ---- compression tiers ----

    /// Explicit-level variant (recipe-batch flush): bulk_compress, no
    /// dictionary; caller picks the zstd level. (The hot-slab caller went
    /// RAW in v0.9.39 — dict_id=0xFF sentinel, see flush_hot_slab_group /
    /// decompress.)
    fn compress_tier_level(&self, data: &[u8], level: i32) -> (u8, Vec<u8>) {
        bulk_compress(data, level)
    }

    fn compress_tier(&self, data: &[u8], cold: bool) -> (u8, Vec<u8>) {
        let level = if cold { self.cfg.cold_level } else { self.cfg.hot_level };
        // v0.9.30: the COLD tier is dict-less, matching the pack path
        // (bulk/mt compress are dict-less too). The shared dictionary
        // earns its keep on the HOT tier — small frequent writes where
        // the cross-payload prior actually bites; on the cold tier the
        // generic dictionary only added framing overhead on content that
        // already compresses well at level 6+ (bench_size compact world
        // measured +6% WITH the dict, byte-identical gate corpus). Blobs
        // carry their own dict_id, so dict-framed cold blobs from older
        // stores still decode exactly as stored.
        let dict = if cold { None } else { self.current_dict() };
        let dver = dict.as_ref().map(|(v, _)| *v).unwrap_or(0);
        let key = (self.uid, dver, level);
        let dbuf = dict.as_ref().map(|(_, d)| d.as_slice());
        let run = |slot: &RefCell<Option<CompCtx>>| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().map(|s| s.key) != Some(key) {
                *slot = build_comp(level, dbuf).ok().map(|comp| CompCtx { key, comp });
            }
            match slot.as_mut() {
                Some(ctx) => match ctx.comp.compress(data) {
                    Ok(out) => (dver, out),
                    Err(_) => (0, data.to_vec()),
                },
                None => match zstd::bulk::compress(data, level) {
                    Ok(out) => (0, out),
                    Err(_) => (0, data.to_vec()),
                },
            }
        };
        if cold {
            COLD_C.with(|c| run(c))
        } else {
            HOT_C.with(|c| run(c))
        }
    }

    fn decompress(&self, dict_id: u8, data: &[u8], raw_len: u32) -> Option<Vec<u8>> {
        // 0xFF sentinel = RAW slab stream (v0.9.39): hot slab frames skip the
        // zstd frame entirely — measured 155-220 us per ~34 KiB frame on the
        // bench host INDEPENDENT of level (-3..3), i.e. pure frame machinery,
        // while the hot tier is transient material the pack pass re-stores at
        // the cold level anyway. The drained container is byte-identical; the
        // sentinel can never collide with a real dict id (dict ids are
        // assigned 0..=254, and slabs never carried a dict before this).
        if dict_id == 0xFF {
            return Some(data.to_vec());
        }
        // v0.9.41: LZMA2 cold slab streams (CSAVES_COLD_CODEC=lzma2). Same
        // wire-byte dispatch as the 0xFF raw sentinel — every read path
        // (slab cache, read_blob, batch loads, scan rebuild, pack re-group,
        // verify) is covered by this one hook with zero call-site changes.
        if dict_id == SLAB_CODEC_LZMA2 {
            return lzma2_decompress(data, raw_len as usize);
        }
        // v0.9.91: hashless canon-slab stamps decode with the SAME codecs as
        // their hashed siblings — the stamp only changes the ROW format that
        // parse_slab_v2 walks (identities re-hashed from member bytes).
        if dict_id == SLAB_CODEC_LZMA2_NH {
            return lzma2_decompress_tuned(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_GNH {
            return lzma2_decompress_tuned(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_HYB {
            return lzma2_decompress_tuned(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_TUNE {
            return lzma2_decompress_tuned(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_LC0 {
            return lzma2_decompress_lc0(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_MT {
            return lzma2_mt_decompress(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_MT_NH {
            return lzma2_mt_decompress(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_GMT_NH {
            return lzma2_mt_decompress(data, raw_len as usize);
        }
        if dict_id == SLAB_CODEC_LZMA2_MT_HYB {
            return lzma2_mt_decompress(data, raw_len as usize);
        }
        // v0.9.91: 0xF8 = zstd cold_level fallback carrying hashless rows —
        // decode is the no-dict zstd path (same as dict_id 0), the stamp
        // only routes the row format. 0xF5 = the same for the GLOB family.
        let no_dict = dict_id == 0
            || dict_id == SLAB_CODEC_ZSTD_NH
            || dict_id == SLAB_CODEC_ZSTD_GNH
            || dict_id == SLAB_CODEC_ZSTD_HYB;
        DEC_C.with(|c| {
            let mut slot = c.borrow_mut();
            let key = (self.uid, dict_id);
            if slot.as_ref().map(|s| s.key) != Some(key) {
                // rebuild ONLY on (store, dict) change: the per-call dicts
                // read-lock went away (was hit on every decompressed blob)
                let dec = if no_dict {
                    build_dec(None)
                } else {
                    // scope the read guard BEFORE load_dict_from_disk: the
                    // match temporary would otherwise hold dicts.read()
                    // across the dicts.write() inside the lazy reload ->
                    // same-thread read->write self-deadlock
                    let cached = self.dicts.read().get(&dict_id).map(Arc::clone);
                    let dict = match cached {
                        Some(d) => d,
                        None => self.load_dict_from_disk(dict_id)?, // lazy reload
                    };
                    build_dec(Some(&dict))
                }
                .ok()?;
                *slot = Some(DecCtx { key, dec });
            }
            slot.as_mut()?.dec.decompress(data, raw_len as usize).ok()
        })
    }

    // ---- blob mgmt ----

    /// Returns (already_existed, blob_id). Refcount is handled by recipes.
    fn ensure_blob(&self, h: Hash, raw: &[u8], cold: bool) -> Result<(bool, u32), String> {
        if let Some(loc) = self.blobs.read().get(&h) {
            self.dedup_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((true, loc.id));
        }
        let (dict_id, comp) = self.compress_tier(raw, cold);
        let id = self.next_blob_id.fetch_add(1, Ordering::Relaxed) as u32;
        let mut body = Vec::with_capacity(30 + comp.len());
        body.push(4u8);
        body.push(dict_id);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
        body.extend_from_slice(&(h as u64).to_le_bytes());
        body.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        body.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        body.extend_from_slice(&comp);
        let (seg, off, _len) = self.append(&body).map_err(|e| e.to_string())?;
        self.blobs.write().insert(h, BlobLoc {
            seg, off, comp_len: comp.len() as u32, raw_len: raw.len() as u32,
            dict_id, refs: 0, id,
            slab: false, cold,
            share: 0, slab_off: 0, slab_raw: 0, slab_comp: 0,
        });
        self.ids.write().insert(id, h);
        self.dict_sample(raw);
        Ok((false, id))
    }

    /// Import-path batching: ONE hot-tier slab frame instead of one zstd
    /// frame per section. The per-section bulk zstd call dominated the
    /// ensure stage (~130 small calls per chunk); a single frame per chunk
    /// removes the per-call overhead AND hands zstd the whole-chunk window
    /// (cross-section matches inside one chunk compress immediately, before
    /// the pack pass ever sees the bytes).
    ///
    /// Wire format = SLAB V2 (kind 8) + the 0x40 hot-tier bit. No GLOB
    /// variant here: the write path stays lean, the cold re-pack re-decides
    /// the form with a 4-8 MiB window (the same end state the individual
    /// pipeline produced). Dedup stays content-pure: map hits and in-batch
    /// duplicates never enter the frame.
    fn ensure_blobs_batch<'a>(&self, items: &[(Hash, &'a [u8])]) -> Result<(), String> {
        let _tm = std::time::Instant::now();
        let mut misses: Vec<(Hash, u32, &'a [u8])> = Vec::with_capacity(items.len());
        let mut seen: std::collections::HashSet<Hash, RawBuild> =
            std::collections::HashSet::with_capacity_and_hasher(items.len(), RawBuild);
        {
            let blobs = self.blobs.read();
            for (h, raw) in items {
                if blobs.contains_key(h) {
                    self.dedup_hits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if !seen.insert(*h) {
                    continue; // in-batch duplicate of an earlier miss
                }
                misses.push((*h, 0, raw));
            }
        }
        ENSX_MAP.0.fetch_add(_tm.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_MAP.1.fetch_add(1, Ordering::Relaxed);
        let raw_total: usize = misses.iter().map(|m| m.2.len()).sum();
        if misses.len() < HOT_SLAB_MIN_SECS || raw_total < HOT_SLAB_MIN_RAW {
            let _t = std::time::Instant::now();
            let r = (|| -> Result<(), String> {
            for (h, _, raw) in &misses {
                self.ensure_blob(*h, raw, false)?;
            }
            Ok(())
            })();
            ENSX_PERB.0.fetch_add(_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            ENSX_PERB.1.fetch_add(1, Ordering::Relaxed);
            r?;
            return Ok(());
        }
        for m in &mut misses {
            m.1 = self.next_blob_id.fetch_add(1, Ordering::Relaxed) as u32;
        }
        let _td = std::time::Instant::now();
        for (_, _, raw) in &misses {
            self.dict_sample(raw);
        }
        ENSX_DSMP.0.fetch_add(_td.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_DSMP.1.fetch_add(1, Ordering::Relaxed);
        // split into slab-sized groups (same cap rule as the pack path)
        let slab_cap = if self.whole_mode.load(Ordering::Relaxed) {
            self.cfg.slab_max_raw_whole
        } else {
            self.cfg.slab_max_raw
        };
        let mut group: Vec<(Hash, u32, &[u8])> = Vec::new();
        let mut group_raw = 24usize; // entry-table floor (pack-path rule)
        for m in misses {
            let need = 24 + m.2.len();
            if !group.is_empty() && group_raw + need > slab_cap {
                self.flush_hot_slab_group(std::mem::take(&mut group))?;
                group_raw = 24;
            }
            group_raw += need;
            group.push(m);
        }
        if !group.is_empty() {
            self.flush_hot_slab_group(group)?;
        }
        Ok(())
    }

    /// Write one hot-tier slab frame: SLAB V2 stream (varint zigzag
    /// id-delta + varint len + 16B hash per member, raws concatenated),
    /// stored RAW since v0.9.39 (dict_id=0xFF sentinel, no zstd frame): the
    /// hot tier is transient material the pack pass re-stores at the cold
    /// level, and the per-frame zstd machinery measured 155-220 us on a
    /// ~34 KiB frame independent of level — pure overhead on the write path.
    /// NO dictionary, NO GLOB variant (the write path stays lean; the cold
    /// re-pack re-decides the form with a 4-8 MiB window — the drained
    /// container is byte-identical to the compressed-hot pipeline). Fresh
    /// members: no old-location live accounting (their bytes were never on
    /// disk before this record).
    fn flush_hot_slab_group(&self, group: Vec<(Hash, u32, &[u8])>) -> Result<(), String> {
        let _ts = std::time::Instant::now();
        let n = group.len();
        // v0.9.40: the 12-byte header is RESERVED up front and the body is
        // built inside it — the old path assembled [tab][raws] and then
        // splice(0..0) memmove'd the whole ~150 KiB stream to make room for
        // the header. Byte-identical output, one full-frame memmove gone.
        const SLAB_HDR: usize = 12; // non-GLOB slab v2 header: kind,dict,cl,raw,n
        let raws_total: usize = group.iter().map(|g| g.2.len()).sum();
        let mut body: Vec<u8> = Vec::with_capacity(SLAB_HDR + n * 24 + raws_total);
        body.resize(SLAB_HDR, 0);
        let mut prev_id: i64 = 0;
        for (h, id, raw) in &group {
            put_u64(&mut body, zigzag(*id as i64 - prev_id));
            prev_id = *id as i64;
            put_u64(&mut body, raw.len() as u64);
            body.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
            body.extend_from_slice(&(*h as u64).to_le_bytes());
        }
        let tab_len = (body.len() - SLAB_HDR) as u32;
        for (_, _, raw) in &group {
            body.extend_from_slice(raw);
        }
        ENSX_SBUILD.0.fetch_add(_ts.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_SBUILD.1.fetch_add(1, Ordering::Relaxed);
        let _tc = std::time::Instant::now();
        // v0.9.39: RAW stream — no zstd call at all (dict_id=0xFF sentinel;
        // see decompress()). The slab header is patched IN PLACE in front of
        // the stream (saves a full-frame memcpy per flush; the only remaining
        // copy is append's into the segment buffer).
        body[0] = 8u8 | SLAB_KIND_HOT;
        body[1] = 0xFF; // RAW sentinel
        body[2..6].copy_from_slice(&((tab_len as usize + raws_total) as u32).to_le_bytes());
        body[6..10].copy_from_slice(&((tab_len as usize + raws_total) as u32).to_le_bytes());
        body[10..12].copy_from_slice(&(n as u16).to_le_bytes());
        ENSX_SCOMP.0.fetch_add(_tc.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_SCOMP.1.fetch_add(1, Ordering::Relaxed);
        let _ta = std::time::Instant::now();
        let raw_total = (tab_len as usize + raws_total) as u32;
        let dict_id: u8 = 0xFF;
        let blen = body.len() as u64;
        let (seg, off, _) = self.append(&body).map_err(|e| e.to_string())?;
        let share = ((8 + blen) / n as u64).min(u32::MAX as u64) as u32;
        let last_share = (8 + blen) - share as u64 * (n as u64 - 1) as u64;
        let cnt = group.len();
        let _ti = std::time::Instant::now();
        {
            let mut blobs = self.blobs.write();
            // one ids guard for the whole group (was acquired PER MEMBER —
            // 130 lock round-trips per chunk, real MT contention on 2 threads)
            let mut ids = self.ids.write();
            // single pass: slab_off is known at insert time (cursor walks
            // the member raws in group order starting at the table end) —
            // the old code inserted slab_off: 0 and then re-probed every
            // member with blobs.get_mut in a second map walk (~130 hash
            // lookups per chunk for values it already had in hand).
            let mut cursor = tab_len;
            for (i, (h, id, raw)) in group.iter().enumerate() {
                blobs.entry(*h).or_insert(BlobLoc {
                    seg,
                    off,
                    comp_len: raw.len() as u32,
                    raw_len: raw.len() as u32,
                    dict_id,
                    refs: 0,
                    id: *id,
                    slab: true,
                    cold: false, // hot tier: the pack pass may re-group these
                    share: if i + 1 == cnt {
                        last_share.min(u32::MAX as u64) as u32
                    } else {
                        share
                    },
                    slab_off: cursor,
                    slab_raw: raw_total,
                    slab_comp: raw_total, // RAW frame: stream len == compressed len
                });
                ids.insert(*id, *h);
                cursor += raw.len() as u32;
            }
        }
        MT_SLABINS_NS.fetch_add(_ti.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_SAPPND.0.fetch_add(_ta.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_SAPPND.1.fetch_add(1, Ordering::Relaxed);
        ENSX_SLAB.0.fetch_add(_ts.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ENSX_SLAB.1.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn bump_recipe_refs(&self, rec: &Recipe) {
        let _t = std::time::Instant::now();
        {
            let mut blobs = self.blobs.write();
            for h in rec.blob_hashes() {
                if let Some(loc) = blobs.get_mut(&h) {
                    loc.refs += 1;
                }
            }
        }
        // v0.9.107: the inline tail's dict version is a compressed-data
        // reference outside the blobs map — count it per recipe instance.
        if let Tail::Inline { dict, .. } = &rec.tail {
            if *dict != 0 {
                *self.dict_refs.lock().entry(*dict).or_default() += 1;
            }
        }
        MT_BUMP_NS.fetch_add(_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    fn drop_recipe_refs(&self, rec: &Recipe) {
        let _t = std::time::Instant::now();
        {
            let mut blobs = self.blobs.write();
            for h in rec.blob_hashes() {
                let evict = {
                    let Some(loc) = blobs.get_mut(&h) else { continue };
                    loc.refs = loc.refs.saturating_sub(1);
                    loc.refs == 0
                };
                if evict {
                    if let Some(loc) = blobs.remove(&h) {
                        self.ids.write().remove(&loc.id);
                        if let Some(s) = self.segs.read().get(&loc.seg) {
                            s.live.fetch_sub(loc.body_len(), Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        // v0.9.107: the matching inline-tail dict release (saturating — a
        // drop must never resurrect a version the bump side never saw).
        // The zero entry leaves the map: gc_dicts' predicate treats an
        // ABSENT version as unreferenced, and the census shows {} not {v:0}.
        if let Tail::Inline { dict, .. } = &rec.tail {
            if *dict != 0 {
                let mut refs = self.dict_refs.lock();
                if let Some(e) = refs.get_mut(dict) {
                    *e = e.saturating_sub(1);
                    if *e == 0 {
                        refs.remove(dict);
                    }
                }
            }
        }
        MT_DROP_NS.fetch_add(_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Parse a slab record's compressed stream into (id, raw_len, hash) entries.
    fn parse_slab(
        &self,
        dict_id: u8,
        comp: &[u8],
        raw_total: u32,
        n: usize,
    ) -> Option<Vec<(u32, u32, Hash)>> {
        let raw = self.decompress(dict_id, comp, raw_total)?;
        if raw.len() < n * 24 {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        let mut p = 0usize;
        for _ in 0..n {
            let bid = u32::from_le_bytes(raw[p..p + 4].try_into().ok()?);
            let rl = u32::from_le_bytes(raw[p + 4..p + 8].try_into().ok()?);
            let hi = u64::from_le_bytes(raw[p + 8..p + 16].try_into().ok()?);
            let lo = u64::from_le_bytes(raw[p + 16..p + 24].try_into().ok()?);
            p += 24;
            out.push((bid, rl, ((hi as u128) << 64) | lo as u128));
        }
        let total_raw: u64 = out.iter().map(|(_, rl, _)| *rl as u64).sum();
        if raw.len() != p + total_raw as usize {
            return None;
        }
        Some(out)
    }

    /// SLAB V2 entry table: n × [varint zigzag(id delta)][varint raw len]
    /// [16B hash], then concatenated member raws. Returns the members plus
    /// the byte length of the entry table (= offset of the first raw).
    /// v0.9.91: the hashless stamps (0xFA/0xF9/0xF8) drop the 16 B hash
    /// column from the wire (-20.4% of the stream on the JJ corpus); the
    /// identities are recomputed by xxh3_128 over each member's raw bytes —
    /// for CSEC4/shift-ref members the dedup key IS hash_of(stored bytes),
    /// so the rebuilt map is byte-identical to the hashed-wire one. GLOB
    /// slabs never mint these stamps (their gid bytes hash differently).
    fn parse_slab_v2(
        &self,
        dict_id: u8,
        comp: &[u8],
        raw_total: u32,
        n: usize,
    ) -> Option<(Vec<(u32, u32, Hash)>, usize)> {
        let hashless = matches!(
            dict_id,
            SLAB_CODEC_LZMA2_NH
                | SLAB_CODEC_LZMA2_MT_NH
                | SLAB_CODEC_ZSTD_NH
                | SLAB_CODEC_LZMA2_GNH
                | SLAB_CODEC_LZMA2_GMT_NH
                | SLAB_CODEC_ZSTD_GNH
        );
        // v0.9.113: hybrid rows — n-bit bitmap at the head, per-row hash
        // presence. Bitmap-0 rows recompute exactly like the hashless
        // stamps; bitmap-1 rows carry the stored write-time hash.
        let hybrid = matches!(
            dict_id,
            SLAB_CODEC_LZMA2_HYB | SLAB_CODEC_LZMA2_MT_HYB | SLAB_CODEC_ZSTD_HYB
        );
        let _dbg = std::env::var("CSAVES_SCAN_DEBUG").as_deref() == Ok("1");
        let _t0 = std::time::Instant::now();
        let raw = match self.decompress(dict_id, comp, raw_total) {
            Some(r) => r,
            None => {
                // v0.9.113: name the decode failure — a silent None here turns
                // the whole slab into a torn-tail truncation downstream.
                eprintln!(
                    "[c-saves] slab parse: frame decode failed stamp={dict_id:#04x} n={n} raw_total={raw_total}"
                );
                return None;
            }
        };
        let _t_dec = _t0.elapsed().as_nanos() as u64;
        let _t1 = std::time::Instant::now();
        let mut out = Vec::with_capacity(n);
        let mut p = 0usize;
        let bitmap: Vec<u8> = if hybrid {
            let bl = n.div_ceil(8);
            let bm = raw.get(0..bl)?.to_vec();
            p = bl;
            bm
        } else {
            Vec::new()
        };
        let mut prev: i64 = 0;
        for i in 0..n {
            let d = unzigzag(get_u64(&raw, &mut p)?);
            let bid = (prev + d) as u32;
            prev = prev + d;
            let rl = get_u64(&raw, &mut p)? as u32;
            let has_hash = if hybrid {
                bitmap[i / 8] >> (i % 8) & 1 == 1
            } else {
                !hashless
            };
            let h = if !has_hash {
                0u128 // placeholder; recomputed from the member body below
            } else {
                if raw.len() < p + 16 {
                    return None;
                }
                let hi = u64::from_le_bytes(raw[p..p + 8].try_into().ok()?);
                let lo = u64::from_le_bytes(raw[p + 8..p + 16].try_into().ok()?);
                p += 16;
                ((hi as u128) << 64) | lo as u128
            };
            out.push((bid, rl, h));
        }
        let _t_tab = _t1.elapsed().as_nanos() as u64;
        let total_raw: u64 = out.iter().map(|(_, rl, _)| *rl as u64).sum();
        if raw.len() != p + total_raw as usize {
            eprintln!(
                "[c-saves] slab parse: length mismatch stamp={dict_id:#04x} n={n} raw={} tab={} bodies={total_raw} (expected {})",
                raw.len(),
                p,
                p + total_raw as usize
            );
            return None;
        }
        let _t_re0 = std::time::Instant::now();
        if hashless || hybrid {
            // v0.9.125: the identity recompute IS the reopen scan's pole —
            // measured 251 ms of the 290 ms 192x192 overworld open (17.7 us
            // glob reconstruction + 22.1 us canonical re-encode per member,
            // 6317 members). The rows are INDEPENDENT: precompute each row's
            // byte range, snapshot the registry ONCE (immutable for the
            // scope — the scan runs at open, before any writer thread
            // exists), and recompute across the cores.
            let ranges: Vec<(usize, usize)> = {
                let mut q = p;
                out.iter()
                    .map(|e| {
                        let r = (q, q + e.1 as usize);
                        q = r.1;
                        r
                    })
                    .collect()
            };
            let _t_snap = std::time::Instant::now();
            let reg = self.glob_reg_snapshot();
            let snap_ns = _t_snap.elapsed().as_nanos() as u64;
            let results: std::sync::Mutex<Vec<Option<Hash>>> =
                std::sync::Mutex::new((0..out.len()).map(|_| None).collect());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let cores = std::thread::available_parallelism()
                .map(|c| c.get())
                .unwrap_or(1);
            std::thread::scope(|sc| {
                let results = &results;
                let next = &next;
                let reg = &reg;
                let raw = &raw;
                let ranges = &ranges;
                let out_ref = &out;
                for _ in 0..cores {
                    sc.spawn(move || loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= out_ref.len() {
                            break;
                        }
                        if out_ref[i].2 != 0 {
                            // hybrid bitmap-1 row: the stored write-time hash
                            // IS the identity (the pack proved the derivation
                            // drifts here)
                            continue;
                        }
                        let (qs, end) = ranges[i];
                        if raw.len() < end {
                            results.lock().unwrap()[i] = None;
                            continue;
                        }
                        let bytes = &raw[qs..end];
                        // Identity must equal the WRITE-TIME dedup key exactly.
                        // v0.9.93: 0xCB/0xCC GLOB members reconstruct their
                        // canonical form over the persistent registry (loaded
                        // before scan; glob_par measured 0 divergences) and
                        // hash it; CSEC3/4 + 0xC9 shift-ref members are keyed
                        // by hash_of(stored bytes); fallback NBT members
                        // (tails) are keyed structurally, which
                        // structural_hash_wire recomputes without a parse.
                        // v0.9.127: glob_member_identity = the fused
                        // derivation (rebuild decode half -> canonical
                        // encoder directly) with the two-step
                        // rebuild + re-encode as the fallback; a refusal is
                        // real corruption — fail the parse LOUDLY, never
                        // mint a wrong identity.
                        let h = match bytes.first() {
                            Some(&0xCB) | Some(&0xCC) => {
                                match chunknbt::glob_member_identity(bytes, reg) {
                                    Some(canon) => Some(xxhash_rust::xxh3::xxh3_128(&canon)),
                                    None => {
                                        eprintln!(
                                            "[c-saves] slab parse: identity derivation refused, {}-B glob member reg={} stamp={dict_id:#04x} head={:02x?}",
                                            bytes.len(),
                                            reg.len(),
                                            &bytes[..bytes.len().min(12)],
                                        );
                                        None
                                    }
                                }
                            }
                            Some(&0xC7) | Some(&0xC8) | Some(&0xC9) => {
                                Some(xxhash_rust::xxh3::xxh3_128(bytes))
                            }
                            Some(&0x0A) => Some(match chunknbt::structural_hash_wire(bytes) {
                                Some(h) => h,
                                None => match fastnbt::from_bytes::<fastnbt::Value>(bytes) {
                                    Ok(v) => chunknbt::structural_hash(&v),
                                    Err(_) => xxhash_rust::xxh3::xxh3_128(bytes),
                                },
                            }),
                            _ => Some(xxhash_rust::xxh3::xxh3_128(bytes)),
                        };
                        results.lock().unwrap()[i] = h;
                    });
                }
            });
            // merge: any None = a row failed its identity derivation — the
            // parse fails LOUDLY (the torn-tail truncation downstream names
            // the slab; the eprintlns above name the member)
            let merged = results.into_inner().unwrap();
            let mut bad: Option<usize> = None;
            for (i, e) in out.iter_mut().enumerate() {
                match merged[i] {
                    Some(h) => e.2 = h,
                    None => {
                        if e.2 == 0 {
                            bad = Some(i);
                        }
                    }
                }
            }
            if let Some(i) = bad {
                eprintln!(
                    "[c-saves] slab parse: identity row {i} failed stamp={dict_id:#04x} n={n} — truncating the segment here"
                );
                return None;
            }
            if _dbg {
                eprintln!(
                    "[slab-dbg] stamp={dict_id:#04x} n={n} decode={_t_dec} tab={_t_tab} reid={} ns (reg snapshot {snap_ns} ns, cores {cores})",
                    _t_re0.elapsed().as_nanos() as u64,
                );
            }
        }
        Some((out, p))
    }

    /// DIAGNOSTIC: cross-check every slab entry in the blobs map against the
    /// ON-DISK slab it points at. For each (seg, off) group: parse the slab
    /// header + entry table (the disk ground truth, same code as scan()) and
    /// require (a) the map hash is IN the table and (b) the table's member
    /// offset/len equal the map's slab_off/raw_len. Returns violation lines
    /// (empty = clean). This is the invariant whose violation produced the
    /// "map points into a slab whose entry table lacks the hash" forensics.
    pub fn slab_invariant_scan(&self) -> Vec<String> {
        let mut out = Vec::new();
        // group slab map entries by slab location
        let mut groups: HashMap<(u32, u64), Vec<(Hash, BlobLoc)>> = HashMap::new();
        {
            let blobs = self.blobs.read();
            for (h, l) in blobs.iter() {
                if l.slab {
                    groups.entry((l.seg, l.off)).or_default().push((*h, *l));
                }
            }
        }
        let segs = self.segs.read();
        for ((seg_id, off), members) in groups {
            let Some(seg) = segs.get(&seg_id) else {
                out.push(format!(
                    "slab @({seg_id},{off}): SEGMENT MISSING, {n} map refs",
                    n = members.len()
                ));
                continue;
            };
            let Some(hdr) = seg.read_at(off, 12, false) else {
                out.push(format!("slab @({seg_id},{off}): header unreadable"));
                continue;
            };
            let kind = hdr[0] & 0x3f; // 0x80 = GLOB, 0x40 = hot tier
            if kind != 5 && kind != 8 {
                out.push(format!("slab @({seg_id},{off}): kind {kind} not a slab"));
                continue;
            }
            let dict_id = hdr[1];
            let hlen = if hdr[0] & 0x80 != 0 { 13usize } else { 12usize };
            let cl = u32::from_le_bytes(hdr[2..6].try_into().unwrap()) as usize;
            let raw_total = u32::from_le_bytes(hdr[6..10].try_into().unwrap());
            let n = u16::from_le_bytes(hdr[10..12].try_into().unwrap()) as usize;
            let Some(data) = seg.read_at(off + hlen as u64, cl, false) else {
                out.push(format!("slab @({seg_id},{off}): body unreadable cl={cl}"));
                continue;
            };
            let parsed = if kind == 5 {
                self.parse_slab(dict_id, &data, raw_total, n)
                    .map(|e| (e, n * 24))
            } else {
                self.parse_slab_v2(dict_id, &data, raw_total, n)
            };
            let Some((entries, tab_len)) = parsed else {
                out.push(format!("slab @({seg_id},{off}): ENTRY TABLE UNPARSEABLE n={n}"));
                continue;
            };
            // disk ground truth: hash -> (offset in raw, len)
            let mut disk: HashMap<Hash, (u32, u32)> = HashMap::new();
            let mut cursor = tab_len as u32;
            for (_bid, rl, h) in &entries {
                disk.insert(*h, (cursor, *rl));
                cursor += *rl;
            }
            for (h, l) in &members {
                match disk.get(h) {
                    None => {
                        // v0.9.95 debug: name the member's stamp + first bytes
                        // so a recompute misroute is identifiable from the
                        // violation alone
                        let probe = match self.decompress(dict_id, &data, raw_total) {
                            Some(raw) => {
                                let so = l.slab_off as usize;
                                let eo = (so + 8.min(l.raw_len as usize)).min(raw.len());
                                raw.get(so..eo)
                                    .map(|b| format!("{b:02x?}"))
                                    .unwrap_or_default()
                            }
                            None => "?".into(),
                        };
                        out.push(format!(
                            "slab @({seg_id},{off}): map hash {h:016x} NOT IN entry table (n={n}) stamp={dict_id:02x} len={} head={probe}",
                            l.raw_len
                        ))
                    }
                    Some(&(doff, dlen)) => {
                        if l.slab_off != doff || l.raw_len != dlen {
                            out.push(format!(
                                "slab @({seg_id},{off}): hash {h:016x} map (soff={}, raw={}) != disk (soff={doff}, raw={dlen})",
                                l.slab_off, l.raw_len
                            ));
                        }
                    }
                }
            }
        }
        out
    }

    /// DIAGNOSTIC: walk every on-disk slab to member level — decompress,
    /// parse the entry table (varint rows, hash columns per stamp family),
    /// slice member bodies and classify them. NO identity recompute: the
    /// GLOB hashless identity path is expensive and the class walk only
    /// needs the bytes. Slabs that fail to parse carry failed=true.
    fn slab_disk_walk(&self) -> Vec<SlabMemberWalk> {
        use std::collections::HashMap as Map;
        let mut groups: Map<(u32, u64), ()> = Map::new();
        {
            let blobs = self.blobs.read();
            for l in blobs.values() {
                if l.slab {
                    groups.insert((l.seg, l.off), ());
                }
            }
        }
        let segs = self.segs.read();
        let mut out = Vec::with_capacity(groups.len());
        for ((seg_id, off), ()) in groups.iter() {
            let Some(seg) = segs.get(seg_id) else { continue };
            let Some(hdr) = seg.read_at(*off, 13, false) else { continue };
            let kind = hdr[0] & 0x3f;
            if kind != 5 && kind != 8 {
                continue;
            }
            let dict_id = hdr[1];
            let hlen = if hdr[0] & 0x80 != 0 { 13usize } else { 12usize };
            let cl = u32::from_le_bytes(hdr[2..6].try_into().unwrap()) as usize;
            let raw_total = u32::from_le_bytes(hdr[6..10].try_into().unwrap());
            let n = u16::from_le_bytes(hdr[10..12].try_into().unwrap()) as usize;
            let Some(data) = seg.read_at(*off + hlen as u64, cl, false) else { continue };
            let mut w = SlabMemberWalk {
                seg: *seg_id,
                off: *off,
                stamp: dict_id,
                comp_len: cl,
                raw_total,
                n,
                table_len: 0,
                failed: false,
                members: Vec::new(),
                hashes: Vec::new(),
            };
            let hashless = slab_stamp_hashless(dict_id);
            let hybrid = matches!(
                dict_id,
                SLAB_CODEC_LZMA2_HYB | SLAB_CODEC_LZMA2_MT_HYB | SLAB_CODEC_ZSTD_HYB
            );
            let Some(raw) = self.decompress(dict_id, &data, raw_total) else {
                w.failed = true;
                out.push(w);
                continue;
            };
            // phase 1: the contiguous entry table ([bid varint][rl varint]
            // [+16 B hash when the stamp carries hashes]; bodies follow as
            // one run — exactly parse_slab_v2's two-phase walk; hybrid rows
            // prefix an n-bit bitmap and decide per row)
            let mut p = 0usize;
            let bitmap = if hybrid {
                let bl = n.div_ceil(8);
                let bm = raw.get(0..bl).map(|b| b.to_vec()).unwrap_or_default();
                p = bl;
                bm
            } else {
                Vec::new()
            };
            let mut prev: i64 = 0;
            let mut lens: Vec<u32> = Vec::with_capacity(n);
            let mut hashes: Vec<u128> = Vec::with_capacity(n);
            let mut ok = true;
            for i in 0..n {
                let d = match get_u64(&raw, &mut p) {
                    Some(d) => d,
                    None => {
                        ok = false;
                        break;
                    }
                };
                prev += unzigzag(d);
                let rl = match get_u64(&raw, &mut p) {
                    Some(v) => v as u32,
                    None => {
                        ok = false;
                        break;
                    }
                };
                let has_hash = if hybrid {
                    bitmap.get(i / 8).copied().unwrap_or(0) >> (i % 8) & 1 == 1
                } else {
                    !hashless
                };
                if has_hash {
                    if raw.len() < p + 16 {
                        ok = false;
                        break;
                    }
                    let hi = u64::from_le_bytes(raw[p..p + 8].try_into().unwrap());
                    let lo = u64::from_le_bytes(raw[p + 8..p + 16].try_into().unwrap());
                    hashes.push(((hi as u128) << 64) | lo as u128);
                    p += 16;
                } else {
                    hashes.push(0);
                }
                lens.push(rl);
            }
            if !ok {
                w.failed = true;
                out.push(w);
                continue;
            }
            w.table_len = p;
            w.hashes = hashes;
            let total_raw: u64 = lens.iter().map(|&r| r as u64).sum();
            if raw.len() != p + total_raw as usize {
                w.failed = true;
                out.push(w);
                continue;
            }
            // phase 2: bodies (prefix sums from the table end)
            let mut q = p;
            for rl in lens {
                let end = q + rl as usize;
                w.members
                    .push((slab_member_class(&raw[q..end]), raw[q..end].to_vec()));
                q = end;
            }
            out.push(w);
        }
        out
    }

    /// DIAGNOSTIC: per-class slab member byte attribution. Walks every
    /// on-disk slab the way slab_invariant_scan does (header + entry table +
    /// bodies, NO identity recompute — the cheap table walk only) and sums
    /// each member's raw bytes under a content-derived class:
    /// csec3/csec4 (by dense/RLE/RLE-transposed data form + light collapse
    /// bits), glob by gform (0..5), shift-ref (0xC9), tail NBT (0x0A),
    /// other. Also reports the REAL entry-table bytes (the varint rows the
    /// walk consumed) and the compressed cost per stamp family.
    pub fn slab_member_attribution_json(&self) -> String {
        use std::collections::HashMap as Map;
        let walks = self.slab_disk_walk();
        let mut cls_raw: Map<&str, u64> = Map::new();
        let mut cls_n: Map<&str, u64> = Map::new();
        let mut stamps: Map<&str, u64> = Map::new();
        let mut tab_bytes = (0u64, 0u64, 0u64); // hashed, hashless, hybrid
        let mut slab_comp_total = 0u64;
        let mut slab_raw_total = 0u64;
        let mut unparseable = 0u64;
        for w in &walks {
            slab_comp_total += w.comp_len as u64;
            slab_raw_total += w.raw_total as u64;
            let hashless = slab_stamp_hashless(w.stamp);
            if hashless {
                tab_bytes.1 += w.table_len as u64;
            } else if matches!(
                w.stamp,
                SLAB_CODEC_LZMA2_HYB | SLAB_CODEC_LZMA2_MT_HYB | SLAB_CODEC_ZSTD_HYB
            ) {
                tab_bytes.2 += w.table_len as u64;
            } else {
                tab_bytes.0 += w.table_len as u64;
            }
            let fam: &str = match w.stamp {
                0xFE | 0xFD | 0xFC => "lzma_h",
                0xFA | 0xF9 => "lzma_nh",
                0xF7 | 0xF6 => "lzma_gh",
                0xF5 => "zstd_gh",
                0xF8 => "zstd_nh",
                0xF4 | 0xF3 => "lzma_hyb",
                0xF2 => "zstd_hyb",
                0x00 => "zstd_h",
                _ => "other",
            };
            *stamps.entry(fam).or_default() += w.comp_len as u64;
            if w.failed {
                unparseable += 1;
                continue;
            }
            for (cls, body) in &w.members {
                *cls_raw.entry(cls.as_str()).or_default() += body.len() as u64;
                *cls_n.entry(cls.as_str()).or_default() += 1;
            }
        }
        let mut s = String::with_capacity(1024);
        s.push('{');
        let mut ks: Vec<_> = cls_raw.keys().collect();
        ks.sort();
        for k in &ks {
            let r = cls_raw[*k];
            let c = cls_n[*k];
            let est = if slab_raw_total > 0 {
                (r as f64 / slab_raw_total as f64 * slab_comp_total as f64) as u64
            } else {
                0
            };
            s.push_str(&format!(r#""{k}":{{"n":{c},"raw":{r},"est_comp":{est}}},"#));
        }
        s.push_str(&format!(
            r#""tab_hashed":{},"tab_hashless":{},"tab_hybrid":{},"#,
            tab_bytes.0, tab_bytes.1, tab_bytes.2
        ));
        let mut ss: Vec<_> = stamps.iter().map(|(k, v)| format!(r#""{k}":{v}"#)).collect();
        ss.sort();
        s.push_str(&format!(r#""stamp_comp":{{{}}},"#, ss.join(",")));
        s.push_str(&format!(
            r#""slab_comp":{slab_comp_total},"slab_raw":{slab_raw_total},"unparseable":{unparseable}}}"#
        ));
        s
    }

    /// DIAGNOSTIC: per-class member body streams (concatenated in slab
    /// disk order). Same walk as slab_member_attribution_json; the caller
    /// re-compresses a class independently to price its REAL compressed
    /// cost (the proportional raw-share estimate misleads when classes
    /// compress at different ratios).
    pub fn slab_class_streams(&self) -> Vec<(String, Vec<u8>)> {
        use std::collections::HashMap as Map;
        let walks = self.slab_disk_walk();
        let mut streams: Map<String, Vec<u8>> = Map::new();
        for w in &walks {
            if w.failed {
                continue;
            }
            for (cls, body) in &w.members {
                streams.entry(cls.clone()).or_default().extend_from_slice(body);
            }
        }
        let mut out: Vec<(String, Vec<u8>)> = streams.into_iter().collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// DIAGNOSTIC: every slab member individually, as (class, body). The
    /// per-member view lets experiments train dictionaries on real member
    /// boundaries (the class stream concat does not).
    pub fn slab_members_by_class(&self) -> Vec<(String, Vec<u8>)> {
        let walks = self.slab_disk_walk();
        let mut out = Vec::new();
        for w in &walks {
            if w.failed {
                continue;
            }
            out.extend(w.members.iter().cloned());
        }
        out
    }

    /// DIAGNOSTIC: every slab member as (class, stamp, stored identity
    /// hash, body) in disk order — hashed stamps carry the tab hash,
    /// hashless rows report 0.
    pub fn slab_members_with_hashes(&self) -> Vec<(String, u8, u128, Vec<u8>)> {
        let walks = self.slab_disk_walk();
        let mut out = Vec::new();
        for w in &walks {
            if w.failed {
                continue;
            }
            for (i, (cls, body)) in w.members.iter().enumerate() {
                out.push((
                    cls.clone(),
                    w.stamp,
                    w.hashes.get(i).copied().unwrap_or(0),
                    body.clone(),
                ));
            }
        }
        out
    }

    /// DIAGNOSTIC (temporary): stamp x zero-hash census across all slabs.
    pub fn slab_tab_head_json(&self) -> String {
        use std::collections::BTreeMap;
        let mut m: BTreeMap<u8, (u64, u64, u64)> = BTreeMap::new(); // stamp -> (slabs, members, zero_hash_members)
        for w in &self.slab_disk_walk() {
            if w.failed {
                continue;
            }
            let e = m.entry(w.stamp).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 += w.members.len() as u64;
            e.2 += w.hashes.iter().filter(|&&h| h == 0).count() as u64;
        }
        let mut s = String::from("{");
        for (st, (sl, n, z)) in &m {
            s.push_str(&format!(r#""{:02x}":{{"slabs":{sl},"members":{n},"zero_hash":{z}}},"#, st));
        }
        s.push_str("\"end\":0}");
        s
    }

    /// DIAGNOSTIC: the per-member hashless-GLOB gate census. For every
    /// 0xCB/0xCC member riding a HASHED or HYBRID glob stamp this runs the
    /// EXACT scan-side identity derivation — reconstruct over the persisted
    /// (append-only) registry, canonical re-encode, xxh3_128 — and compares
    /// against the stored write-time identity hash. Hashed slabs size the
    /// per-member hybrid win (stable rows drop the 16 B hash column,
    /// unstable rows keep it); hybrid slabs verify the SHIPPED mask: every
    /// bitmap-1 row must still derive-verify (or it is the divergent class
    /// the pack kept hashed), every bitmap-0 row is counted hashless (its
    /// stored hash is gone — the derivation IS the identity).
    pub fn glob_hashless_gate_json(&self) -> String {
        let mut pass = 0u64;
        let mut fail_reconstruct = 0u64;
        let mut fail_drift = 0u64;
        let mut nonconv = 0u64;
        let mut hashed_glob_members = 0u64;
        let mut hashed_tab_raw = 0u64;
        let mut glob_tab_raw = 0u64;
        let mut hybrid_rows = 0u64;
        let mut hybrid_hashless = 0u64;
        let mut hybrid_kept = 0u64;
        for w in &self.slab_disk_walk() {
            if w.failed {
                continue;
            }
            let hybrid = matches!(
                w.stamp,
                SLAB_CODEC_LZMA2_HYB | SLAB_CODEC_LZMA2_MT_HYB | SLAB_CODEC_ZSTD_HYB
            );
            if slab_stamp_hashless(w.stamp) {
                continue; // canon/0xF7 slabs carry no hash column
            }
            hashed_tab_raw += w.table_len as u64;
            for (i, (_cls, body)) in w.members.iter().enumerate() {
                hashed_glob_members += 1;
                let stored = w.hashes.get(i).copied().unwrap_or(0);
                if hybrid && stored == 0 {
                    hybrid_rows += 1;
                    hybrid_hashless += 1;
                    if !matches!(body.first(), Some(&0xCB) | Some(&0xCC)) {
                        nonconv += 1;
                    }
                    continue; // bitmap-0: the stored hash is gone by design
                }
                if hybrid {
                    hybrid_kept += 1;
                }
                if !matches!(body.first(), Some(&0xCB) | Some(&0xCC)) {
                    nonconv += 1;
                    continue;
                }
                glob_tab_raw += 16;
                let reg = self.glob_reg.lock();
                match chunknbt::glob_member_identity(body, &reg) {
                    Some(canon) => {
                        if xxhash_rust::xxh3::xxh3_128(&canon) == stored {
                            pass += 1;
                        } else {
                            fail_drift += 1;
                        }
                    }
                    None => fail_reconstruct += 1,
                }
            }
        }
        let glob_members = pass + fail_reconstruct + fail_drift;
        let bitmap = (pass + fail_reconstruct + fail_drift + nonconv).div_ceil(8) as u64;
        let keep_hash = fail_reconstruct + fail_drift + nonconv;
        format!(
            r#"{{"hashed_glob_members":{hashed_glob_members},"glob_members":{glob_members},"pass":{pass},"fail_drift":{fail_drift},"fail_reconstruct":{fail_reconstruct},"nonconv_canon_rows":{nonconv},"hashed_tab_raw":{hashed_tab_raw},"glob_hash_column_raw":{glob_tab_raw},"hybrid_rows":{hybrid_rows},"hybrid_hashless":{hybrid_hashless},"hybrid_kept":{hybrid_kept},"hybrid_column_raw":{keep_hash},"hybrid_bitmap_raw":{bitmap},"hybrid_saved_raw":{}}}"#,
            (pass * 16).saturating_sub(bitmap)
        )
    }

    /// Intern a recipe key name; persists it as a kind-6 record so scans
    /// rebuild the table in log order.
    fn intern_key(&self, key: &str) -> Result<u16, String> {
        {
            let t = self.keys_tab.read();
            if let Some(i) = t.iter().position(|k| k == key) {
                return Ok(i as u16);
            }
        }
        let mut body = Vec::with_capacity(3 + key.len());
        body.push(6u8);
        body.extend_from_slice(&(key.len() as u16).to_le_bytes());
        body.extend_from_slice(key.as_bytes());
        self.append(&body).map_err(|e| e.to_string())?;
        *self.key_refcnt.write().entry(key.to_string()).or_default() += 1;
        let mut t = self.keys_tab.write();
        // double-check under write lock (concurrent interning)
        if let Some(i) = t.iter().position(|k| k == key) {
            return Ok(i as u16);
        }
        if t.len() >= u16::MAX as usize {
            return Err("key table full".into());
        }
        t.push(key.to_string());
        Ok((t.len() - 1) as u16)
    }

    // ---- public chunk API ----

    /// Store one chunk payload. `whole_mode` is used for entity/poi payloads
    /// and as a fallback when the chunk has no section structure.
    /// Evidence-less direct callers ASSERT freshness (legacy 0.9.44-0.9.46
    /// semantics); the shim-evidence gate is enforced through
    /// `write_chunk_fresh` — the entry the JNI boundary uses, where Paper's
    /// chunk tag is in hand (v0.9.47).
    pub fn write_chunk(&self, key: u64, payload: &[u8], whole_mode: bool) -> Result<(), String> {
        // v0.9.109: the LIVE path strips its own coordinates too — the
        // key-verified xPos/zPos cut is exact-shape-gated (mismatched coords
        // stay verbatim) and the read path reinserts from the key, so the
        // roundtrip is byte-exact. The live path was kept conservative in
        // 0.9.102; the measured JJ delta is -48.5 KB of 951,961 (-5.1%) —
        // the biggest live-path lever since the lex walk.
        self.write_chunk_mode(key, payload, whole_mode, false, true, true)
    }

    /// v0.9.47: explicit-evidence live write — the JNI boundary passes the
    /// shim's per-write freshness evidence (chunk tag certifies
    /// Status=minecraft:full && InhabitedTime==0 at FIRST durable save).
    /// Under cfg.pristine_fresh (default) a not-fresh first write stores
    /// normally instead of forming a regeneration contract, so mutations
    /// that landed between worldgen and the first autosave can no longer be
    /// hashed into a contract and reverted on regeneration. Identical
    /// re-save / relight fast paths and the import path are unaffected.
    pub fn write_chunk_fresh(
        &self,
        key: u64,
        payload: &[u8],
        whole_mode: bool,
        fresh: bool,
    ) -> Result<(), String> {
        self.write_chunk_mode(key, payload, whole_mode, false, fresh, true)
    }

    /// Import-path write: strips derived light (the server relights from
    /// isLightOn=0 — vanilla-standard). Runtime saves MUST use write_chunk:
    /// relit light handed back by Paper is stored, never recomputed again.
    /// v0.9.45: under cfg.pristine_import the FIRST-EVER import write of a
    /// region-store key forms a regeneration contract (the huge-world
    /// lever — a pure-worldgen Anvil drain collapses to ~26 B/chunk of
    /// contracts); see Cfg::pristine_import for the operator semantics.
    pub fn write_chunk_import(&self, key: u64, payload: &[u8]) -> Result<(), String> {
        // fresh=true: pregen worlds carry no runtime tag evidence — import
        // contracts stay operator-asserted (cfg.pristine_import), the
        // v0.9.47 shim-evidence gate is a live-path mechanism by design.
        self.write_chunk_mode(key, payload, false, true, true, true)
    }

    /// Bench/import-model write with an explicit strip decision (models
    /// write_chunk_import while letting benchmarks toggle the mode). Under
    /// cfg.pristine_import a strip write can form a regeneration contract
    /// exactly like write_chunk_import. The flag drives BOTH the pristine
    /// class (import-asserted contracts) and the pos-strip — its pre-0.9.109
    /// double duty, preserved for the A/B benches.
    pub fn write_chunk_stripped(&self, key: u64, payload: &[u8], strip: bool) -> Result<(), String> {
        self.write_chunk_mode(key, payload, false, strip, true, strip)
    }

    /// v0.9.109: the `import` flag is the pristine-contract class the old
    /// `strip` param carried (operator-asserted seed-reproducibility);
    /// `pos_strip` is the key-verified xPos/zPos cut of the tail. They are
    /// ORTHOGONAL now: the live path strips coordinates (every vanilla
    /// chunk carries its own, exact-shape-gated) without becoming an
    /// import-asserted write.
    #[allow(clippy::too_many_arguments)]
    fn write_chunk_mode(
        &self,
        key: u64,
        payload: &[u8],
        whole_mode: bool,
        import: bool,
        fresh: bool,
        pos_strip: bool,
    ) -> Result<(), String> {
        // v0.9.53 POI elision: the write is ACKed, held in the bounded
        // session scratchpad and NEVER persisted. Short-circuits before any
        // parse/hash/blob work — there is nothing to dedup or store.
        if whole_mode && self.poi_elide.load(Ordering::Relaxed) {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.elide_write(key, payload);
            return Ok(());
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.logical_bytes.fetch_add(payload.len() as u64, Ordering::Relaxed);
        let pos_hint = Some(((key >> 32) as i32, (key & 0xffff_ffff) as i32));
        // Whole-mode payloads ABOVE the field-split threshold are stored as
        // one verbatim blob. Re-serializing through the NBT value model used
        // to sort compound keys alphabetically; vanilla writers emit optional
        // fields (Bukkit.*/Paper.*/Spigot.*) last, so their byte layouts keep
        // cross-entity prefix alignment and compress ~2.4x better (measured
        // on the real JJThunder corpus: x24.6 verbatim vs x10.3 re-serialized).
        // Field split only pays off for tiny payloads (POI stores dedup their
        // small structures across chunks).
        let hash = chunknbt::hash_of(payload);
        {
            // unchanged-payload fast path: Paper's autosave re-serializes
            // every loaded chunk each cycle even when nothing changed; when
            // the payload hash matches the last write, the full
            // parse/encode/append pipeline is redundant (Anvil still pays
            // inflate+deflate for the same bytes). The fast path is
            // SELF-HEALING: it re-reads the stored chunk (a decompress, not
            // a re-encode) and falls through to the full write if anything
            // is unreadable, so a lost/evicted backing blob is repaired
            // from the payload the server just handed us. CSAVES_NO_SKIP=1
            // disables (debug/bisect).
            if std::env::var("CSAVES_NO_SKIP").as_deref() != Ok("1") {
                let _t = std::time::Instant::now();
                let hit = self.last_written.lock().get(&key) == Some(&hash);
                MT_LASTW_NS.fetch_add(_t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if hit && self.chunk_intact(key) {
                    ST_WRITE_SKIP.fetch_add(1, Ordering::Relaxed);
                    self.write_skips.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                // v0.9.44: pristine contracts stay pristine on identical
                // re-saves even across RESTARTS (last_written is RAM-only,
                // so the match above misses after reopen). The contract
                // hash is the recipe itself — O(1) skip, no flip, no
                // storage: Paper re-serializing the regenerated identical
                // chunk is exactly the content the seed produces.
                // v0.9.46: a byte-DIFFERENT re-save of contracted content
                // (relit light, bumped InhabitedTime/lastUpdate, shuffled
                // compound key order) also stays a contract when the
                // strip-canonical legend matches — the raw hash alone
                // eroded one relight re-save at a time.
                if !hit && self.cfg.pristine {
                    if let Some(legend) = self.pristine_legend_of(key) {
                        if legend.raw == hash {
                            ST_WRITE_SKIP.fetch_add(1, Ordering::Relaxed);
                            return Ok(());
                        }
                        if self.cfg.pristine_canon {
                            if let (Some(c), Some(ch)) = (
                                legend.canon,
                                chunknbt::canonical_contract_hash(payload),
                            ) {
                                if c == ch {
                                    ST_PRISTINE_CANON.fetch_add(1, Ordering::Relaxed);
                                    ST_WRITE_SKIP.fetch_add(1, Ordering::Relaxed);
                                    return Ok(());
                                }
                            }
                        }
                        // v0.9.50: this write matched neither legend — it
                        // supersedes the contract through the ordinary
                        // pipeline below (flip-on-mismatch). Count the
                        // event: a flip is a chunk the server actually
                        // changed beyond the absorbed class, the exact
                        // "what the elision chose not to risk" surface
                        // §12 promised the operator.
                        self.pristine_flips.fetch_add(1, Ordering::Relaxed);
                    } else if !import && self.region_assert_has(key) {
                        // v0.9.52: a region-asserted key has NO per-chunk
                        // legend to match, so an identical re-save cannot
                        // be verified O(1) — ANY live write of a covered
                        // key supersedes the assert for that key and
                        // stores honestly (the safe side: an edit can
                        // never be reverted by a wrong skip). Counted in
                        // the same pristine.flips telemetry (§12): the
                        // verification cost of the 0.13 B/chunk tier.
                        self.pristine_flips.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        let t0w = std::time::Instant::now();
        // v0.9.52 region-assert import: under the region tier the import
        // path (strip=true) forms NO per-chunk legend — that is the whole
        // point (one 136 B region record instead of 1024 x 33 B legends).
        // The first-ever import write of a key inside an asserted-pure
        // region just drops the payload; import_file records the slot in
        // the region assert when the whole file finished. Crash before
        // the assert loses only this import pass: the .mca file is
        // removed only after a fully successful file import, so a
        // re-import recovers. A repeated import of an already-asserted
        // key hits the same early return (idempotent). Live writes of
        // covered keys are handled by the flip branch above.
        if import && self.region_enabled()
            && !self.chunks.read().contains_key(&key)
            && self.recipe_batch.lock().get(key).is_none()
            && !self.region_assert_has(key)
        {
            return Ok(());
        }
        // v0.9.44 pristine candidate: FIRST-EVER write of a region-store key
        // under cfg.pristine becomes a regeneration contract instead of
        // stored content. Any later write with different content falls
        // through to the normal pipeline and supersedes the contract via the
        // ordinary batch-push/supersede machinery (flip-on-mismatch); an
        // identical re-save was already caught by the pristine fast path
        // above. Whole-mode stores (entities/POI) are excluded — their
        // content is not worldgen-reproducible. v0.9.45: import/strip writes
        // (write_chunk_import — the background Anvil drain of huge pregen
        // worlds) also form contracts under cfg.pristine_import: the
        // imported content is then ASSERTED seed-reproducible by the
        // operator; on restore, any re-save that hashes differently (fresh
        // light after relight, serializer/generator drift) flips that chunk
        // to normal storage, so erosion is bounded to the chunks the server
        // actually loads while the untouched pristine mass stays contracted.
        // v0.9.47: a LIVE-path contract additionally requires the shim's
        // per-write freshness evidence (write_chunk_fresh) under
        // cfg.pristine_fresh — a not-fresh first write (the chunk tag shows
        // tick evidence / non-full status at first durable save) stores
        // normally, closing the documented residual risk of reverting
        // pre-first-save mutations on regeneration. The strip/import path
        // is exempt (operator-asserted mode, no tag evidence exists).
        let pristine_cand = self.cfg.pristine
            && !whole_mode
            && (!import || self.cfg.pristine_import)
            && !self.whole_mode.load(Ordering::Relaxed)
            && !self.chunks.read().contains_key(&key)
            && self.recipe_batch.lock().get(key).is_none()
            && !self.region_assert_has(key)
            && (import || !self.cfg.pristine_fresh || fresh);
        if self.cfg.pristine && !whole_mode && !import && self.cfg.pristine_fresh && !fresh {
            // observability for the audit story: a live first write that
            // WOULD have contracted under 0.9.44-0.9.46 semantics but was
            // stored honestly because the shim's evidence said not-fresh.
            ST_PRISTINE_UNFRESH.fetch_add(1, Ordering::Relaxed);
        }
        let recipe = if pristine_cand {
            // v0.9.46: the strip-canonical legend rides alongside the raw
            // payload hash — [mode 7][raw 16 B][canon 16 B] (33 B) when
            // pristine_canon is on and the payload parses, else the 0.9.44
            // 17 B raw-only contract. The legend is what lets a relight
            // re-save keep the contract instead of eroding it.
            let canon = if self.cfg.pristine_canon {
                chunknbt::canonical_contract_hash(payload)
            } else {
                None
            };
            Recipe {
                whole: None,
                sections: Vec::new(),
                tail: Tail::None,
                fields: Vec::new(),
                pos_from_key: false,
                starts_from_key: false,
                pristine: Some(hash),
                pristine_canon: canon,
            }
        } else if whole_mode && payload.len() > 1024 {
            self.ensure_blob(hash, payload, false)?;
            Recipe { whole: Some(hash), sections: Vec::new(), tail: Tail::None, fields: Vec::new(), pos_from_key: false, starts_from_key: false, pristine: None, pristine_canon: None }
        } else {
            // v0.9.109: the light axis follows the IMPORT class (live
            // writes keep Paper's relit light verbatim); the pos axis is the
            // key-verified byte-restoring cut.
            let split = chunknbt::split_pos(payload, whole_mode, pos_hint, import, pos_strip)?;
            WST_SPLIT.0.fetch_add(t0w.elapsed().as_nanos() as u64, Ordering::Relaxed);
            WST_SPLIT.1.fetch_add(1, Ordering::Relaxed);
            let t1w = std::time::Instant::now();
            let r = match split {
            Split::Whole { hash } => {
                self.ensure_blob(hash, payload, false)?;
                Recipe { whole: Some(hash), sections: Vec::new(), tail: Tail::None, fields: Vec::new(), pos_from_key: false, starts_from_key: false, pristine: None, pristine_canon: None }
            }
            Split::Fields { parts, pos_from_key } => {
                let mut fields = Vec::with_capacity(parts.len());
                for p in parts {
                    if p.inline {
                        fields.push((self.intern_key(&p.key)?, FieldVal::Inline { raw: p.bytes }));
                    } else {
                        self.ensure_blob(p.hash, &p.bytes, false)?;
                        fields.push((self.intern_key(&p.key)?, FieldVal::Hash(p.hash)));
                    }
                }
                Recipe { whole: None, sections: Vec::new(), tail: Tail::None, fields, pos_from_key, starts_from_key: false, pristine: None, pristine_canon: None }
            }
            Split::Split { sections, tail, pos_from_key, starts_from_key } => {
                if sections.len() > MAX_SECTIONS {
                    let h = chunknbt::hash_of(payload);
                    self.ensure_blob(h, payload, false)?;
                    Recipe { whole: Some(h), sections: Vec::new(), tail: Tail::None, fields: Vec::new(), pos_from_key: false, starts_from_key: false, pristine: None, pristine_canon: None }
                } else {
                    let mut hashes = Vec::with_capacity(sections.len());
                    // v0.9.39: a blob-eligible tail (>= tail_blob_min) rides
                    // the hot-slab batch as its LAST member — no standalone
                    // compress/record/append per tail (the batch map phase
                    // dedups it for free). Below the slab threshold the old
                    // per-blob loop applies, tail included.
                    // v0.9.91: the tail's dedup key moves from hash_of(bytes)
                    // to structural_hash(value) — the SAME identity scheme
                    // the hashless slab recompute restores at scan (NBT
                    // members are keyed structurally, CSEC members by their
                    // wire bytes). Bonus: structural hashing is order-free,
                    // so relight re-saves of unchanged tails dedup-hit where
                    // the byte hash used to miss on key-order drift.
                    let tail_blob = if tail.len() >= self.cfg.tail_blob_min {
                        // v0.9.92: structural_hash_wire walks the tail bytes
                        // directly (no Value materialization — the parse-back
                        // this replaces cost ~+15-20% import p50); parity
                        // with structural_hash(&Value) is differential-tested
                        // and non-ASCII strings bail to the parse-back.
                        let th = chunknbt::structural_hash_wire(&tail).unwrap_or_else(|| {
                            match fastnbt::from_bytes::<fastnbt::Value>(&tail) {
                                Ok(v) => chunknbt::structural_hash(&v),
                                Err(_) => chunknbt::hash_of(&tail),
                            }
                        });
                        Some((th, sections.len() >= HOT_SLAB_MIN_SECS))
                    } else {
                        None
                    };
                    if sections.len() >= HOT_SLAB_MIN_SECS {
                        // hot-slab batch: one frame for the chunk's sections
                        let mut slices: Vec<(Hash, &[u8])> =
                            sections.iter().map(|(h, b)| (*h, b.as_slice())).collect();
                        if let Some((th, _)) = &tail_blob {
                            slices.push((*th, tail.as_slice()));
                        }
                        self.ensure_blobs_batch(&slices)?;
                    } else {
                        for (h, bytes) in &sections {
                            self.ensure_blob(*h, bytes.as_slice(), false)?;
                        }
                        if let Some((th, false)) = &tail_blob {
                            let _tt = std::time::Instant::now();
                            let r = self.ensure_blob(*th, &tail, false);
                            ENSX_TBLOB.0.fetch_add(_tt.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            ENSX_TBLOB.1.fetch_add(1, Ordering::Relaxed);
                            r?;
                        }
                    }
                    for (h, _) in &sections {
                        hashes.push(*h);
                    }
                    // tail: dedup large tails as blobs, inline tiny ones.
                    // compress_tier used to run BEFORE the size branch and
                    // its z6 output was thrown away for every tail >= the
                    // blob threshold (the blob path recompresses inside
                    // ensure_blob) — pure wasted CPU on most chunk tails.
                    // Since v0.9.39 the blob-eligible tail was ALREADY stored
                    // above (batch member on the slab path, ensure_blob on
                    // the per-blob path) — nothing left to do here.
                    let tail_ref = match &tail_blob {
                        Some((th, _)) => Tail::Blob(*th),
                        None => {
                            let _tt = std::time::Instant::now();
                            let (tdict, tcomp) = self.compress_tier(&tail, false);
                            ENSX_TINL.0.fetch_add(_tt.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            ENSX_TINL.1.fetch_add(1, Ordering::Relaxed);
                            Tail::Inline { dict: tdict, comp: tcomp, raw: tail.len() as u32 }
                        }
                    };
                    Recipe { whole: None, sections: hashes, tail: tail_ref, fields: Vec::new(), pos_from_key, starts_from_key, pristine: None, pristine_canon: None }
                }
            }
            };
            WST_ENS.0.fetch_add(t1w.elapsed().as_nanos() as u64, Ordering::Relaxed);
            WST_ENS.1.fetch_add(1, Ordering::Relaxed);
            r
        };
        // recipe_batch stage = recipe encode + supersede + pending push ONLY
        // (was measured from t0w, i.e. cumulative over split+ensure — the
        // SPEED stages-import JSON used to misattribute ~49% of import wall
        // time to this stage; the real cost lives in split_parse_encode).
        let t2w = std::time::Instant::now();
        WST_RECIPE.1.fetch_add(1, Ordering::Relaxed);

        // one blobs.read() guard for the WHOLE recipe encode (the closure
        // used to re-acquire per section hash — ~22 read-lock round-trips
        // per chunk; the MT lock census measured 10.8-12.3 ms of a 146 ms
        // 2-thread import wall on that pattern, 660 ns per contended
        // acquisition vs ~40 ns uncontended)
        let rec = {
            let blobs = self.blobs.read();
            let id_of = |h: Hash| -> Option<u32> {
                let l = blobs.get(&h)?;
                if l.id == NO_ID { None } else { Some(l.id) }
            };
            if recipe.fields.is_empty() {
                recipe.encode(id_of)
            } else {
                recipe
                    .encode_fields(id_of)
                    .ok_or_else(|| "field recipe too large".to_string())?
            }
        };
        self.bump_recipe_refs(&recipe);

        // supersede refs: a pending batch entry first, then the chunks-map
        // entry (which is only dropped when it was not already superseded by
        // a pending entry for the same key). The batch Mutex only guards the
        // map removal — parse_recipe_body (segment read + decompress) and
        // drop_recipe_refs (blobs.write + ids.write) run OUTSIDE it (they
        // used to nest inside, serializing MT writers on the batch lock
        // while holding blobs.write).
        let pending_old = {
            let mut batch = self.recipe_batch.lock();
            batch.remove(key)
        };
        if let Some(ref old_body) = pending_old {
            if let Some(old_rec) = self.parse_recipe_body(old_body) {
                self.drop_recipe_refs(&old_rec);
            }
        }
        // v0.9.35 LOSS FIX (CI, concurrent_supersede): resolve the last
        // COMMITTED version (recipe + virtual length) BEFORE queuing the new
        // pending entry — the in-push flush (192 KiB cap) re-points chunks
        // and overwrites batch_idx together, so any resolution after the
        // push would see the NEW version and drop its refs instead. The
        // batched resolution goes through the CAPTURED location (boff must
        // equal the captured offset): a flush that re-pointed the key in
        // between has already taken over this version's retirement.
        let old_committed = if pending_old.is_none() {
            self.chunks
                .read()
                .get(&key)
                .copied()
                .and_then(|(oseg, ooff, olen)| {
                    if olen == BATCHED {
                        let idx = self.batch_idx.lock().get(&key).copied();
                        let Some((boff, soff, rl)) = idx.filter(|(b, _, _)| *b == ooff) else {
                            return None;
                        };
                        let rec = self.load_batched(oseg, boff, soff, rl);
                        Some((oseg, ooff, olen, rec, rl))
                    } else {
                        let rec = self.load_recipe(oseg, ooff, olen);
                        Some((oseg, ooff, olen, rec, olen))
                    }
                })
        } else {
            None
        };
        // v0.9.35: the new pending entry is queued BEFORE the committed
        // version's refs are dropped, so a concurrent segment rewrite always
        // sees it (its pending-skip guard) and never re-queues the old bytes
        // over the newer pending. The old order (drop refs -> eager
        // batch_idx.remove -> push) left a window where chunks still pointed
        // BATCHED at the old batch while batch_idx had no entry: every read
        // of the chunk returned None (CI: "chunk 16 lost"), and the segment
        // rewrite hit the batch_idx miss -> poisoned the segment (8 misses,
        // seg-2 KEPT on the CI run).
        {
            let mut bare = Vec::with_capacity(1 + rec.len());
            bare.push(0xFFu8);
            bare.extend_from_slice(&rec);
            let mut batch = self.recipe_batch.lock();
            batch.push(key, bare);
            let total = batch.bytes;
            drop(batch);
            if total >= 192 * 1024 {
                // v0.9.72: the compression runs on the batcher thread — the
                // write path only snapshots + hands off (microseconds)
                self.flush_recipe_batch_async();
            }
        }
        if let Some((oseg, ooff, olen, old_rec, rl)) = old_committed {
            if let Some(old_rec) = old_rec {
                self.drop_recipe_refs(&old_rec);
            }
            if let Some(s) = self.segs.read().get(&oseg) {
                s.live.fetch_sub(8 + rl as u64, Ordering::Relaxed);
            }
            // v0.9.35: the batch_idx entry is KEPT here (the old eager
            // remove is gone). It resolves reads of the last committed
            // version inside this window; the flush overwrites it together
            // with the chunks pointer under one lock pair, and the rewrite's
            // retire is offset-guarded so a stale entry pointing into a
            // dying segment is retired exactly once, during the move.
            let _ = (oseg, ooff, olen);
        }
        WST_RECIPE.0.fetch_add(t2w.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let _tl = std::time::Instant::now();
        self.last_written.lock().insert(key, hash);
        MT_LASTW_NS.fetch_add(_tl.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// DIAGNOSTIC: fetch one blob's canonical bytes by hash (read_blob with
    /// glob_to_canon applied). For probes/forensics only.
    pub fn read_blob_by_hash(&self, h: Hash) -> Option<Vec<u8>> {
        let loc = *self.blobs.read().get(&h)?;
        self.read_blob(loc, None, h)
    }

    /// DIAGNOSTIC: the section hashes of a chunk's recipe, in order.
    pub fn debug_section_hashes(&self, key: u64) -> Option<Vec<Hash>> {
        let rec = self.load_recipe_for_debug(key)?;
        Some(rec.sections)
    }

    /// Cheap integrity probe: does the chunk's recipe resolve AND do all
    /// blobs it references still exist? No decompress, no join — a few map
    /// lookups. Used by the unchanged-write fast path: catches recipes whose
    /// backing blobs were evicted (dangling ids) without paying a full read.
    pub fn chunk_intact(&self, key: u64) -> bool {
        enum Loc {
            Seg(u32, u64, u32),
            Pending(Arc<Vec<u8>>),
        }
        // pending batch first (read-your-writes — see read_chunk)
        let hashes: Option<Arc<Vec<Hash>>> =
            match self.recipe_batch.lock().get(key).cloned() {
                Some(p) => self.parse_recipe_body(&p).map(|r| Arc::new(r.blob_hashes())),
                None => match self.chunks.read().get(&key).copied() {
                    Some((seg, off, len)) => {
                        if len != BATCHED {
                            self.load_recipe(seg, off, len)
                                .map(|r| Arc::new(r.blob_hashes()))
                        } else {
                            let (boff, soff, rl) =
                                match self.batch_idx.lock().get(&key).copied() {
                                    Some(x) => x,
                                    None => return false,
                                };
                            let pk = (seg, boff, soff, rl);
                            // The cache lookup MUST be a standalone statement:
                            // in edition 2021 an `if let` scrutinee temporary
                            // (the MutexGuard here) lives until the end of the
                            // whole if/else, so re-locking probe_cache inside
                            // the else branch was a SAME-THREAD self-deadlock
                            // (spin+park loop) on every probe miss — the
                            // speed-bench G2 phase hung forever and the job
                            // timed out; a Paper autosave of unchanged chunks
                            // would have frozen the server the same way.
                            let cached = self.probe_cache.lock().get(&pk).cloned();
                            if let Some(set) = cached {
                                Some(set)
                            } else {
                                let parsed = self.recipe_at(key, seg, off, len)
                                    .map(|r| Arc::new(r.blob_hashes()));
                                if let Some(set) = &parsed {
                                    let mut pc = self.probe_cache.lock();
                                    if pc.len() >= 4096 {
                                        pc.clear();
                                    }
                                    pc.insert(pk, Arc::clone(set));
                                }
                                parsed
                            }
                        }
                    }
                    None => return false,
                },
            };
        let Some(hashes) = hashes else { return false };
        let blobs = self.blobs.read();
        hashes.iter().all(|h| blobs.contains_key(h))
    }

    /// v0.9.44: the pristine contract of a key, if its live recipe is mode
    /// 7 (pending batch first — read-your-writes — then committed).
    /// v0.9.46: returns the full legend — the raw payload hash plus the
    /// strip-canonical hash when the contract carries one. 0.9.44/0.9.45
    /// containers store raw-only contracts (canon = None): they behave
    /// exactly as before, raw fast path + flip on any byte difference.
    fn pristine_legend_of(&self, key: u64) -> Option<PristineLegend> {
        let rec = if let Some(p) = self.recipe_batch.lock().get(key).cloned() {
            self.parse_recipe_body(&p)?
        } else {
            let (seg, off, len) = *self.chunks.read().get(&key)?;
            self.recipe_at(key, seg, off, len)?
        };
        rec.pristine.map(|raw| PristineLegend { raw, canon: rec.pristine_canon })
    }

    /// v0.9.44: the pristine contract raw payload hash of a key.
    fn pristine_hash_of(&self, key: u64) -> Option<Hash> {
        self.pristine_legend_of(key).map(|l| l.raw)
    }

    /// Verify/tooling hook: does this key resolve to a pristine
    /// regeneration contract (nothing stored, read = None by design)?
    /// v0.9.52: a region-asserted slot also reads None by design — the
    /// assertion covers it, nothing is stored, nothing is pending.
    pub fn is_pristine(&self, key: u64) -> bool {
        if self.pristine_hash_of(key).is_some() {
            return true;
        }
        if self.cfg.pristine_region
            && self.region_assert_has(key)
            && !self.chunks.read().contains_key(&key)
            && self.recipe_batch.lock().get(key).is_none()
        {
            return true;
        }
        false
    }

    /// v0.9.48 audit tooling: the pristine contract legend of a key —
    /// `(raw payload hash, optional strip-canonical hash)` exactly as the
    /// write path formed it (both hashes are over the INCOMING payload
    /// bytes, the same form the corpus parser and Paper's serializer
    /// family produce). `None` = the key is not a pristine contract.
    /// Read-only face for the audit tooling; the runtime write path uses
    /// `pristine_legend_of` internally.
    pub fn pristine_legend(&self, key: u64) -> Option<(Hash, Option<Hash>)> {
        self.pristine_legend_of(key).map(|l| (l.raw, l.canon))
    }

    /// v0.9.82 warm result cache: probe keyed by (key, seg, off, len).
    fn res_probe(&self, key: u64, seg: u32, off: u64, len: u32) -> Option<Arc<Vec<u8>>> {
        self.res_cache.lock().probe(key, seg, off, len)
    }
    /// Store a freshly decoded payload and hand back the owned copy: the
    /// Vec moves into the Arc (zero-copy), the caller clones out of it —
    /// one memcpy either way.
    fn res_return(&self, key: u64, seg: u32, off: u64, len: u32, v: Vec<u8>) -> Option<Vec<u8>> {
        let arc = Arc::new(v);
        self.res_cache.lock().put(key, seg, off, len, arc.clone());
        ST_RESC_MISS.1.fetch_add(1, Ordering::Relaxed);
        Some((*arc).clone())
    }

    /// v0.9.133: register the regeneration source for the auto-regen serve
    /// fallback (`Cfg::autoregen`, opt-in). `source(key)` must return the
    /// FULL chunk payload bytes (the same shape `write_chunk` /
    /// `write_chunk_import` accept) and must not touch the store — it runs
    /// between reads, with no store lock held, but re-entrancy is not
    /// supported. Callers: the probe harness (wgen), a future c-chunkky
    /// bridge (vanilla-exact native generation). Passing `None` disarms the
    /// fallback.
    pub fn set_autoregen_source(
        &self,
        source: Option<std::sync::Arc<dyn Fn(u64) -> Option<Vec<u8>> + Send + Sync>>,
    ) {
        *self.autoregen_src.write() = source;
    }

    /// The auto-regen serve step: call the source, store what it produced
    /// through the LIVE pipeline (a regenerated chunk is fresh worldgen —
    /// the same class a first autosave would produce; the live path's
    /// key-verified pos strip reinserts on read, roundtrip byte-exact),
    /// count and log. Called from read_chunk's absent branch — NO store
    /// lock is held here (see the Loc::Absent comment); a source that
    /// returns None (or a race where the key appeared meanwhile) degrades
    /// to a plain miss.
    fn autoregen_serve(&self, key: u64) -> Option<Vec<u8>> {
        let src = self.autoregen_src.read().clone()?;
        ST_AUTOREGEN.0.fetch_add(1, Ordering::Relaxed);
        let payload = src(key)?;
        match self.write_chunk(key, &payload, false) {
            Ok(()) => {
                ST_AUTOREGEN.1.fetch_add(1, Ordering::Relaxed);
                let cx = (key >> 32) as i32;
                let cz = key as u32 as i32;
                eprintln!(
                    "[c-saves] autoregen: chunk ({cx},{cz}) regenerated from the configured source and stored ({} B)",
                    payload.len()
                );
                Some(payload)
            }
            Err(e) => {
                eprintln!("[c-saves] autoregen: chunk {key:016x} regenerated but NOT stored: {e} — serving the generated bytes this once");
                Some(payload)
            }
        }
    }

    /// Load one chunk payload (uncompressed NBT, `NbtIo.write` form).
    pub fn read_chunk(&self, key: u64) -> Option<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        // v0.9.66: stamp live traffic — the maintenance thread defers pack
        // steps while fetches are arriving (see compact_step_maintenance).
        self.last_read_ms.store(now_ms(), Ordering::Relaxed);
        // v0.9.53 POI elision: the scratchpad IS the store within the
        // session; a miss means absent — the exact semantics of a missing
        // poi file (vanilla rebuilds from chunk block states on load).
        if self.poi_elide.load(Ordering::Relaxed) {
            return self.elide_read(key);
        }
        // located in a segment, or still pending in the recipe batch?
        enum Loc {
            Seg(u32, u64, u32),
            Pending(Arc<Vec<u8>>),
            Absent,
        }
        // READ-YOUR-WRITES: the pending batch wins over the committed
        // chunks-map entry. A rewrite of a BATCHED chunk removes its batch_idx
        // entry at supersede time, so the stale committed pointer is
        // unreadable until the next flush — the pending recipe is the truth.
        // v0.9.133: a total miss is Loc::Absent (NOT an early return) so the
        // opt-in auto-regen fallback below runs OUTSIDE the match scrutinee's
        // temporary guards (recipe_batch / chunks locks) — the store path it
        // takes would deadlock on the same locks.
        let loc = match self.recipe_batch.lock().get(key).cloned() {
            Some(pending) => Loc::Pending(pending),
            None => match self.chunks.read().get(&key).copied() {
                Some((s, o, l)) => Loc::Seg(s, o, l),
                None => Loc::Absent,
            },
        };
        if let Loc::Absent = &loc {
            // v0.9.133 AUTO-REGEN (opt-in: Cfg::autoregen + a registered
            // source): a totally absent key — no contract, no content, the
            // semantics of a missing region file — gets regenerated by the
            // configured source, STORED through the normal import pipeline
            // (the miss self-heals: the next read is a store hit) and
            // served. Default: flag off, source none -> None, exactly the
            // v0.9.132 contract.
            if self.cfg.autoregen {
                if let Some(payload) = self.autoregen_serve(key) {
                    return Some(payload);
                }
            }
            return None;
        }
        // v0.9.82: warm result cache — a committed recipe's (seg, off, len)
        // is its version stamp; a match serves the decoded payload straight
        // from RAM (one lookup + one memcpy instead of the whole decode).
        if let Loc::Seg(s, o, l) = &loc {
            let hit = self.res_probe(key, *s, *o, *l);
            if let Some(v) = hit {
                ST_RESC_HIT.1.fetch_add(1, Ordering::Relaxed);
                return Some((*v).clone());
            }
        }
        let dbg = |stage: &str| {
            if std::env::var("CSAVES_READ_DEBUG").map(|v| v == "1").unwrap_or(false) {
                eprintln!("[c-saves] read fail key={key:016x} stage={stage}");
            }
        };
        let fail = |stage: &str| -> Option<Vec<u8>> {
            dbg(stage);
            None
        };
        let t_recipe = std::time::Instant::now();
        let rec = match &loc {
            Loc::Pending(body) => self.parse_recipe_body(body),
            Loc::Seg(seg, off, len) => self.recipe_at(key, *seg, *off, *len),
            // Unreachable: the Absent branch above either returned the
            // regenerated payload or bailed out with None before this point.
            Loc::Absent => None,
        };
        {
            let el = t_recipe.elapsed().as_nanos() as u64;
            ST_RECIPE.0.fetch_add(el, Ordering::Relaxed);
            ST_RECIPE.1.fetch_add(1, Ordering::Relaxed);
        }
        let rec = match rec {
            Some(r) => r,
            None => {
                dbg("recipe");
                return None;
            }
        };
        // v0.9.44 pristine regeneration contract: nothing is stored. The
        // shim's nReadChunk → null → vanillaReadData → NO_DATA path makes
        // Paper regenerate the chunk from the seed (identical semantics to
        // a missing chunk in the save format).
        if rec.pristine.is_some() {
            return None;
        }
        let writer_id = self.writer_seg_id();
        let t_tail = std::time::Instant::now();
        let tail_bytes: Option<Vec<u8>> = match &rec.tail {
            Tail::None => Some(Vec::new()),
            Tail::Inline { dict, comp, raw } => {
                // v0.9.81: inline tails inflated zstd on EVERY read — the
                // 0.9.77 tail cache only covered Blob tails. Decoding is a
                // pure function of (dict, comp), so the same hash-keyed
                // cache serves inline tails too: warm repeats clone from
                // RAM instead of inflating (xxh3 of the comp slice costs
                // ~50x less than the inflate itself). The dict id is mixed
                // into the key — the same comp bytes under a different
                // dictionary must not share an entry.
                if comp.len() <= 1024 * 1024 {
                    let kt = chunknbt::hash_of(comp) ^ ((*dict as u128) << 120);
                    // v0.9.81 fix: bind the probe FIRST — the MutexGuard
                    // temporary of an `if let` scrutinee lives to the end
                    // of the whole if-let (edition 2021), so re-locking
                    // inside the miss branch self-deadlocked the reader.
                    let hit = self.tail_cache.lock().get(&kt);
                    if let Some(c) = hit {
                        ST_TAILC_HIT.1.fetch_add(1, Ordering::Relaxed);
                        Some((*c).clone())
                    } else {
                        ST_TAILC_MISS.1.fetch_add(1, Ordering::Relaxed);
                        match self.decompress(*dict, comp, *raw) {
                            Some(out) => {
                                self.tail_cache.lock().put(kt, Arc::new(out.clone()));
                                Some(out)
                            }
                            None => None,
                        }
                    }
                } else {
                    self.decompress(*dict, comp, *raw)
                }
            }
            Tail::Blob(h) => {
                let loc = *self.blobs.read().get(h)?;
                self.read_blob(loc, writer_id, *h)
            }
        };
        {
            let el = t_tail.elapsed().as_nanos() as u64;
            ST_TAIL.0.fetch_add(el, Ordering::Relaxed);
            ST_TAIL.1.fetch_add(1, Ordering::Relaxed);
        }
        let out = match rec.whole {
            Some(h) => {
                let loc = *self.blobs.read().get(&h)?;
                self.read_blob(loc, writer_id, h).or_else(|| fail("whole-blob"))
            }
            None if !rec.fields.is_empty() => {
                let keytab = self.keys_tab.read();
                let mut parts = Vec::with_capacity(rec.fields.len());
                for (kid, val) in &rec.fields {
                    let key = keytab.get(*kid as usize)?; // parse checked bounds
                    let bytes = match val {
                        FieldVal::Inline { raw } => raw.clone(),
                        FieldVal::Hash(h) => {
                            let loc = *self.blobs.read().get(h)?;
                            self.read_blob(loc, writer_id, *h)
                                .or_else(|| fail("field-blob"))?
                        }
                    };
                    parts.push(chunknbt::FieldBytes { key: key.clone(), inline: matches!(val, FieldVal::Inline { .. }), bytes });
                }
                drop(keytab);
                let pos = if rec.pos_from_key {
                    Some(((key >> 32) as i32, (key & 0xffff_ffff) as i32))
                } else {
                    None
                };
                match chunknbt::join_fields(&parts, pos) {
                    Ok(v) => Some(v),
                    Err(e) => fail(&format!("join_fields: {e}")),
                }
            }
            None => {
                let mut tail = tail_bytes.or_else(|| fail("tail"))?;
                // v0.9.105: reinsert the structure starts' chunkX/chunkZ pairs
                // from the chunk key BEFORE join — one byte-level pass covers
                // all three join paths (fused direct, fused Value, legacy).
                // Total: any walk surprise keeps the tail unchanged.
                if rec.starts_from_key {
                    tail = chunknbt::reinsert_start_coords(
                        &tail,
                        ((key >> 32) as i32, (key & 0xffff_ffff) as i32),
                    );
                }
                let t_sec = std::time::Instant::now();
                let blobs = self.blobs.read();
                let mut locs = Vec::with_capacity(rec.sections.len());
                for h in &rec.sections {
                    locs.push(*blobs.get(h)?);
                }
                drop(blobs);
                // batched load: one segs pass, per-slab dedup, borrowed slices
                let loaded = match self.load_sections(&locs, writer_id) {
                    Some(l) => l,
                    None => return fail("section-blob"),
                };
                let slices_raw: Vec<&[u8]> = loaded
                    .refs
                    .iter()
                    .map(|(i, s, e)| &loaded.keep[*i][*s as usize..*e as usize])
                    .collect();
                // GLOB members (0xCB/0xCC) convert back to canonical CSEC
                // here — reads are the only place GLOB bytes exist. Results
                // are cached by the section's content hash (member bytes are
                // immutable + registry is append-only = pure function), so
                // each member decodes once per process, not once per read.
                let mut canon: Vec<Option<Arc<Vec<u8>>>> = Vec::with_capacity(slices_raw.len());
                let t_glob = std::time::Instant::now();
                for (i, s) in slices_raw.iter().enumerate() {
                    let c = self.glob_to_canon_cached(rec.sections[i], s);
                    if c.is_some() {
                        ST_GLOB_CONV.1.fetch_add(1, Ordering::Relaxed);
                    }
                    canon.push(c);
                }
                {
                    ST_GLOB_CONV.0.fetch_add(t_glob.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                let mut slices: Vec<&[u8]> = Vec::with_capacity(slices_raw.len());
                for (i, s) in slices_raw.iter().enumerate() {
                    match &canon[i] {
                        Some(c) => slices.push(c.as_slice()),
                        None => slices.push(s),
                    }
                }
                {
                    let el = t_sec.elapsed().as_nanos() as u64;
                    ST_SECTLOAD.0.fetch_add(el, Ordering::Relaxed);
                    ST_SECTLOAD.1.fetch_add(1, Ordering::Relaxed);
                }
                // shift-ref resolution (v0.7): [0xC9] members expand to
                // canonical CSEC3 against their chunk-local target; keys are
                // re-mixed so the fused emit cache stays content-keyed.
                let t_shr = std::time::Instant::now();
                let resolved = match chunknbt::resolve_shifts(&slices, &rec.sections) {
                    Some(r) => r,
                    None => return fail("shift-resolve"),
                };
                {
                    ST_SHIFT_RES.0.fetch_add(t_shr.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    ST_SHIFT_RES.1.fetch_add(1, Ordering::Relaxed);
                }
                let any_shift = !resolved.is_empty();
                let mut shift_store: Vec<Arc<Vec<u8>>> = Vec::new();
                let mut keys: Vec<chunknbt::Hash> = Vec::with_capacity(rec.sections.len());
                for (i, r) in resolved.iter().enumerate() {
                    match r {
                        Some((nk, b)) => {
                            shift_store.push(b.clone());
                            keys.push(*nk);
                        }
                        None => keys.push(rec.sections[i]),
                    }
                }
                let slices: Vec<&[u8]> = if any_shift {
                    let mut v = Vec::with_capacity(slices.len());
                    let mut si = 0usize;
                    for (i, s) in slices.iter().enumerate() {
                        if resolved[i].is_some() {
                            v.push(shift_store[si].as_slice());
                            si += 1;
                        } else {
                            v.push(s);
                        }
                    }
                    v
                } else {
                    slices
                };
                // fused path: CSEC streams emitted straight to NBT bytes —
                // no per-section Value trees, no HashMap churn; repeat
                // sections splice from the emit cache by content hash
                let sources: Vec<chunknbt::SecSrc> = keys
                    .iter()
                    .zip(slices.iter())
                    .map(|(h, s)| chunknbt::SecSrc { h: *h, b: s })
                    .collect();
                let t_join = std::time::Instant::now();
                // v0.9.102: coords reinsert ONLY for flagged pos-free recipes
                // (modes 8/10) — explicit, no content guessing.
                let pos = if rec.pos_from_key {
                    Some(((key >> 32) as i32, (key & 0xffff_ffff) as i32))
                } else {
                    None
                };
                let fused = chunknbt::join_fused(&sources, &tail, pos);
                {
                    let el = t_join.elapsed().as_nanos() as u64;
                    ST_JOIN_FUSED.0.fetch_add(el, Ordering::Relaxed);
                    ST_JOIN_FUSED.1.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(v) = fused {
                    // v0.9.82 fix: NOT a bare `return` — the early return
                    // skipped the result-cache post-match below, so region
                    // (fused-path) chunks never got cached while whole-mode
                    // stores did (654 = exactly the entity warm reads).
                    Some(v)
                } else {
                    let t_leg = std::time::Instant::now();
                    let sec_bytes: Vec<Vec<u8>> = slices.iter().map(|s| s.to_vec()).collect();
                    let r = match chunknbt::join(&sec_bytes, &tail, pos) {
                        Ok(v) => Some(v),
                        Err(e) => fail(&format!("join: {e}")),
                    };
                    {
                        let el = t_leg.elapsed().as_nanos() as u64;
                        ST_JOIN_LEGACY.0.fetch_add(el, Ordering::Relaxed);
                        ST_JOIN_LEGACY.1.fetch_add(1, Ordering::Relaxed);
                    }
                    r
                }
            }
        };
        // v0.9.82: a successful decode of a located recipe is cached keyed
        // by the chunk key, stamped with the record's (seg, off, len) —
        // the stamp IS the invalidation (any rewrite lands at a new
        // record location; pending recipes never reach here).
        match (out, &loc) {
            (Some(v), Loc::Seg(s, o, l)) => self.res_return(key, *s, *o, *l, v),
            (v, _) => v,
        }
    }

    /// Batched section load: per-slab dedup (a chunk's
    /// 131 sections usually live in one or two slabs), slab-cache fill.
    /// Returns owned buffers + (buffer idx, start, end) refs per section.
    /// v0.9.70: reads go through seg_read_body — writer-segment slabs are
    /// served from the append buffer without flushing it. The segs guard
    /// is NOT held across reads: append() takes segs.write() under the
    /// writer mutex on roll, so nesting segs.read around a writer-lock
    /// acquisition would invert the lock order.
    fn load_sections(
        &self,
        locs: &[BlobLoc],
        _writer_id: Option<u32>,
    ) -> Option<LoadedSections> {
        let mut keep: Vec<Arc<Vec<u8>>> = Vec::with_capacity(8);
        let mut refs = Vec::with_capacity(locs.len());
        let mut slab_map: HashMap<(u32, u64), usize> = HashMap::new();
        let mut fresh_slabs: Vec<((u32, u64), Arc<Vec<u8>>)> = Vec::new();
        // one cache-lock pass for all hits (131 lock/unlock pairs per chunk
        // were measurable against the actual work)
        {
            let cache = self.slab_cache.lock();
            for loc in locs {
                if loc.slab {
                    let skey = (loc.seg, loc.off);
                    if slab_map.contains_key(&skey) {
                        continue;
                    }
                    if let Some(cached) = cache.get(&skey) {
                        let idx = keep.len();
                        keep.push(cached);
                        slab_map.insert(skey, idx);
                        ST_SLAB_HIT.1.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        for loc in locs {
            if loc.slab {
                let skey = (loc.seg, loc.off);
                if let Some(&idx) = slab_map.get(&skey) {
                    // cached or already loaded in this pass
                    if keep[idx].len() as u64 >= loc.slab_off as u64 + loc.raw_len as u64 {
                        refs.push((idx, loc.slab_off, loc.slab_off + loc.raw_len));
                        continue;
                    }
                    // entry exists but is an unsealed-writer placeholder: fall
                    // through to the full load below
                }
                let hdr = self.seg_read_body(loc.seg, loc.off, 12)?;
                let kind = hdr[0] & 0x3f; // 0x80 = GLOB, 0x40 = hot tier
                if kind != 5 && kind != 8 {
                    return None;
                }
                // GLOB slabs (kind | 0x80) start their data one byte later
                let hlen = if hdr[0] & 0x80 != 0 { 13usize } else { 12usize };
                let cl = u32::from_le_bytes(hdr[2..6].try_into().ok()?) as usize;
                let raw_total = u32::from_le_bytes(hdr[6..10].try_into().ok()?);
                let data = self.seg_read_body(loc.seg, loc.off + hlen as u64, cl)?;
                let t_dec = std::time::Instant::now();
                let raw = Arc::new(self.decompress(loc.dict_id, &data, raw_total)?);
                {
                    ST_SLAB_MISS.0.fetch_add(raw_total as u64, Ordering::Relaxed);
                    ST_SLAB_MISS.1.fetch_add(1, Ordering::Relaxed);
                    ST_DECOMP.0.fetch_add(t_dec.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    ST_DECOMP.1.fetch_add(1, Ordering::Relaxed);
                }
                if (loc.slab_off + loc.raw_len) as usize > raw.len() {
                    return None;
                }
                fresh_slabs.push((skey, raw.clone()));
                let idx = match slab_map.get(&skey) {
                    Some(&i) if keep[i].len() as u64 >= loc.slab_off as u64 + loc.raw_len as u64 => i,
                    _ => {
                        let idx = keep.len();
                        keep.push(raw);
                        slab_map.insert(skey, idx);
                        idx
                    }
                };
                refs.push((idx, loc.slab_off, loc.slab_off + loc.raw_len));
            } else {
                let data = self.seg_read_body(
                    loc.seg,
                    loc.off + loc.header_len(),
                    loc.comp_len as usize,
                )?;
                let raw = Arc::new(self.decompress(loc.dict_id, &data, loc.raw_len)?);
                let idx = keep.len();
                keep.push(raw);
                refs.push((idx, 0, loc.raw_len));
            }
        }
        if !fresh_slabs.is_empty() {
            let mut sc = self.slab_cache.lock();
            for (k, v) in fresh_slabs {
                sc.put(k, v);
            }
        }
        Some(LoadedSections { keep, refs })
    }

    fn read_blob(&self, loc: BlobLoc, _writer_id: Option<u32>, h: Hash) -> Option<Vec<u8>> {
        if loc.slab {
            let key = (loc.seg, loc.off);
            if let Some(cached) = self.slab_cache.lock().get(&key) {
                let s = cached.get(loc.slab_off as usize..(loc.slab_off + loc.raw_len) as usize)?;
                return self.glob_to_canon(s);
            }
            let hdr = self.seg_read_body(loc.seg, loc.off, 12)?;
            let kind = hdr[0] & 0x3f; // 0x80 = GLOB, 0x40 = hot tier
            if kind != 5 && kind != 8 {
                return None;
            }
            // GLOB slabs (kind | 0x80) carry one extra header byte (reg_w);
            // its value is informational, the data just starts one byte later
            let hlen = if hdr[0] & 0x80 != 0 { 13usize } else { 12usize };
            let cl = u32::from_le_bytes(hdr[2..6].try_into().ok()?) as usize;
            let raw_total = u32::from_le_bytes(hdr[6..10].try_into().ok()?);
            let data = self.seg_read_body(loc.seg, loc.off + hlen as u64, cl)?;
            let raw = self.decompress(loc.dict_id, &data, raw_total)?;
            let out = raw
                .get(loc.slab_off as usize..(loc.slab_off + loc.raw_len) as usize)?
                .to_vec();
            self.slab_cache.lock().put(key, Arc::new(raw));
            return self.glob_to_canon(&out);
        }
        // v0.9.77: single (non-slab) blobs decompressed once per process —
        // the decoded bytes are a pure function of the content hash
        if loc.raw_len <= 4 * 1024 * 1024 {
            if let Some(c) = self.tail_cache.lock().get(&h) {
                return Some((*c).clone());
            }
        }
        let t_p = std::time::Instant::now();
        let data = self.seg_read_body(
            loc.seg,
            loc.off + loc.header_len(),
            loc.comp_len as usize,
        )?;
        ST_TAIL_PREAD.0.fetch_add(t_p.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ST_TAIL_PREAD.1.fetch_add(1, Ordering::Relaxed);
        let t_d = std::time::Instant::now();
        let out = self.decompress(loc.dict_id, &data, loc.raw_len)?;
        ST_TAIL_DEC.0.fetch_add(t_d.elapsed().as_nanos() as u64, Ordering::Relaxed);
        ST_TAIL_DEC.1.fetch_add(1, Ordering::Relaxed);
        if loc.raw_len <= 4 * 1024 * 1024 {
            let t_c = std::time::Instant::now();
            self.tail_cache.lock().put(h, Arc::new(out.clone()));
            ST_TAIL_PUT.0.fetch_add(t_c.elapsed().as_nanos() as u64, Ordering::Relaxed);
            ST_TAIL_PUT.1.fetch_add(1, Ordering::Relaxed);
        }
        Some(out)
    }

    // ---- v0.9.65: attach-time prefetch — the live tail is the first touch --

    /// Decompress the store's sealed batch + slab bodies into the slab cache
    /// BEFORE the server asks for its first chunk. The live-path tail (CI:
    /// container fp99=738 us vs anvil 179 us; lat99 local: cold p99=702 us,
    /// max=13.7 ms — warm p99=13 us) is exactly the first-touch decompression
    /// of a compressed recipe batch or a packed slab; after the warm-up every
    /// read is a cache hit and the tail collapses into the join cost.
    /// Order: batches first (EVERY chunk read parses its recipe and a batch
    /// miss decompresses a whole compressed frame), then slabs in append
    /// order — the pack pass writes spawn-area sections first, matching a
    /// boot's spiral fetch. The walk stops once the decompressed footprint
    /// exceeds the cache budget (further inserts would only churn the FIFO);
    /// writer-segment records are skipped (fresh writes stay pay-on-first-
    /// touch, they are the hot set by definition). CSAVES_PREFETCH=0 opts
    /// out. Returns (batches, slabs, bytes) warmed.
    pub fn prefetch_slabs(&self) -> (usize, usize, u64) {
        let gated = std::env::var("CSAVES_PREFETCH")
            .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
            .unwrap_or(false);
        if gated {
            return (0, 0, 0);
        }
        let cap = self.cfg.slab_cache;
        let writer_id = self.writer_seg_id();
        // v0.9.78/79: writer-segment frames ARE prefetched now — after a
        // restart the writer segment holds yesterday's autosaves, exactly
        // what the server reads first, and the 0.9.65 skip left them on the
        // expensive first-touch path (paper live rp99 ~800 us vs p50 10).
        // Frames still in the append state read THROUGH the buffer
        // (seg_read_body) — trustworthy bytes either way.
        // distinct batch frames (seg, boff), sorted by append order
        let batches: Vec<(u32, u64)> = {
            let idx = self.batch_idx.lock();
            let chunks = self.chunks.read();
            let mut m: std::collections::HashSet<(u32, u64)> = Default::default();
            for (k, (boff, _s, _r)) in idx.iter() {
                if let Some((seg, _o, _l)) = chunks.get(k) {
                    if Some(*seg) != writer_id {
                        m.insert((*seg, *boff));
                    } else {
                        // v0.9.79: writer-segment candidates read through
                        // the append state, no disk-boundary filter needed
                        m.insert((*seg, *boff));
                    }
                }
            }
            let mut v: Vec<(u32, u64)> = m.into_iter().collect();
            v.sort_unstable();
            v
        };
        // distinct slab frames (seg, off, dict), append order
        let slabs: Vec<(u32, u64, u8)> = {
            let blobs = self.blobs.read();
            let mut m: HashMap<(u32, u64), u8> = HashMap::new();
            for l in blobs.values() {
                if l.slab || Some(l.seg) != writer_id {
                    m.insert((l.seg, l.off), l.dict_id);
                }
            }
            let mut v: Vec<(u32, u64, u8)> = m.into_iter().map(|(k, d)| (k.0, k.1, d)).collect();
            v.sort_unstable();
            v
        };
        // v0.9.75: members per slab frame — the canon warm-up converts every
        // GLOB member of a warmed frame right after the frame lands in the
        // slab cache, so the first live read of each section is a canon-cache
        // hit (the conversion is the 26%-of-warm first-touch cost otherwise)
        let frame_members: HashMap<(u32, u64), Vec<(chunknbt::Hash, u32, u32)>> = {
            let blobs = self.blobs.read();
            let mut m: HashMap<(u32, u64), Vec<(chunknbt::Hash, u32, u32)>> = HashMap::new();
            for (h, l) in blobs.iter() {
                if l.slab || Some(l.seg) != writer_id {
                    m.entry((l.seg, l.off)).or_default().push((*h, l.slab_off, l.raw_len));
                }
            }
            m
        };
        let bytes_a = std::sync::atomic::AtomicU64::new(0);
        let nb_a = std::sync::atomic::AtomicUsize::new(0);
        let ns_a = std::sync::atomic::AtomicUsize::new(0);
        let over = std::sync::atomic::AtomicBool::new(false);
        // phase 1: batches (serial — few records, budget check is sequential)
        for (seg, boff) in &batches {
            if over.load(Ordering::Relaxed) {
                break;
            }
            let ck = (*seg, *boff | (1u64 << 63));
            if self.slab_cache.lock().get(&ck).is_some() {
                continue;
            }
            let Some(raw) = self.prefetch_batch_body(*seg, *boff) else { continue };
            let sz = raw.len() as u64;
            self.slab_cache.lock().put(ck, raw);
            nb_a.fetch_add(1, Ordering::Relaxed);
            let b = bytes_a.fetch_add(sz, Ordering::Relaxed) + sz;
            if b > cap {
                over.store(true, Ordering::Relaxed);
            }
        }
        // phase 2: slabs (parallel decompression over a shared index; the
        // list is immutable — work distribution is just the index counter)
        if !slabs.is_empty() {
            let list: &[(u32, u64, u8)] = &slabs;
            let qi = std::sync::atomic::AtomicUsize::new(0);
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(6);
            std::thread::scope(|sc| {
                for _ in 0..workers {
                    sc.spawn(|| loop {
                        if over.load(Ordering::Relaxed) {
                            return;
                        }
                        let i = qi.fetch_add(1, Ordering::Relaxed);
                        if i >= list.len() {
                            return;
                        }
                        let (seg, off, dict) = list[i];
                        if self.slab_cache.lock().get(&(seg, off)).is_some() {
                            continue;
                        }
                        let Some(raw) = self.prefetch_slab_body(seg, off, dict) else {
                            continue;
                        };
                        let sz = raw.len() as u64;
                        self.slab_cache.lock().put((seg, off), raw.clone());
                        // v0.9.75: warm the canon cache for this frame's GLOB
                        // members (off the live path — attach-time)
                        if let Some(members) = frame_members.get(&(seg, off)) {
                            for (h, so, sr) in members {
                                let s = *so as usize;
                                let e = s + *sr as usize;
                                if let Some(slice) = raw.get(s..e) {
                                    let _ = self.glob_to_canon_cached(*h, slice);
                                }
                            }
                        }
                        ns_a.fetch_add(1, Ordering::Relaxed);
                        let b = bytes_a.fetch_add(sz, Ordering::Relaxed) + sz;
                        if b > cap {
                            over.store(true, Ordering::Relaxed);
                        }
                    });
                }
            });
        }
        (
            nb_a.load(Ordering::Relaxed),
            ns_a.load(Ordering::Relaxed),
            bytes_a.load(Ordering::Relaxed),
        )
    }

    /// One batch frame's decompressed body (load_batched's miss path minus
    /// the cache probe; cache key carries the batch tag bit).
    fn prefetch_batch_body(&self, seg: u32, boff: u64) -> Option<Arc<Vec<u8>>> {
        let is_writer = Some(seg) == self.writer_seg_id();
        let segs = self.segs.read();
        let s = segs.get(&seg)?;
        let sealed = !is_writer;
        // v0.9.102: kind dispatch — kind 9 header 13 B, kind 0x0B/0x0C/0x0D/0x0E
        // 17 B. The 0x0D payload is raw LZMA2 tuned (v0.9.128), 0x0E lc0
        // (v0.9.135).
        let kindb = s.read_at(boff, 1, sealed)?;
        let kind0 = kindb.first().copied()?;
        let hlen = match kind0 {
            9 => 13usize,
            0x0B | 0x0C | 0x0D | 0x0E => 17usize,
            _ => return None,
        };
        let hdr = s.read_at(boff, hlen, sealed)?;
        let cl = u32::from_le_bytes(hdr[hlen - 8..hlen - 4].try_into().ok()?) as usize;
        let raw_total = u32::from_le_bytes(hdr[hlen - 4..hlen].try_into().ok()?) as usize;
        // v0.9.78/79: same writer-segment read-through rule as
        // prefetch_slab_body — disk pread below the boundary, append-state
        // read-through above it
        let data = if is_writer {
            self.seg_read_body(seg, boff + hlen as u64, cl)
        } else {
            s.read_at(boff + hlen as u64, cl, true)
        }?;
        let bdec = if kind0 == BATCH_KIND_LZ {
            SLAB_CODEC_LZMA2_TUNE
        } else if kind0 == BATCH_KIND_LZ_LC0 {
            SLAB_CODEC_LZMA2_LC0
        } else {
            0
        };
        self.decompress(bdec, &data, raw_total as u32).map(Arc::new)
    }

    /// One slab frame's decompressed body (the read_blob slab miss path
    /// minus the cache probe and member slicing).
    fn prefetch_slab_body(&self, seg: u32, off: u64, dict_id: u8) -> Option<Arc<Vec<u8>>> {
        let is_writer = Some(seg) == self.writer_seg_id();
        let segs = self.segs.read();
        let s = segs.get(&seg)?;
        let sealed = !is_writer;
        let hdr = s.read_at(off, 13, sealed)?;
        let kind = hdr[0] & 0x3f;
        if kind != 5 && kind != 8 {
            return None;
        }
        let hlen = if hdr[0] & 0x80 != 0 { 13usize } else { 12usize };
        let cl = u32::from_le_bytes(hdr[2..6].try_into().ok()?) as usize;
        let raw_total = u32::from_le_bytes(hdr[6..10].try_into().ok()?);
        // v0.9.78/79: a writer-segment frame below the flusher's disk
        // boundary preads from disk; a frame past it (still buffered or
        // mid-write) reads THROUGH the append state (seg_read_body) — the
        // buffer answers with the exact written bytes, a hole fails the
        // read. Both paths cache trustworthy bytes; the pread-over-partial-
        // write zero-tail can no longer reach the warm cache.
        let data = if is_writer {
            self.seg_read_body(seg, off + hlen as u64, cl)
        } else {
            s.read_at(off + hlen as u64, cl, true)
        }?;
        self.decompress(dict_id, &data, raw_total).map(Arc::new)
    }

    /// Convert a member's raw bytes to canonical CSEC when they carry a
    /// GLOB form (0xCB raw-u8 legacy or 0xCC rle/u16). Reads are the only
    /// place GLOB bytes exist; every decoder and every re-pack sees
    /// canonical bytes.
    fn glob_to_canon(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        if !chunknbt::is_glob_member(bytes) {
            return Some(bytes.to_vec());
        }
        let reg = self.glob_reg.lock();
        match chunknbt::glob_any_to_section(bytes, &reg) {
            Some(c) => Some(c),
            None => {
                ST_GLOB_CONV_FAIL.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "[c-saves] GLOB member convert failed len={} reg={}",
                    bytes.len(),
                    reg.len()
                );
                None
            }
        }
    }

    /// Hash-keyed variant for the section read path: the stored member bytes
    /// are immutable (content-addressed) and the registry is append-only, so
    /// the canonical form is computed once per member and reused across
    /// reads. Returns None for non-members (caller keeps the raw slice).
    fn glob_to_canon_cached(&self, h: chunknbt::Hash, bytes: &[u8]) -> Option<Arc<Vec<u8>>> {
        if !chunknbt::is_glob_member(bytes) {
            return None;
        }
        if let Some(c) = self.canon_cache.lock().get(&h) {
            ST_GLOB_HIT.0.fetch_add(1, Ordering::Relaxed);
            return Some(c);
        }
        ST_GLOB_HIT.1.fetch_add(1, Ordering::Relaxed);
        let t = std::time::Instant::now();
        let reg = self.glob_reg.lock();
        match chunknbt::glob_any_to_section(bytes, &reg) {
            Some(c) => {
                ST_GLOB_MISS.0.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                ST_GLOB_MISS.1.fetch_add(1, Ordering::Relaxed);
                let c = Arc::new(c);
                self.canon_cache.lock().put(h, c.clone());
                Some(c)
            }
            None => {
                ST_GLOB_CONV_FAIL.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "[c-saves] GLOB member convert failed len={} reg={}",
                    bytes.len(),
                    reg.len()
                );
                None
            }
        }
    }

    pub fn debug_blob_state(&self, key: u64) -> String {
        let Some(rec) = self.load_recipe_for_debug(key) else {
            return format!("key {key:016x}: no recipe");
        };
        let mut out = String::new();
        out.push_str(&format!("whole={:?} nsec={} tail={:?}; ", rec.whole.is_some(), rec.sections.len(), matches!(rec.tail, Tail::Blob(_))));
        for h in rec.blob_hashes() {
            if let Some(l) = self.blobs.read().get(&h) {
                out.push_str(&format!("[h={:016x}.. seg={} off={} raw={} slab={} share={} soff={} sraw={} scomp={} dict={}], ",
                    h as u64, l.seg, l.off, l.raw_len, l.slab, l.share, l.slab_off, l.slab_raw, l.slab_comp, l.dict_id));
            } else {
                out.push_str(&format!("[h={:016x}.. MISSING], ", h as u64));
            }
        }
        out
    }

    /// Names of dictionary files still on disk (forensics for integrity
    /// reports: which dict versions survived GC).
    pub fn dict_files_on_disk(&self) -> Vec<String> {
        std::fs::read_dir(self.dict_dir())
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| n.starts_with("dict-"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Forensics for a chunk that failed to read: walk the read path and name
    /// the FIRST blocking stage (no recipe / recipe unreadable / blob gone
    /// from the map / segment file gone / blob range beyond the segment /
    /// dictionary version absent in RAM AND on disk / inline-tail dict gone).
    /// Integrity-scan tooling, never on the hot path.
    pub fn read_fail_reason(&self, key: u64) -> String {
        // v0.9.50: resolve the CURRENT truth in read_chunk's order (the
        // pending recipe batch wins over the committed chunks map —
        // read-your-writes), and name pristine contracts at EITHER stage:
        // a contract reads None BY DESIGN (nothing stored; the shim's null
        // read sends Paper to seed regeneration), so forensics must not
        // chase a phantom decompress failure for a chunk the container
        // intentionally does not hold — nor report a stale committed
        // contract while a superseding pending recipe is the truth.
        let (rec, stage) = if let Some(body) = self.recipe_batch.lock().get(key).cloned() {
            match self.parse_recipe_body(&body) {
                Some(r) => (r, "pending batch".to_string()),
                None => return "pending batch recipe unparseable".to_string(),
            }
        } else {
            let Some((seg, off, len)) = self.chunks.read().get(&key).copied() else {
                // v0.9.52: a region-asserted slot reads None BY DESIGN —
                // forensics must name the assertion, not chase a phantom
                // failure for a chunk the container intentionally does
                // not hold (same contract-awareness rule as v0.9.50).
                if self.cfg.pristine_region && self.region_assert_has(key) {
                    return format!(
                        "region pristine assert (slot covered, read=None by design — vanilla regenerates from the seed; no per-chunk legend at the 0.13 B/chunk tier)"
                    );
                }
                return "no recipe in chunks map".to_string();
            };
            match self.recipe_at(key, seg, off, len) {
                Some(r) => (r, format!("recipe seg={seg} off={off} len={len}")),
                None => return format!("recipe unreadable at seg={seg} off={off} len={len}"),
            }
        };
        if rec.pristine.is_some() {
            return "pristine regeneration contract (read=None by design — vanilla regenerates from the seed)".to_string();
        }
        let hashes = rec.blob_hashes();
        for h in &hashes {
            let l = match self.blobs.read().get(h) {
                Some(l) => *l,
                None => return format!("blob {h:016x} missing from blobs map"),
            };
            let segs = self.segs.read();
            let seg_total = segs.get(&l.seg).map(|s| s.total.load(Ordering::Relaxed));
            drop(segs);
            let Some(seg_total) = seg_total else {
                return format!("blob {h:016x} segment {} removed from segs", l.seg);
            };
            let end = if l.slab {
                l.slab_off as u64 + l.raw_len as u64
            } else {
                l.off + l.header_len() as u64 + l.comp_len as u64
            };
            if end > seg_total {
                return format!(
                    "blob {h:016x} range end {end} > seg {} size {seg_total}",
                    l.seg
                );
            }
            if l.dict_id != 0
                && !self.dicts.read().contains_key(&l.dict_id)
                && !self.dict_dir().join(format!("dict-{}.bin", l.dict_id)).exists()
            {
                return format!(
                    "blob {h:016x} dict v{} absent in RAM and on disk",
                    l.dict_id
                );
            }
        }
        if let Tail::Inline { dict, .. } = &rec.tail {
            if *dict != 0
                && !self.dicts.read().contains_key(dict)
                && !self.dict_dir().join(format!("dict-{dict}.bin")).exists()
            {
                return format!("inline tail dict v{dict} absent in RAM and on disk");
            }
        }
        format!(
            "map-level checks pass ({stage}, {} blob refs) — failure is in decompress/join",
            hashes.len()
        )
    }

    fn load_recipe_for_debug(&self, key: u64) -> Option<Recipe> {
        let (seg, off, len) = *self.chunks.read().get(&key)?;
        self.recipe_at(key, seg, off, len)
    }

    /// Virtual per-entry length for live accounting (BATCHED pointers
    /// resolve through batch_idx).
    fn batched_len(&self, key: u64, len: u32) -> u32 {
        if len == BATCHED {
            self.batch_idx
                .lock()
                .get(&key)
                .map(|(_, _, rl)| *rl)
                .unwrap_or(0)
        } else {
            len
        }
    }

    pub fn has_chunk(&self, key: u64) -> bool {
        if self.chunks.read().contains_key(&key) {
            return true;
        }
        // v0.9.52: an asserted slot is present-by-contract (read = None,
        // the shim's vanilla fallback regenerates it) — same semantics as
        // a per-chunk contract, at region grain.
        self.cfg.pristine_region
            && self.region_assert_has(key)
            && self.recipe_batch.lock().get(key).is_none()
    }

    /// Test/tooling face: how many decompressed bodies sit in the slab cache.
    pub fn slab_cache_entries(&self) -> usize {
        self.slab_cache.lock().map.len()
    }

    pub fn chunk_count(&self) -> usize {
        let pending = self.recipe_batch.lock();
        let chunks = self.chunks.read();
        let mut n = chunks.len()
            + pending.entries.iter().filter(|(k, _)| !chunks.contains_key(k)).count();
        // v0.9.52: asserted slots count as present-by-contract
        if self.cfg.pristine_region {
            for (&rk, bits) in self.pristine_regions.read().iter() {
                let rx = (rk >> 32) as i32;
                let rz = rk as u32 as i32;
                for s in 0..1024usize {
                    if bits[s / 64] >> (s % 64) & 1 == 1 {
                        let cx = rx * 32 + (s & 31) as i32;
                        let cz = rz * 32 + (s >> 5) as i32;
                        let k = ((cx as u64) << 32) | (cz as u64 & 0xffff_ffff);
                        if !chunks.contains_key(&k) && pending.get(k).is_none() {
                            n += 1;
                        }
                    }
                }
            }
        }
        n
    }

    pub fn keys(&self) -> Vec<u64> {
        let pending = self.recipe_batch.lock();
        let chunks = self.chunks.read();
        let mut v: Vec<u64> = chunks.keys().copied().collect();
        for (k, _) in pending.entries.iter() {
            if !chunks.contains_key(k) {
                v.push(*k);
            }
        }
        // v0.9.52: synthesize the asserted slots (present-by-contract)
        if self.cfg.pristine_region {
            for (&rk, bits) in self.pristine_regions.read().iter() {
                let rx = (rk >> 32) as i32;
                let rz = rk as u32 as i32;
                for s in 0..1024usize {
                    if bits[s / 64] >> (s % 64) & 1 == 1 {
                        let cx = rx * 32 + (s & 31) as i32;
                        let cz = rz * 32 + (s >> 5) as i32;
                        let k = ((cx as u64) << 32) | (cz as u64 & 0xffff_ffff);
                        if !chunks.contains_key(&k) && pending.get(k).is_none() {
                            v.push(k);
                        }
                    }
                }
            }
        }
        v
    }

    /// v0.9.67: committed chunk keys ordered by their on-disk location
    /// (segment id, then record offset). A full-container walk in this
    /// order streams every packed slab frame exactly once — each
    /// decompressed slab serves the ~dozens of neighboring members read
    /// right after it — instead of re-decompressing a fresh frame per key
    /// in HashMap order (the worst-case verify paid ~20 ms/chunk in slab
    /// misses; ordered, the amortized read cost collapses). Batched
    /// pointers resolve through batch_idx at read time, so the ORDER is
    /// the only thing this accessor sells; content and semantics are
    /// untouched. Pending (unflushed) keys and contract-only slots have
    /// no location and stay out — callers union with keys() as needed.
    pub fn keys_sorted_by_location(&self) -> Vec<u64> {
        let chunks = self.chunks.read();
        let mut v: Vec<(u32, u64, u64)> = chunks
            .iter()
            .map(|(&k, &(seg, off, _len))| (seg, off, k))
            .collect();
        v.sort_unstable();
        v.into_iter().map(|(_, _, k)| k).collect()
    }

    pub fn delete_chunk(&self, key: u64) -> Result<(), String> {
        self.flush_recipe_batch();
        self.last_written.lock().remove(&key);
        let old = self.chunks.write().remove(&key);
        if let Some((seg, off, len)) = old {
            if let Some(rec) = self.recipe_at(key, seg, off, len) {
                self.drop_recipe_refs(&rec);
            }
            let rl = self.batched_len(key, len);
            if let Some(s) = self.segs.read().get(&seg) {
                s.live.fetch_sub(8 + rl as u64, Ordering::Relaxed);
            }
            if len == BATCHED {
                self.batch_idx.lock().remove(&key);
            }
        }
        let mut body = vec![3u8];
        body.extend_from_slice(&key.to_le_bytes());
        self.append(&body).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// fsync all segments + flush buffers (end of a save cycle).
    pub fn sync(&self) {
        if self.reg_dirty.swap(false, Ordering::Relaxed) {
            let _ = self.persist_glob_reg();
        }
        self.flush_recipe_batch();
        self.flush_writer();
        // v0.9.68: NO fsync under the writer lock — append and (since
        // v0.9.70) the buffer read-through hold it for microseconds; a
        // 10-500 ms fsync across it was the fetch-meter outlier source. The
        // segs loop below already syncs the writer segment's inode through
        // its read handle (fsync is per-inode), so the dedicated
        // writer-handle fsync was redundant.
        let segs = self.segs.read();
        for s in segs.values() {
            let _ = s.sync_data_seg();
            // NO ensure_mmap here: the WRITER segment is still appending —
            // an early map would pin a stale length for the seg's whole
            // life (the fallback pread covers reads meanwhile; the writer
            // seg gets its full map at roll/seal/scan once complete).
        }
    }

    /// Seal the active segment: flush, fsync, and detach it as the writer so
    /// the next append opens a fresh segment. Sealed segments become immutable
    /// (mmap reads) and eligible for background compaction.
    pub fn seal(&self) {
        if self.reg_dirty.swap(false, Ordering::Relaxed) {
            let _ = self.persist_glob_reg();
        }
        self.flush_recipe_batch();
        // flush + detach under ONE short lock acquisition (no fsync inside —
        // the live read/write paths contend on this lock), then fsync the
        // sealed segment's inode through its segs read handle (fsync is
        // per-inode; the dedicated writer-handle fsync bought nothing but
        // held the lock across the whole syscall — v0.9.68).
        let seg_id = {
            let mut wg = self.writer.lock();
            if let Some(w) = wg.as_mut() {
                // v0.9.71: hand the tail to the flusher and wait for it to
                // land — the segment must be complete before it detaches
                // (sealed = mmap reads; an unwritten tail would read zeros).
                // The drain holds the writer mutex; the flusher never needs
                // it, so the wait cannot deadlock. The fsync moved below,
                // outside the lock (per-inode, v0.9.68).
                self.hand_off_buffer(w);
                let target = w.written;
                self.drain_flusher(target);
            }
            let id = wg.as_ref().map(|w| w.seg_id);
            *wg = None;
            id
        };
        if let Some(id) = seg_id {
            let segs = self.segs.read();
            if let Some(s) = segs.get(&id) {
                let _ = s.sync_data_seg();
                s.ensure_mmap(); // the sealed segment is complete — map it, drop the fd
            }
        }
    }

    pub fn disk_bytes(&self) -> u64 {
        self.segs.read().values().map(|s| s.total.load(Ordering::Relaxed)).sum()
    }

    pub fn logical(&self) -> u64 {
        self.logical_bytes.load(Ordering::Relaxed)
    }

    pub fn stats_json(&self) -> String {
        format!(
            r#"{{"chunks":{},"blobs":{},"dedup_hits":{},"writes":{},"reads":{},"disk":{},"logical":{},"dict_v":{}}}"#,
            self.chunk_count(),
            self.blobs.read().len(),
            self.dedup_hits.load(Ordering::Relaxed),
            self.writes.load(Ordering::Relaxed),
            self.reads.load(Ordering::Relaxed),
            self.disk_bytes(),
            self.logical(),
            self.cur_dict.load(Ordering::Relaxed)
        )
    }

    /// Exact on-disk accounting: every byte of the container attributed to
    /// record framing, blob headers, compressed payload, slabs, recipes or
    /// dictionaries. Returns a JSON object.
    pub fn profile_json(&self) -> String {
        let blobs = self.blobs.read();
        let mut rec_frame = 0u64; // 8-byte [len][crc] per record
        let mut blob_hdr = 0u64; // kind-4 headers
        let mut blob_comp = 0u64; // compressed bytes in kind-4
        let mut blob_n = 0u64;
        let mut slab_frame = 0u64; // kind-5 headers (12) + framing, full
        let mut slab_comp = 0u64; // compressed slab streams
        let mut slab_share = 0u64; // sum of member shares (attribution view)
        let mut slab_n = 0u64; // members
        let mut raw_regular = 0u64;
        let mut slab_seen: std::collections::HashSet<(u32, u64)> = std::collections::HashSet::new();
        let mut slab_records: std::collections::HashMap<(u32, u64), (u64, u64, usize)> =
            std::collections::HashMap::new(); // -> (frame, comp, members)
        for l in blobs.values() {
            if l.slab {
                slab_n += 1;
                slab_share += l.share as u64;
                let e = slab_records.entry((l.seg, l.off)).or_insert((0, 0, 0));
                e.2 += 1;
            } else {
                blob_n += 1;
                blob_hdr += l.header_len();
                blob_comp += l.comp_len as u64;
                raw_regular += l.raw_len as u64;
                rec_frame += 8;
            }
        }
        for (&(seg, off), e) in slab_records.iter_mut() {
            // reconstruct the kind-5 record size: hdr 12 + comp; framing 8
            if let Some(s) = self.segs.read().get(&seg) {
                let hdr = s.read_at(off, 12, true);
                if let Some(h) = hdr {
                    let cl = u32::from_le_bytes(h[2..6].try_into().unwrap()) as u64;
                    e.0 = 8 + 12 + cl;
                    e.1 = cl;
                }
            }
            slab_frame += e.0;
            slab_comp += e.1;
        }
        // recipes: live chunk records (BATCHED pointers resolve via batch_idx)
        let mut rec_bytes = 0u64;
        {
            let chunks = self.chunks.read();
            for (k, (_s, _o, l)) in chunks.iter() {
                let rl = if *l == BATCHED {
                    self.batch_idx.lock().get(k).map(|(_, _, r)| *r as u64).unwrap_or(0)
                } else {
                    *l as u64
                };
                rec_bytes += 8 + rl;
            }
        }
        // dictionaries on disk
        let mut dict_bytes = 0u64;
        if let Ok(rd) = fs::read_dir(self.dict_dir()) {
            for e in rd.flatten() {
                dict_bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        // segment headers that are unaccounted (should be ~0)
        let attributed = rec_frame + blob_hdr + blob_comp + slab_frame + rec_bytes;
        let disk = self.disk_bytes();
        let unattr = disk.saturating_sub(attributed);
        let mut s = String::with_capacity(1024);
        s.push_str("{");
        s.push_str(&format!(r#""disk":{disk},"#));
        s.push_str(&format!(r#""recipes":{{"count":{},"bytes":{rec_bytes}}},"#, self.chunk_count()));
        s.push_str(&format!(
            r#""blobs_regular":{{"count":{blob_n},"headers":{blob_hdr},"comp":{blob_comp},"raw":{raw_regular}}},"#
        ));
        s.push_str(&format!(
            r#""slabs":{{"records_frame":{slab_frame},"comp":{slab_comp},"members":{slab_n},"member_share":{slab_share}}},"#
        ));
        s.push_str(&format!(r#""dicts":{dict_bytes},"#));
        s.push_str(&format!(r#""write_skip":{},"#, ST_WRITE_SKIP.load(Ordering::Relaxed)));
        s.push_str(&format!(
            r#""pristine":{{"canon_kept":{},"unfresh_stored":{},"flips":{}}},"#,
            ST_PRISTINE_CANON.load(Ordering::Relaxed),
            ST_PRISTINE_UNFRESH.load(Ordering::Relaxed),
            self.pristine_flips.load(Ordering::Relaxed)
        ));
        s.push_str(&format!(r#""unattributed":{unattr}"#));
        s.push_str("}");
        s
    }

    /// Per-blob compressed-size histogram bucketed by raw size class
    /// (write-path insight: which payload sizes dominate the container).
    pub fn blob_histogram_json(&self) -> String {
        let buckets: [(u64, &str); 8] = [
            (128, "b<=128"),
            (512, "b<=512"),
            (2048, "b<=2k"),
            (4096, "b<=4k"),
            (16384, "b<=16k"),
            (65536, "b<=64k"),
            (262144, "b<=256k"),
            (u64::MAX, "b>256k"),
        ];
        let mut out = String::from("{");
        let blobs = self.blobs.read();
        let mut raw_tot = vec![0u64; buckets.len()];
        let mut comp_tot = vec![0u64; buckets.len()];
        let mut cnt = vec![0u64; buckets.len()];
        for l in blobs.values() {
            let raw = l.raw_len as u64;
            let i = buckets.iter().position(|(t, _)| raw <= *t).unwrap_or(buckets.len() - 1);
            cnt[i] += 1;
            raw_tot[i] += raw;
            comp_tot[i] += if l.slab { l.share as u64 } else { l.body_len() };
        }
        for (i, (_, name)) in buckets.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#""{}":{{"n":{},"raw":{},"disk":{}}}"#,
                name, cnt[i], raw_tot[i], comp_tot[i]
            ));
        }
        out.push('}');
        out
    }

    // ---- compaction ----

    /// Pack accumulated small-blob candidates into kind-5 slab record(s) in
    /// the current segment, then point their index entries at the slab.
    fn flush_slab_cands(&self, cands: &mut Vec<(Hash, u32, BlobLoc, Vec<u8>)>, worst_id: u32) {
        if cands.is_empty() {
            return;
        }
        // v0.9.98 CLASS PARTITION: tail members (0x0A fallback NBT) ride
        // their own slab streams, sections theirs. Measured on the drained
        // JJ corpus: the g0 marginal cost inside the mixed stream is +31 KB
        // over standalone (745,784 vs 714,761 B — model pollution: LZMA2's
        // literal contexts see two content families alternating), while the
        // reverse pollution is negligible. The partition is a pure function
        // of the member's first byte (self-describing by magic), so
        // pack -> scan -> pack converges; the relative order inside each
        // pool is preserved, and tails never touch the state registry (the
        // glob conversion rejects non-CSEC members), so registry gid
        // assignment order — and with it every stream byte — is unchanged
        // for the section pool.
        {
            let mut any_tail = false;
            let mut any_rest = false;
            for c in cands.iter() {
                if c.3.first() == Some(&0x0A) {
                    any_tail = true;
                } else {
                    any_rest = true;
                }
                if any_tail && any_rest {
                    break;
                }
            }
            if any_tail && any_rest {
                let mut tails: Vec<(Hash, u32, BlobLoc, Vec<u8>)> = Vec::new();
                let mut rest: Vec<(Hash, u32, BlobLoc, Vec<u8>)> = Vec::new();
                for c in cands.drain(..) {
                    if c.3.first() == Some(&0x0A) {
                        tails.push(c);
                    } else {
                        rest.push(c);
                    }
                }
                self.flush_slab_cands(&mut rest, worst_id);
                self.flush_slab_cands(&mut tails, worst_id);
                return;
            }
        }
        // split into slab-sized groups — v0.9.128: the GLOBAL LEX WALK.
        // The v0.9.106 lex sort ran INSIDE each slab group, but the group
        // SPLIT itself followed arrival order: a 10.26 MB class pool was
        // bucketed by arrival and each bucket lex-sorted separately, so the
        // cross-slab matches the lex clustering earns never formed (the
        // dumped whole-pool lex stream prices at 118,261 B vs the shipped
        // 166,857 for the same 4,994 g26 members — the two-window loss plus
        // arrival-order buckets, not the entry table). The sort now runs on
        // the WHOLE pool BEFORE the split: slabs become contiguous lex
        // ranges, every window sees its full lexical neighborhood, and slab
        // membership itself turns content-deterministic (pack -> scan ->
        // pack re-sorts the same bytes into the same groups — strictly more
        // stable than the arrival-order membership it replaces). Tails keep
        // arrival order (the sim_probe matrix priced lex at +0.26% there).
        let pool_is_tails = cands
            .first()
            .map(|c| c.3.first() == Some(&0x0A))
            .unwrap_or(false);
        if self.cfg.slab_lex && !pool_is_tails {
            cands.sort_by(|a, b| a.3.cmp(&b.3));
        }
        let slab_raw_cap = if self.whole_mode.load(Ordering::Relaxed) {
            self.cfg.slab_max_raw_whole
        } else {
            self.cfg.slab_max_raw
        };
        let mut groups: Vec<Vec<(Hash, u32, BlobLoc, Vec<u8>)>> = Vec::new();
        let mut cur: Vec<(Hash, u32, BlobLoc, Vec<u8>)> = Vec::new();
        let mut cur_raw = 24usize; // entry table floor
        for c in cands.drain(..) {
            let need = 24 + c.3.len();
            if !cur.is_empty() && cur_raw + need > slab_raw_cap {
                groups.push(std::mem::take(&mut cur));
                cur_raw = 24;
            }
            cur_raw += need;
            cur.push(c);
        }
        if !cur.is_empty() {
            groups.push(cur);
        }
        // v0.9.106: content-similarity walk. At this point the pool is
        // HOMOGENEOUS (the partition above recursed the mixed case away)
        // and — since v0.9.128 — ALREADY globally lex-sorted: the per-group
        // sort below is a no-op belt-and-suspenders that keeps the old gate
        // semantics when CSAVES_SLAB_LEX=0. Canonical members lead with
        // palette+form bytes and glob members share the registry frame, so
        // lex clusters same-palette / same-shape members adjacently and the
        // cold window matches their long identical prefixes and
        // near-identical band regions. The sort is a pure content function
        // — bodies are unique within the pool (hash-deduped candidates), so
        // the compare never ties and the order is deterministic across
        // processes. It happens BEFORE the GLOB conversion, so registry gid
        // assignment (first-reference order) shifts with the walk —
        // internally consistent, roundtrip exact, and the pack->scan->pack
        // stability gate re-derives every identity from content, not order.
        let tails_pool = groups
            .first()
            .and_then(|g| g.first())
            .map(|c| c.3.first() == Some(&0x0A))
            .unwrap_or(false);
        if self.cfg.slab_lex && !tails_pool {
            for g in groups.iter_mut() {
                g.sort_by(|a, b| a.3.cmp(&b.3));
            }
        }
        // ---- Phase A (serial, group order): build BOTH variant streams per
        // group. The GLOB conversion order is IDENTICAL to the serial flow
        // (groups in order, members in order, same `len() <= 65536` gate per
        // group), so registry gids and every stream byte match the old
        // single-threaded pack — drained containers stay byte-identical.
        struct GVar {
            stream: Vec<u8>,
            tab_len: usize,
            lens: Vec<usize>,
        }
        struct GBuild {
            group: Vec<(Hash, u32, BlobLoc, Vec<u8>)>,
            canon: GVar,
            /// (variant stream, reg_w: 1 = all-u8 gids, 2 = u16 present)
            glob: Option<(GVar, u8)>,
            /// v0.9.98: the plain-TRANSPOSED twin of `glob` — identical
            /// entry table and lens, payloads reordered y-fast (gform 6 on
            /// the members whose base form was raw u8). Compressed alongside
            /// the base variant; the smaller stream wins the window gate.
            glob_t: Option<GVar>,
            /// v0.9.97: the glob variant was built WITHOUT the 16 B hash
            /// column — one decision for the row format AND the stamp (the
            /// mismatch is what corrupts: a hashed stamp on a hashless tab
            /// misparses at scan). glob_stable && slab_hashless().
            glob_hashless: bool,
            /// v0.9.113: the mask MIXED (some rows carry the hash column,
            /// some don't) -> the hybrid stamps 0xF4/0xF3/0xF2 with the
            /// n-bit bitmap. Mutually exclusive with glob_hashless.
            glob_hybrid: bool,
            /// v0.9.113: the per-member hash-presence mask (true = row
            /// carries the 16 B write-time hash). Captured for the mint
            /// dispatch and for tests to assert the mask semantics.
            glob_hash_mask: Vec<bool>,
        }
        let _tb = std::time::Instant::now();
        let cores = std::thread::available_parallelism()
            .map(|x| x.get())
            .unwrap_or(1);
        // ---- Phase A (v0.9.33: parallel build) ---- The GLOB conversion
        // used to be ~95% of the build wall and strictly serial, because
        // registry gid assignment order pins every stream byte. The
        // conversion is now split (chunknbt): stage 1 (parse + unpack +
        // bounds + first-reference order) and stage 3 (gid map + RLE scans
        // + materialize) are PURE functions of the member bytes and run on
        // all cores; stage 2 — the palette-ref get_or_insert sweep — is the
        // only registry-touching part and runs serially in the EXACT old
        // order (group order x member order x first-reference order), so
        // registry gids, the reg_dirty discipline, every failure decision
        // and every stream byte match the serial pack.
        let total: usize = groups.iter().map(|g| g.len()).sum();
        let flat_raws: Vec<&[u8]> = groups
            .iter()
            .flat_map(|g| g.iter().map(|c| c.3.as_slice()))
            .collect();
        // stage 1 (parallel, pure)
        let mut pres: Vec<Option<chunknbt::GlobPre>> = (0..total).map(|_| None).collect();
        {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let outs: std::sync::Mutex<Vec<Option<Option<chunknbt::GlobPre>>>> =
                std::sync::Mutex::new((0..total).map(|_| None).collect());
            std::thread::scope(|sc| {
                for _ in 0..cores.min(total).max(1) {
                    sc.spawn(|| loop {
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= total {
                            break;
                        }
                        let pre = chunknbt::section_glob_pre(flat_raws[j]);
                        outs.lock().unwrap()[j] = Some(pre);
                    });
                }
            });
            for (d, p) in outs.into_inner().unwrap().into_iter().zip(pres.iter_mut()) {
                *p = d.flatten();
            }
        }
        // stage 2 (SERIAL, the only registry-touching sweep): the
        // per-member `len() <= 65536` gate mirrors section_to_glob's
        // internal check (the registry may cross the line MID-group: later
        // members then refuse conversion, exactly like the old monolithic
        // call), and the group-level reg_dirty flag fires on any growth.
        let mut pgids: Vec<Option<Vec<u32>>> = vec![None; total];
        if self.glob_enabled() {
            let mut m = 0usize;
            for group in &groups {
                let mut reg = self.glob_reg.lock();
                let before = reg.len();
                for _c in group {
                    if reg.len() <= 65536 {
                        if let Some(pre) = &pres[m] {
                            pgids[m] = chunknbt::section_glob_resolve(pre, &mut reg);
                        }
                    }
                    m += 1;
                }
                if reg.len() != before {
                    self.reg_dirty.store(true, Ordering::Relaxed);
                }
            }
        }
        // stage 3 (parallel, pure + ONE registry-read question per converted
        // member). v0.9.97: the hashless-GLOB family returns under a pack-side
        // stability gate — the worker runs the EXACT scan-side identity
        // recompute (glob_any_to_section over the persistent registry -> the
        // FULL canonical re-encode -> byte compare against the member bytes
        // that would be stored). A member that passes it can drop its 16 B
        // hash column: the scan re-derives the same identity from the same
        // bytes. A member that fails it keeps the hashed wire. The registry
        // lock is taken per member and only read — pack is offline, so the
        // contention is bounded by the converted subset.
        let mut globs: Vec<Option<Vec<u8>>> = vec![None; total];
        let mut globs_t: Vec<Option<Vec<u8>>> = vec![None; total];
        let mut stables: Vec<bool> = vec![true; total];
        // v0.9.118 NARROW: per-member narrow width for the T stream — the
        // member's own registry-mapping max, through the 1/2/4-bit ladder.
        // Byte-aligned widths only, so a narrow member (2048/1024/512 B)
        // and a u8 member (4096 B) coexist in one window without bit-residue
        // shifts; the measured mixed-stream cost is +0.9% at a 43/57
        // wide/narrow mix (JJThunder) and the win is -16.7% on the
        // fully-narrow Tectonic overworld. Members whose pre/pgid is None
        // (refused conversions) ride the twin verbatim and gate nothing.
        // COST PRE-GATE: a mostly-wide group (fewer than 75% of its
        // converting members narrow-eligible) skips the narrow twin build —
        // the mixed stream measured ABOVE the u8 twin there, so the window
        // gate would reject it and the compression would be pure pack-wall
        // cost (JJThunder keeps today's bytes and today's pack cost). The
        // window gate stays the byte-level authority: a built twin ships
        // only when it compressed smaller.
        let mut narrow_bits: Vec<u32> = vec![8; total];
        {
            let mut gbase = 0usize;
            for group in &groups {
                let (mut conv, mut narrow_ok) = (0usize, 0usize);
                for (mi, _) in group.iter().enumerate() {
                    let j = gbase + mi;
                    if let (Some(pre), Some(pgid)) = (&pres[j], &pgids[j]) {
                        conv += 1;
                        let mut gmax: u32 = 0;
                        for v in &pre.vox {
                            let g = pgid[*v as usize];
                            if g > gmax {
                                gmax = g;
                            }
                        }
                        let b = chunknbt::narrow_gid_bits(gmax);
                        narrow_bits[j] = b;
                        if b < 8 {
                            narrow_ok += 1;
                        }
                    }
                }
                if conv == 0 || (narrow_ok as f64 / conv as f64) < 0.75 {
                    for mi in 0..group.len() {
                        narrow_bits[gbase + mi] = 8;
                    }
                }
                gbase += group.len();
            }
        }
        {
            let next = std::sync::atomic::AtomicUsize::new(0);
            // v0.9.98: the worker produces BOTH glob variants per member —
            // base (plain-order payloads) and T (plain-transposed payloads,
            // gform 6). The identity-stability gate is variant-independent
            // (the scan re-derives the canonical re-encode either way), so
            // it runs once per member on the base bytes.
            let outs: std::sync::Mutex<Vec<Option<(Option<Vec<u8>>, Option<Vec<u8>>, bool)>>> =
                std::sync::Mutex::new((0..total).map(|_| None).collect());
            let pres_ref = &pres;
            let pgids_ref = &pgids;
            let narrow_ref = &narrow_bits;
            std::thread::scope(|sc| {
                for _ in 0..cores.min(total).max(1) {
                    sc.spawn(|| loop {
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= total {
                            break;
                        }
                        let r = match (&pres_ref[j], &pgids_ref[j]) {
                            (Some(pre), Some(pgid)) => {
                                chunknbt::section_glob_finish(flat_raws[j], pre, pgid)
                            }
                            _ => None,
                        };
                        let rt = match (&pres_ref[j], &pgids_ref[j]) {
                            (Some(pre), Some(pgid)) => chunknbt::section_glob_finish_as(
                                flat_raws[j],
                                pre,
                                pgid,
                                true,
                                narrow_ref[j],
                            ),
                            _ => None,
                        };
                        let stable = match &r {
                            Some(g) => {
                                let reg = self.glob_reg.lock();
                                match chunknbt::glob_member_identity(g, &reg) {
                                    Some(canon) => canon == flat_raws[j],
                                    // unresolvable reconstruction = keep hashes
                                    None => false,
                                }
                            }
                            // non-converting members store their canonical
                            // bytes verbatim — the scan hashes those bytes,
                            // which IS the write-time key by construction
                            None => true,
                        };
                        outs.lock().unwrap()[j] = Some((r, rt, stable));
                    });
                }
            });
            for (i, d) in outs.into_inner().unwrap().into_iter().enumerate() {
                if let Some((g, gt, s)) = d {
                    globs[i] = g;
                    globs_t[i] = gt;
                    stables[i] = s;
                }
            }
        }
        drop(flat_raws);
        drop(pres);
        drop(pgids);
        // group offsets into the flat member arrays
        let mut offs = Vec::with_capacity(groups.len() + 1);
        let mut acc = 0usize;
        offs.push(0);
        for g in &groups {
            acc += g.len();
            offs.push(acc);
        }
        let builds: Vec<GBuild> = groups
            .into_iter()
            .enumerate()
            .map(|(gi, group)| {
                let n = group.len();
                // SLAB V2 (kind 8): entry table = varint zigzag(id delta) ++
                // varint(raw len) ++ 16B hash per member, then concatenated
                // raws. v1 spent 8 fixed bytes/member on id+len; with ids
                // assigned in walk order the deltas are ~1 byte, lens ~1-2
                // bytes.
                // v0.9.91: CANON slabs drop the hash column under the 0xFA/
                // 0xF9 stamps (identity = hash_of(stored bytes), recomputed
                // at scan; -20.4% of the stream). GLOB slabs keep hashes:
                // their stored gid bytes hash differently from the canonical
                // identities the write path dedups on.
                let nh = slab_hashless();
                let build = |lens: &[usize], raws: &[&[u8]], mask: &[bool]| -> (Vec<u8>, usize) {
                    let mut tab = Vec::with_capacity(n * 4);
                    // v0.9.113: mixed masks mint the hybrid row format — an
                    // n-bit bitmap prefixes the rows; all-false / all-true
                    // masks keep the bitmapless hashless / hashed layouts
                    // (the stamp family and the layout always agree by
                    // construction: hybrid stamps are minted iff mixed).
                    let any = mask.iter().any(|&m| m);
                    let all = mask.iter().all(|&m| m);
                    if any && !all {
                        let bm_len = mask.len().div_ceil(8);
                        let mut bm = vec![0u8; bm_len];
                        for (i, &m) in mask.iter().enumerate() {
                            if m {
                                bm[i / 8] |= 1 << (i % 8);
                            }
                        }
                        tab.extend_from_slice(&bm);
                    }
                    let mut prev_id: i64 = 0;
                    for (i, (h, id, _loc, _raw)) in group.iter().enumerate() {
                        put_u64(&mut tab, zigzag(*id as i64 - prev_id));
                        prev_id = *id as i64;
                        put_u64(&mut tab, lens[i] as u64);
                        if mask[i] {
                            tab.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                            tab.extend_from_slice(&(*h as u64).to_le_bytes());
                        }
                    }
                    let tl = tab.len();
                    let mut st = tab;
                    for r in raws {
                        st.extend_from_slice(r);
                    }
                    (st, tl)
                };
                let canon_lens: Vec<usize> = group.iter().map(|c| c.3.len()).collect();
                let canon_raws: Vec<&[u8]> = group.iter().map(|c| c.3.as_slice()).collect();
                let _tbc = std::time::Instant::now();
                let canon_mask: Vec<bool> = vec![!nh; n];
                let (canon_stream, canon_tab_len) = build(&canon_lens, &canon_raws, &canon_mask);
                PK_B_TAB_NS.fetch_add(_tbc.elapsed().as_nanos() as u64, Ordering::Relaxed);
                // GLOB variant (jj_exp5: x2.16 on vanilla-terrain dense
                // content): the same members with dense CSEC sections
                // converted to the 0xCB global-id form. The slab stores
                // whichever variant compresses smaller at the cold tier —
                // the window-level comparison is the honest gate (raw sizes
                // mislead: the gid stream is wider but matches
                // cross-section). Non-converting members keep their
                // canonical bytes; every member is self-describing by magic.
                // v0.9.33: converted bytes come from the parallel stage 3;
                // the registry sweep already happened in stage 2.
                let mut glob: Option<(GVar, u8)> = None;
                let mut glob_t: Option<GVar> = None;
                let mut glob_stable = true;
                let mut glob_hashless = false;
                // v0.9.113: the per-member hash-presence mask — true = the
                // row carries the 16 B write-time hash. A converted member
                // keeps its hash exactly when the recompute derivation
                // drifts (stable == false); a non-converting member stores
                // its canon bytes verbatim (identity = hash_of(bytes),
                // always derivable -> hashless row). Mixed masks mint the
                // hybrid stamps; all-false keeps 0xF7; all-true keeps the
                // hashed triple.
                let mut glob_hash_mask: Vec<bool> = Vec::new();
                let _tg = std::time::Instant::now();
                {
                    let base = offs[gi];
                    let mut glens = Vec::with_capacity(n);
                    let mut graws: Vec<Vec<u8>> = Vec::with_capacity(n);
                    let mut conv: Vec<bool> = Vec::with_capacity(n);
                    let mut any = false;
                    for (mi, (_h, _id, _loc, raw)) in group.iter().enumerate() {
                        match globs[base + mi].take() {
                            Some(g) => {
                                any = true;
                                glob_stable &= stables[base + mi];
                                glens.push(g.len());
                                graws.push(g);
                                conv.push(true);
                            }
                            None => {
                                glens.push(raw.len());
                                graws.push(raw.clone());
                                conv.push(false);
                            }
                        }
                    }
                    if any {
                        let graws_ref: Vec<&[u8]> = graws.iter().map(|v| v.as_slice()).collect();
                        let _tbg = std::time::Instant::now();
                        // v0.9.97: hashless rows ONLY when the whole group
                        // passed the recompute gate AND the hashless wire is
                        // enabled — the same predicate picks the stamp, so a
                        // stream can never ride the wrong family (the 0xF7
                        // scan rebuilds every identity from the stored
                        // bytes; the hashed stamp must find its hash column)
                        // v0.9.113: the gate relaxes to PER MEMBER — the
                        // mask carries the write-time hash only for the
                        // divergent members; CSAVES_SLAB_HASHES=0 keeps the
                        // hashed wire everywhere.
                        glob_hash_mask = (0..n)
                            .map(|mi| (conv[mi] && !stables[base + mi]) || !slab_hashless())
                            .collect();
                        glob_hashless = glob_hash_mask.iter().all(|&m| !m) && slab_hashless();
                        let (gs, gtab_len) = build(&glens, &graws_ref, &glob_hash_mask);
                        PK_B_TAB_NS.fetch_add(_tbg.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        let reg_w = if graws.iter().any(|g| chunknbt::glob_member_wide(g)) {
                            2u8
                        } else {
                            1u8
                        };
                        // v0.9.98 T twin: same table, same lens; payloads
                        // from the transposed finish. Members whose base
                        // form was RLE/wide produce IDENTICAL T bytes (the
                        // t flag only flips the plain-u8 winner), so when
                        // every member stayed non-raw the streams are equal
                        // and the twin is dropped before compression.
                        let mut glob_t_var: Option<GVar> = None;
                        {
                            let mut tlens = Vec::with_capacity(n);
                            let mut traws: Vec<Vec<u8>> = Vec::with_capacity(n);
                            let mut differs = false;
                            for (mi, (_h, _id, _loc, raw)) in group.iter().enumerate() {
                                match &globs_t[base + mi] {
                                    Some(g) => {
                                        tlens.push(g.len());
                                        traws.push(g.clone());
                                        if globs[base + mi].as_deref() != Some(g.as_slice()) {
                                            differs = true;
                                        }
                                    }
                                    None => {
                                        tlens.push(raw.len());
                                        traws.push(raw.clone());
                                    }
                                }
                            }
                            if differs {
                                let traws_ref: Vec<&[u8]> =
                                    traws.iter().map(|v| v.as_slice()).collect();
                                let (gts, gttab) = build(&tlens, &traws_ref, &glob_hash_mask);
                                glob_t_var = Some(GVar {
                                    stream: gts,
                                    tab_len: gttab,
                                    lens: tlens,
                                });
                            }
                        }
                        glob = Some((GVar { stream: gs, tab_len: gtab_len, lens: glens }, reg_w));
                        glob_t = glob_t_var;
                    }
                }
                PK_B_GLOB_NS.fetch_add(_tg.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let glob_hybrid = if glob.is_some() {
                    let any = glob_hash_mask.iter().any(|&m| m);
                    let all = glob_hash_mask.iter().all(|&m| m);
                    any && !all
                } else {
                    false
                };
                GBuild {
                    group,
                    canon: GVar { stream: canon_stream, tab_len: canon_tab_len, lens: canon_lens },
                    glob,
                    glob_t,
                    glob_hashless,
                    glob_hybrid,
                    glob_hash_mask,
                }
            })
            .collect();
        PK_BUILD_NS.fetch_add(_tb.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // ---- Phase B (parallel): one zstd cold-tier compression per variant
        // stream, work-stealing across all cores, LONGEST-FIRST: the pack
        // wall is the longest single-stream compression, so the poles must
        // start while every core is still free (with short tasks first the
        // tail degenerates into one long stream running alone). Streams
        // >= cfg.pack_mt_min bytes additionally split INSIDE one zstd frame
        // (nbWorkers = cfg.pack_mt_workers, or auto = cores split evenly
        // across the batch's big streams, < 2 = stay on the ST bulk path):
        // per-stream parallelism cannot touch a single 12 MB GLOB variant
        // that spends 4-5 s at z19 — intra-frame workers divide exactly
        // that pole. The worker budget never exceeds the core count (no
        // oversubscription with the ST streams still running in the pool).
        // MT frame bytes differ from the ST encoder (job boundaries) but
        // are deterministic per (input, level, worker count) and decode
        // with the stock single-threaded decoder; dedup hashes are
        // content-based and every semantic gate is unaffected. zstd is
        // deterministic per (input, level) on the ST path, so pooled
        // outputs there still match the serial pack byte-for-byte.
        let flat: Vec<&[u8]> = builds
            .iter()
            .flat_map(|b| {
                let mut v = vec![b.canon.stream.as_slice()];
                if let Some((g, _)) = &b.glob {
                    v.push(g.stream.as_slice());
                }
                if let Some(gt) = &b.glob_t {
                    v.push(gt.stream.as_slice());
                }
                v
            })
            .collect();
        // v0.9.121: the FORFEITED canon encode. The window gate compared
        // canon-comp vs glob-comp, but the census counters (worktree, both
        // corpora: Tectonic 96 and JJ bench_size) recorded ZERO canon wins
        // across every group: the glob variant's payload is the same voxel
        // data through the registry's frequency-canonical gids — narrow
        // 1/2/4-bit streams, RLE forms and shared-state encoding all shrink
        // the raw side — and the compressed side followed every time. A canon
        // stream whose glob twin carries a 2x RAW advantage is now never
        // compressed (the pole that used to pin the pack wall: Tectonic's
        // 20.7 MB canon stream rode the MT encoder ONLY to lose the gate);
        // the glob variant takes the slot directly. Groups without a glob
        // variant keep the canon encode (the fallback path is unchanged),
        // and CSAVES_FORCE_GLOB=1 makes the forfeit a no-op (glob wins
        // either way). The 2x margin is deliberately generous: it prices the
        // worst measured case (canon never won even ONCE at any raw ratio)
        // with a 2x safety net on top.
        let mut flat_kind: Vec<u8> = Vec::with_capacity(flat.len());
        let mut flat_build: Vec<usize> = Vec::with_capacity(flat.len());
        let skip_canon: Vec<bool> = builds
            .iter()
            .map(|b| {
                b.glob
                    .as_ref()
                    .map(|(g, _)| g.stream.len() * 3 < b.canon.stream.len() * 2)
                    .unwrap_or(false)
            })
            .collect();
        // v0.9.121: the FORFEITED base glob — the same argument one level
        // deeper. The narrow arm (v0.9.118) rides the TRANSPOSED variant
        // ONLY ("the base stream keeps the u8 raws, so the window gate
        // always sees a never-worse fallback"), which makes the base u8
        // stream (4096 B/member) a guaranteed loser wherever the narrow
        // variant exists: Tectonic 192x192 base 20.7 MB vs narrow 10.4 MB
        // raw — the 20.7 MB stream rode the MT encoder ONLY to lose the
        // gate to its own narrow twin. Forfeit it when the narrow twin
        // carries a 1.5x raw advantage (census: the narrow twin won EVERY
        // base-vs-T comparison on both corpora; JJ never builds glob_t —
        // its RLE-heavy groups fail the narrow pre-gate — so this is a
        // pure Tectonic-shaped-world win).
        let skip_base: Vec<bool> = builds
            .iter()
            .map(|b| {
                b.glob_t
                    .as_ref()
                    .map(|gt| gt.stream.len() * 3 < b.glob.as_ref().map(|(g, _)| g.stream.len()).unwrap_or(usize::MAX) * 2)
                    .unwrap_or(false)
            })
            .collect();
        {
            let mut bi = 0usize;
            for b in &builds {
                flat_kind.push(0);
                flat_build.push(bi);
                if b.glob.is_some() {
                    flat_kind.push(1);
                    flat_build.push(bi);
                }
                if b.glob_t.is_some() {
                    flat_kind.push(2);
                    flat_build.push(bi);
                }
                bi += 1;
            }
        }
        // v0.9.91: per-stream (raw, mt) stamp pairs — canon streams mint the
        // hashless family when the gate is on, glob streams always the hashed
        // family (the stamp and the row format must travel together). The
        // zstd cold codec (CSAVES_COLD_CODEC=zstd) has no LZMA stamps: its
        // hashless family is 0xF8 on both raw and MT forms (the row format is
        // what the stamp routes; zstd decode is dict-less either way).
        let lz = cold_codec_lzma2();
        // v0.9.95: per-stream stamp TRIPLES (raw, mt, zstd) — the zstd cold
        // codec (CSAVES_COLD_CODEC=zstd) must never mint an LZMA stamp (and
        // vice versa): a stream's codec byte names BOTH the codec AND the row
        // family, so a zstd-compressed glob stream stamped 0xFC would land in
        // the LZMA decoder and corrupt. The pure-zstd branches stamp with the
        // third element; the LZMA-fallback arms already map NH→0xF8/GNH→0xF5.
        let canon_triple: (u8, u8, u8) = if lz {
            if slab_hashless() {
                (SLAB_CODEC_LZMA2_NH, SLAB_CODEC_LZMA2_MT_NH, SLAB_CODEC_ZSTD_NH)
            } else {
                (SLAB_CODEC_LZMA2_TUNE, SLAB_CODEC_LZMA2_MT, 0)
            }
        } else if slab_hashless() {
            (SLAB_CODEC_ZSTD_NH, SLAB_CODEC_ZSTD_NH, SLAB_CODEC_ZSTD_NH)
        } else {
            (0u8, 0u8, 0u8)
        };
        let glob_triple: (u8, u8, u8) = {
            // v0.9.95 RETIRED unconditional hashless-GLOB minting: the glob
            // form is semantic-lossless but NOT byte-lossless for members
            // whose palette order differs from the voxel first-reference
            // order (measured: canonical 3056 B vs reconstruction 2444 B —
            // glob_reconstruction_not_byte_exact pins the class). A drifted
            // identity would silently miss dedup hits and strand recipe
            // references after reopen.
            // v0.9.97 the family returns GATED: a group whose every converted
            // member passed the pack-side recompute check (the EXACT scan
            // derivation: reconstruct -> canonical re-encode -> byte compare)
            // stamps (0xF7, 0xF6, 0xF5) and drops the hash column; every
            // other group keeps THIS hashed triple on every cold codec. The
            // 0xF7/0xF6/0xF5 decode branches never left — they serve the
            // 0.9.93-window containers and are the mint targets again.
            if lz {
                (SLAB_CODEC_LZMA2_TUNE, SLAB_CODEC_LZMA2_MT, 0)
            } else {
                (0u8, 0u8, 0u8)
            }
        };
        let stamp_pairs: Vec<(u8, u8, u8)> = builds
            .iter()
            .flat_map(|b| {
                let mut v = vec![canon_triple];
                if b.glob.is_some() {
                    v.push(if b.glob_hashless {
                        // v0.9.97 gated hashless-GLOB: every member of this
                        // group reproduces its write-time identity through
                        // the scan's recompute, so the 16 B hash column is
                        // dead weight — drop it (the 0.9.93 win, minus its
                        // correctness hole)
                        (SLAB_CODEC_LZMA2_GNH, SLAB_CODEC_LZMA2_GMT_NH, SLAB_CODEC_ZSTD_GNH)
                    } else if b.glob_hybrid {
                        // v0.9.113 per-member hybrid: the bitmap marks the
                        // divergent rows (they keep the hash column), the
                        // rest recompute at scan
                        (SLAB_CODEC_LZMA2_HYB, SLAB_CODEC_LZMA2_MT_HYB, SLAB_CODEC_ZSTD_HYB)
                    } else {
                        glob_triple
                    });
                }
                // v0.9.98: the T twin rides the SAME glob triple — its row
                // format and codec family must match the base variant (only
                // the payload order differs)
                if b.glob_t.is_some() {
                    v.push(if b.glob_hashless {
                        (SLAB_CODEC_LZMA2_GNH, SLAB_CODEC_LZMA2_GMT_NH, SLAB_CODEC_ZSTD_GNH)
                    } else if b.glob_hybrid {
                        (SLAB_CODEC_LZMA2_HYB, SLAB_CODEC_LZMA2_MT_HYB, SLAB_CODEC_ZSTD_HYB)
                    } else {
                        glob_triple
                    });
                }
                v
            })
            .collect();
        let outs: std::sync::Mutex<Vec<Option<(u8, Vec<u8>)>>> =
            std::sync::Mutex::new((0..flat.len()).map(|_| None).collect());
        let level = self.cfg.cold_level;
        let mt_min = self.cfg.pack_mt_min;
        let big_cnt = if mt_min > 0 {
            flat.iter().filter(|s| s.len() >= mt_min).count()
        } else {
            0
        };
        let mut order: Vec<usize> = (0..flat.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(flat[i].len()));
        // AUTO policy: concentrate the cores on the poles — but ONLY on
        // 4+ core hosts. CI verdict (0.9.26): the 2-core runner is
        // WORK-BOUND (wall ≈ work/cores; comp 6.63 s = 13 core-s of z19
        // over 2 cores), so intra-frame MT cannot shorten the makespan —
        // it only adds job overhead + scheduling contention (7.45 ->
        // 7.87 s, mtjobs:6 crammed into one wall). On 4+ cores the wall
        // math flips: work/4 ≈ 3.3-3.7 s < the 4.86 s single-stream pole
        // → the pole binds and intra-frame MT is exactly the right
        // division. Splitting evenly across every big stream (cores/big)
        // under-workers each pole and dies when big_cnt > cores; instead
        // the k = cores/2 LONGEST streams go intra-frame MT with cores/k
        // workers each and the rest of the bigs stay ST in the pool — the
        // total worker budget stays == cores. Explicit pack_mt_workers
        // overrides everything (all bigs get that worker count — an ops
        // lever, may oversubscribe on any host).
        let k = if self.cfg.pack_mt_workers > 0 {
            big_cnt
        } else if lz {
            // v0.9.85: the 4-core gate above was tuned for zstd, where the
            // 2-core runner is work-bound and intra-frame MT only adds
            // overhead. LZMA2 single-stream speed is ~1-2 MB/s — ONE big
            // stream pins the whole pack wall to itself even on 2 cores,
            // so the rank-select fires from 2 cores up (the pool workers
            // stay: k streams x per_big threads may oversubscribe, LZMA2
            // blocked pipelines overlap fine).
            (big_cnt.min(cores.max(2) / 2)).max(1)
        } else if cores >= 4 {
            (big_cnt.min(cores / 2)).max(1)
        } else {
            0
        };
        let per_big: u32 = if mt_min > 0 && big_cnt > 0 && k > 0 {
            if self.cfg.pack_mt_workers > 0 {
                (self.cfg.pack_mt_workers as u32).min(16)
            } else if lz {
                // one thread per core across the k selected streams; at
                // least 2 so the MT encoder is actually engaged
                ((cores.max(2) / k) as u32).clamp(2, 16)
            } else {
                ((cores / k) as u32).min(16)
            }
        } else {
            0
        };
        // rank-select the k longest big streams for MT (deterministic:
        // stream lens are content-determined, ties break by group order)
        let mut mt_sel = vec![false; flat.len()];
        if per_big > 1 {
            let mut r = 0usize;
            for &i in &order {
                if r >= k || flat[i].len() < mt_min {
                    break;
                }
                mt_sel[i] = true;
                r += 1;
            }
        }
        let _tc = std::time::Instant::now();
        let compress_one = |i: usize| -> (u8, Vec<u8>) {
            // v0.9.121: the forfeited canon slot returns an empty payload —
            // Phase C routes forfeited groups straight to the glob variant
            // (the counters say it never lost), so the MT pole that used to
            // burn the pack wall on a stream that always lost is GONE.
            if flat_kind[i] == 0 && skip_canon[flat_build[i]] {
                return (0u8, Vec::new());
            }
            if flat_kind[i] == 1 && skip_base[flat_build[i]] {
                return (0u8, Vec::new());
            }
            let stream = flat[i];
            let (st_raw, st_mt, st_zstd) = stamp_pairs[i];
            if lz {
                // v0.9.41: LZMA2 cold slab streams. v0.9.85: big streams go
                // through the blocked .xz MT encoder with the same rank-
                // select policy the zstd path uses — LZMA2 single-stream
                // speed is ~1-2 MB/s, and one 10 MiB stream used to pin a
                // whole pack step's wall to itself. Any error falls back to
                // the zstd path WITH the matching codec stamp (a stream is
                // never mislabeled — including the row-format family: a
                // hashless stream falls back to 0xF8, a hashed one to 0).
                if mt_sel[i] && per_big > 1 {
                    match lzma2_compress_maybe_mt_as(stream, per_big, st_raw, st_mt) {
                        Some((stamp, c)) => {
                            if stamp == SLAB_CODEC_LZMA2_MT
                                || stamp == SLAB_CODEC_LZMA2_MT_NH
                                || stamp == SLAB_CODEC_LZMA2_GMT_NH
                                || stamp == SLAB_CODEC_LZMA2_MT_HYB
                            {
                                PK_MT_JOBS.fetch_add(1, Ordering::Relaxed);
                                PK_MT_BYTES.fetch_add(stream.len() as u64, Ordering::Relaxed);
                            }
                            (stamp, c)
                        }
                        None => (
                            match st_raw {
                                SLAB_CODEC_LZMA2_NH => SLAB_CODEC_ZSTD_NH,
                                SLAB_CODEC_LZMA2_GNH => SLAB_CODEC_ZSTD_GNH,
                                SLAB_CODEC_LZMA2_HYB => SLAB_CODEC_ZSTD_HYB,
                                _ => 0,
                            },
                            bulk_compress(stream, level).1,
                        ),
                    }
                } else {
                    match lzma2_compress_as(stream, st_raw) {
                        Some((stamp, c)) => (stamp, c),
                        None => (
                            match st_raw {
                                SLAB_CODEC_LZMA2_NH => SLAB_CODEC_ZSTD_NH,
                                SLAB_CODEC_LZMA2_GNH => SLAB_CODEC_ZSTD_GNH,
                                SLAB_CODEC_LZMA2_HYB => SLAB_CODEC_ZSTD_HYB,
                                _ => 0,
                            },
                            bulk_compress(stream, level).1,
                        ),
                    }
                }
            } else if mt_sel[i] {
                PK_MT_JOBS.fetch_add(1, Ordering::Relaxed);
                PK_MT_BYTES.fetch_add(stream.len() as u64, Ordering::Relaxed);
                let t = std::time::Instant::now();
                let r = mt_compress(stream, level, per_big)
                    .unwrap_or_else(|| bulk_compress(stream, level).1);
                PK_MT_NS.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                (st_zstd, r)
            } else {
                let r = bulk_compress(stream, level).1;
                (st_zstd, r)
            }
        };
        if flat.len() > 1 {
            let next = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|sc| {
                let par = cores.min(flat.len());
                for _ in 0..par {
                    sc.spawn(|| loop {
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= order.len() {
                            break;
                        }
                        let i = order[j];
                        let r = compress_one(i);
                        outs.lock().unwrap()[i] = Some(r);
                    });
                }
            });
        } else {
            for i in 0..flat.len() {
                let r = compress_one(i);
                outs.lock().unwrap()[i] = Some(r);
            }
        }
        PK_COMP_NS.fetch_add(_tc.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let mut outs = outs.into_inner().unwrap();
        // ---- Phase C (serial, group order): variant pick + append + blob
        // map updates, exactly the serial flow's decisions and byte layout.
        let mut task_at = 0usize;
        let mut build_at = 0usize;
        for GBuild { group, canon, glob, mut glob_t, .. } in builds {
            let forfeited = skip_canon[build_at];
            let base_forfeited = skip_base[build_at];
            build_at += 1;
            let (cc_did, cc) = outs[task_at].take().expect("canon comp missing");
            task_at += 1;
            let cg = glob.as_ref().map(|_| {
                let (d, c) = outs[task_at].take().expect("glob comp missing");
                task_at += 1;
                (d, c)
            });
            // v0.9.98: the T twin's compression — same triple, same table;
            // only the payload ORDER differs. Whichever glob stream
            // compressed smaller rides the window gate below. Owner-only
            // fold: the losing variant is dropped, never cloned.
            let cg_t = glob_t.as_ref().map(|_| {
                let (d, c) = outs[task_at].take().expect("glob_t comp missing");
                task_at += 1;
                (d, c)
            });
            let use_t = base_forfeited
                || match (&cg, &cg_t) {
                    (Some((_, gc)), Some((_, tc))) => tc.len() < gc.len(),
                    _ => false,
                };
            let mut glob = glob;
            let mut cg = cg;
            if use_t {
                glob = glob_t.take().map(|gt| (gt, glob.as_ref().map(|(_, w)| *w).unwrap_or(1)));
                cg = cg_t;
            }
            let n = group.len();
            let (dict_id, comp, kind_byte, stream, tab_len, lens, gwide): (
                u8,
                Vec<u8>,
                u8,
                Vec<u8>,
                usize,
                Vec<usize>,
                u8,
            ) = if let Some((gv, gwid)) = glob {
                let (cg_did, cg) = cg.expect("glob comp present");
                // CSAVES_FORCE_GLOB=1: debug knob — take the glob variant
                // unconditionally so the read/scan paths are testable
                // regardless of the size heuristic. v0.9.33: once-resolved
                // (was a getenv per GROUP on the pack path). v0.9.35: tests
                // flip the override below, not the env (setenv races the
                // OnceLock and other tests' getenv — UB).
                static FORCE_GLOB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let force = if cfg!(test) && FORCE_GLOB_TEST.0.load(Ordering::Relaxed) {
                    FORCE_GLOB_TEST.1.load(Ordering::Relaxed) != 0
                } else {
                    *FORCE_GLOB.get_or_init(|| {
                        std::env::var("CSAVES_FORCE_GLOB").as_deref() == Ok("1")
                    })
                };
                if force || forfeited || cg.len() < cc.len() {
                    // the registry MUST be on disk before the slab that
                    // references its gids (crash = silent misresolution)
                    if self.reg_dirty.swap(false, Ordering::Relaxed) {
                        match self.persist_glob_reg() {
                            Ok(()) => {
                                ST_GLOB_SLABS.fetch_add(1, Ordering::Relaxed);
                                (cg_did, cg, 8u8 | 0x80, gv.stream, gv.tab_len, gv.lens, gwid)
                            }
                            Err(e) => {
                                eprintln!(
                                    "[c-saves] states persist failed ({e}) — keeping the canonical slab"
                                );
                                (cc_did, cc, 8u8, canon.stream, canon.tab_len, canon.lens, 1u8)
                            }
                        }
                    } else {
                        ST_GLOB_SLABS.fetch_add(1, Ordering::Relaxed);
                        (cg_did, cg, 8u8 | 0x80, gv.stream, gv.tab_len, gv.lens, gwid)
                    }
                } else {
                    (cc_did, cc, 8u8, canon.stream, canon.tab_len, canon.lens, 1u8)
                }
            } else {
                (cc_did, cc, 8u8, canon.stream, canon.tab_len, canon.lens, 1u8)
            };
            let raw_total = stream.len() as u32;
            // reg_w: the widest gid stream among this slab's GLOB members
            // (informational on read — members are self-describing by magic);
            // computed at conversion time in Phase A, stamped only when the
            // GLOB variant wins.
            let reg_w = gwide;
            let _ta = std::time::Instant::now();
            let mut body = Vec::with_capacity(13 + comp.len());
            body.push(kind_byte);
            body.push(dict_id);
            body.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            body.extend_from_slice(&raw_total.to_le_bytes());
            body.extend_from_slice(&(n as u16).to_le_bytes());
            if kind_byte & 0x80 != 0 {
                body.push(reg_w); // 1 = u8 gid streams, 2 = u16 present
            }
            body.extend_from_slice(&comp);
            let blen = body.len() as u64;
            let Ok((seg, off, _)) = self.append(&body) else { continue };
            let share = ((8 + blen) as u64 / n as u64).min(u32::MAX as u64) as u32;
            let last_share = (8 + blen) as u64 - share as u64 * (n as u64 - 1) as u64;
            let mut blobs = self.blobs.write();
            let cnt = group.len();
            for (i, (h, _id, old_loc, _raw)) in group.iter().enumerate() {
                if let Some(l) = blobs.get_mut(h) {
                    if let Some(oldseg) = self.segs.read().get(&worst_id) {
                        oldseg.live.fetch_sub(old_loc.body_len(), Ordering::Relaxed);
                    }
                    l.seg = seg;
                    l.off = off;
                    l.dict_id = dict_id;
                    l.slab = true;
                    // pack-produced slabs are the cold tier: excluded from
                    // re-pack (the 0x40 bit makes hot batch frames distinct)
                    l.cold = true;
                    l.share = if i + 1 == cnt { last_share.min(u32::MAX as u64) as u32 } else { share };
                    l.slab_off = 0; // patched below by cursor
                    l.slab_raw = raw_total;
                    l.slab_comp = comp.len() as u32;
                    // the member's length in THIS slab's form: the GLOB
                    // variant changes member lengths (gid streams vs packed
                    // canonical), so raw_len MUST follow — reads slice the
                    // member out of the slab with it
                    l.raw_len = lens[i] as u32;
                    l.comp_len = lens[i] as u32;
                }
            }
            // patch slab_off per member in order (raws start after entry table)
            let mut cursor = tab_len as u32;
            for (i, (h, _id, _old_loc, _raw)) in group.iter().enumerate() {
                if let Some(l) = blobs.get_mut(h) {
                    l.slab_off = cursor;
                }
                cursor += lens[i] as u32;
            }
            drop(blobs);
            PK_APPEND_NS.fetch_add(_ta.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    /// Re-append kind-6 key records of a dying segment so the interned key
    /// table survives compaction (indices of existing keys are stable; only
    /// names missing from the table are re-recorded).
    fn preserve_keys(&self, seg_id: u32) {
        let total = match self.segs.read().get(&seg_id) {
            Some(s) => s.total.load(Ordering::Relaxed),
            None => return,
        };
        let mut off = 0u64;
        while off + 8 <= total {
            let body = {
                let segs = self.segs.read();
                let Some(seg) = segs.get(&seg_id) else { return };
                let Some(hdr) = seg.read_at(off, 8, true) else { return };
                let blen = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
                if blen == 0 || off + 8 + blen > total {
                    return;
                }
                match seg.read_at(off + 8, blen as usize, true) {
                    Some(b) => b,
                    None => return,
                }
            };
            if body.first() == Some(&6) && body.len() >= 3 {
                let l = u16::from_le_bytes(body[1..3].try_into().unwrap()) as usize;
                if body.len() >= 3 + l {
                    let name = String::from_utf8_lossy(&body[3..3 + l]).to_string();
                    let mut refs = self.key_refcnt.write();
                    let e = refs.entry(name.clone()).or_default();
                    if *e <= 1 {
                        // last on-disk record dies with this segment -> re-record
                        *e = 1;
                        drop(refs);
                        let mut rec = Vec::with_capacity(3 + name.len());
                        rec.push(6u8);
                        rec.extend_from_slice(&(name.len() as u16).to_le_bytes());
                        rec.extend_from_slice(name.as_bytes());
                        if self.append(&rec).is_ok() {
                            let mut t = self.keys_tab.write();
                            if !t.iter().any(|k| *k == name) {
                                t.push(name);
                            }
                        }
                    } else {
                        *e -= 1;
                    }
                }
            }
            off += 8 + body.len() as u64;
        }
    }

    /// Rewrite mode-5 (field split) recipes when it shrinks them:
    ///   * inline parts whose exact bytes repeat across live recipes become
    ///     dedup blobs (empty Entities lists, constant scalars, ...);
    ///   * single-ref small blobs become inline raw bytes.
    /// Runs as the fallback work item of compact_step (no dead space needed).
    /// Returns true when any recipe was rewritten.
    fn optimize_fields_step(&self) -> bool {
        let live: Vec<(u64, u32, u64, u32)> = {
            let chunks = self.chunks.read();
            chunks.iter().map(|(k, (s, o, l))| (*k, *s, *o, *l)).collect()
        };
        if live.is_empty() {
            return false;
        }
        let mut counts: HashMap<Hash, u32> = HashMap::new();
        let mut has_demote = false;
        let mut parsed: Vec<(u64, u32, u64, u32, Recipe)> = Vec::new();
        {
            let blobs = self.blobs.read();
            for (key, seg, off, len) in &live {
                let Some(rec) = self.recipe_at(*key, *seg, *off, *len) else { continue };
                if rec.whole.is_some() || !rec.sections.is_empty() || rec.fields.is_empty() {
                    continue;
                }
                for (_, f) in &rec.fields {
                    match f {
                        FieldVal::Inline { raw } => {
                            *counts.entry(chunknbt::hash_of(raw)).or_default() += 1;
                        }
                        FieldVal::Hash(h) => {
                            if let Some(loc) = blobs.get(h) {
                                if loc.refs <= 1 && loc.raw_len <= 64 {
                                    has_demote = true;
                                }
                            }
                        }
                    }
                }
                parsed.push((*key, *seg, *off, *len, rec));
            }
        }
        let promote: std::collections::HashSet<Hash> = counts
            .iter()
            .filter(|(_, c)| **c >= 2)
            .map(|(h, _)| *h)
            .collect();
        if promote.is_empty() && !has_demote {
            return false;
        }
        let mut rewritten = 0usize;
        for (key, seg, off, len, rec) in parsed {
            // skip recipes superseded since capture (concurrent rewrite)
            if *self.chunks.read().get(&key).unwrap_or(&(0, 0, 0)) != (seg, off, len) {
                continue;
            }
            let mut changed = false;
            let mut new_fields = Vec::with_capacity(rec.fields.len());
            for (kid, f) in &rec.fields {
                match f {
                    FieldVal::Inline { raw } => {
                        let h = chunknbt::hash_of(raw);
                        if promote.contains(&h) {
                            let Some(v) = chunknbt::read_unnamed(raw) else {
                                new_fields.push((*kid, f.clone()));
                                continue;
                            };
                            let sh = chunknbt::structural_hash(&v);
                            let wrapped = chunknbt::wrap(&v);
                            match self.ensure_blob(sh, &wrapped, false) {
                                Ok(_) => {
                                    new_fields.push((*kid, FieldVal::Hash(sh)));
                                    changed = true;
                                }
                                Err(_) => new_fields.push((*kid, f.clone())),
                            }
                        } else {
                            new_fields.push((*kid, f.clone()));
                        }
                    }
                    FieldVal::Hash(h) => {
                        let loc = self.blobs.read().get(h).copied();
                        let mut demoted = false;
                        if let Some(loc) = loc {
                            if loc.refs <= 1 && loc.raw_len <= 64 {
                                if let Some(data) = self.read_blob(loc, self.writer_seg_id(), *h) {
                                    if let Some(v) = chunknbt::unwrap_wrapped(&data) {
                                        let mut raw2 = Vec::with_capacity(48);
                                        if chunknbt::write_unnamed(&v, &mut raw2).is_some()
                                            && raw2.len() <= 255
                                        {
                                            new_fields.push((*kid, FieldVal::Inline { raw: raw2 }));
                                            changed = true;
                                            demoted = true;
                                        }
                                    }
                                }
                            }
                        }
                        if !demoted {
                            new_fields.push((*kid, f.clone()));
                        }
                    }
                }
            }
            if !changed {
                continue;
            }
            if *self.chunks.read().get(&key).unwrap_or(&(0, 0, 0)) != (seg, off, len) {
                continue;
            }
            let new_rec = Recipe {
                whole: None,
                sections: Vec::new(),
                tail: Tail::None,
                fields: new_fields,
                pos_from_key: rec.pos_from_key,
                starts_from_key: rec.starts_from_key,
                pristine: None,
                pristine_canon: None,
            };
            let id_of = |h: Hash| -> Option<u32> {
                let blobs = self.blobs.read();
                blobs.get(&h).and_then(|l| if l.id == NO_ID { None } else { Some(l.id) })
            };
            let Some(enc) = new_rec.encode_fields(id_of) else { continue };
            // route through the recipe batch (same accounting as compaction
            // moves); the chunks map flips at flush
            {
                let mut bare = Vec::with_capacity(1 + enc.len());
                bare.push(0xFFu8);
                bare.extend_from_slice(&enc);
                self.recipe_batch.lock().push(key, bare);
            }
            self.bump_recipe_refs(&new_rec);
            // v0.9.132: resolve the OLD pointer through recipe_at — the
            // captured len can be the BATCHED sentinel (u32::MAX), which
            // load_recipe would pass to seg_read_body as a byte length. The
            // pre-0.9.132 code survived it by accident: the sealed mmap's
            // out-of-range `?` exit returned None before any allocation;
            // the bounded-fd fall-through to pread exposed the bug as a
            // 4 GiB allocation (bench_size/compact_step OOM).
            if let Some(old_rec) = self.recipe_at(key, seg, off, len) {
                self.drop_recipe_refs(&old_rec);
            }
            if let Some(s) = self.segs.read().get(&seg) {
                s.live.fetch_sub(8 + len as u64, Ordering::Relaxed);
            }
            rewritten += 1;
            let total = self.recipe_batch.lock().bytes;
            if total >= 192 * 1024 {
                self.flush_recipe_batch();
            }
        }
        self.flush_recipe_batch();
        rewritten > 0
    }

    /// Compact at most one segment: move live data (recompressing blobs at
    /// the cold tier), then drop the segment. Returns true if work was done.
    pub fn compact_step(&self) -> bool {
        self.compact_step_inner()
    }

    /// The maintenance thread's entry. v0.9.66: never compress while the
    /// live path is actively fetching — a pack step is 50-300 ms of CPU on
    /// a small host and the fetch latency meters pay for it in outliers
    /// (CI live fp99). A 500 ms traffic window defers the step during
    /// bursts; the 15 s starvation cap forces one through when the server
    /// never goes quiet. Direct compact_step() callers (benches, tools,
    /// tests) are untouched.
    pub fn compact_step_maintenance(&self) -> bool {
        let now = now_ms();
        let last_read = self.last_read_ms.load(Ordering::Relaxed);
        let last_pack = self.last_pack_ms.load(Ordering::Relaxed);
        if last_read != 0
            && now.saturating_sub(last_read) < 500
            && now.saturating_sub(last_pack) < 15_000
        {
            return false;
        }
        self.last_pack_ms.store(now, Ordering::Relaxed);
        self.compact_step_inner()
    }

    /// v0.9.111: the PHYSICALLY-live bytes of a segment — records that at
    /// least one live pointer still references, at their physical sizes
    /// (framing + header + compressed body). The dead ratio must be
    /// physical: the old formula (1 - live/(total+virt_extra)) compared
    /// the VIRTUALIZED live counter — batch commits credit the segment
    /// with Σ(8+recipe) of virtual bytes (v0.9.103) — so a segment holding
    /// live batch records plus superseded blobs computed a tiny dead
    /// ratio while being mostly dead on disk. Measured on the 192x192
    /// full-dimension nether import: seg-00001 carried live=858,859 vs
    /// total=316,072, the formula read 0.229 < the 0.25 gate, and the GC
    /// stalled every step — the drained container shipped 255,717 B of
    /// physically-dead hot blobs (81% of the segment): 9.3 B/chunk
    /// instead of the honest 1.9. The walk below is exact for blobs
    /// (hash-located in the blobs map), slabs (shared records deduped by
    /// (seg,off)) and batch/bare recipes (distinct records from the
    /// chunks map), and conservative (live) for key-intern (kind-6) and
    /// unknown records — correctness over reclaim, the poison-guard rule.
    /// phys_live <= total by construction, so the v0.9.103 negative-ratio
    /// stall (virtual live > total) is structurally impossible and the
    /// denominator trick is gone.
    fn seg_phys_live(&self, seg_id: u32) -> u64 {
        let mut blob_recs: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        let mut slab_recs: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        {
            let blobs = self.blobs.read();
            for l in blobs.values() {
                if l.seg != seg_id {
                    continue;
                }
                if l.slab {
                    slab_recs.insert((l.seg, l.off));
                } else {
                    blob_recs.insert((l.seg, l.off));
                }
            }
        }
        let mut batch_recs: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        let mut bare_recs: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        {
            let chunks = self.chunks.read();
            for (s, o, l) in chunks.values() {
                if *s != seg_id {
                    continue;
                }
                if *l == BATCHED {
                    batch_recs.insert((*s, *o));
                } else {
                    bare_recs.insert((*s, *o));
                }
            }
        }
        let total = match self.segs.read().get(&seg_id) {
            Some(s) => s.total.load(Ordering::Relaxed),
            None => return 0,
        };
        let mut phys = 0u64;
        let mut off = 0u64;
        while off + 9 <= total {
            let hdr = {
                let segs = self.segs.read();
                let Some(seg) = segs.get(&seg_id) else { return phys };
                match seg.read_at(off, 9, true) {
                    Some(h) => h,
                    None => return total, // unreadable: treat ALL as live
                }
            };
            let blen = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as u64;
            if blen == 0 || off + 8 + blen > total {
                // malformed tail: the walk cannot classify the rest —
                // treat the whole segment as live (never overstate death)
                return total;
            }
            // the pointer maps store BODY offsets (framing + 8 — the append
            // return value); the walk visits framing starts
            let body_at = off + 8;
            let kind = hdr[8];
            let base = kind & 0x3F; // strip the hot (0x40) / hashless (0x80) flags
            let referenced = match base {
                4 => blob_recs.contains(&(seg_id, body_at)),
                8 => slab_recs.contains(&(seg_id, body_at)),
                9 | 0x0B | 0x0C | 0x0D | 0x0E => batch_recs.contains(&(seg_id, body_at)),
                2 | 0x3F => bare_recs.contains(&(seg_id, body_at)), // bare recipe (0xFF) / legacy form (2)
                // key-intern (6) and unknown kinds: conservative — live
                _ => true,
            };
            if referenced || !matches!(base, 4 | 8 | 9 | 0x0B | 0x0C | 0x0D | 0x0E | 2 | 0x3F) {
                phys += 8 + blen;
            }
            off += 8 + blen;
        }
        if off != total {
            return total; // walk did not classify the whole segment
        }
        phys
    }

    fn compact_step_inner(&self) -> bool {
        self.train_dict_if_needed();
        self.flush_recipe_batch();
        // seal any open writer so previously appended data (including our
        // own past moves and optimize rewrites) is eligible for selection;
        // without this, dead bytes trapped in the writer segment would never
        // be reclaimed (the writer segment is exempt below).
        self.seal();
        let writer_id = self.writer_seg_id().unwrap_or(u32::MAX);
        let worst = {
            let segs = self.segs.read();
            let mut worst: Option<(u32, f64)> = None;
            for (id, s) in segs.iter() {
                if *id == writer_id {
                    continue;
                }
                if s.pack_broken.load(Ordering::Relaxed) {
                    continue; // poisoned: never considered again
                }
                let total = s.total.load(Ordering::Relaxed);
                let live = s.live.load(Ordering::Relaxed);
                // v0.9.114: the compact_min gate also had a SMALL-SEGMENT
                // blind spot — the LAST segment of a drained store can sit
                // under compact_min (64 KiB) while being nearly all dead.
                // Measured: the 64x64 full-dimension nether import ships
                // seg-00001 at 41,901 B with 40,033 B of superseded hot
                // blobs (95.5% physically dead, blobs_regular=0) — the
                // honest weight was 11.4 B/chunk against the true ~1.9, and
                // the projection arithmetic inherited the fat. The physical
                // walk is cheap on small segments (header reads over mmap),
                // so every segment >= 4 KiB gets walked; a small segment
                // becomes a candidate when its dead bytes exceed
                // compact_dead_min (default 8 KiB) — a live small segment
                // never fires, a dead one reclaims exactly once.
                let walk_worthy = total > self.cfg.compact_min || total >= 4096;
                if walk_worthy {
                    // v0.9.111: the ratio is PHYSICAL (seg_phys_live walk).
                    // The old virtualized ratio (1 - live/(total+virt_extra))
                    // read 0.229 on an 81%-dead segment and the GC stalled —
                    // see seg_phys_live for the full measurement.
                    let plive = self.seg_phys_live(*id);
                    let dead_bytes = total.saturating_sub(plive);
                    let candidate =
                        total > self.cfg.compact_min || dead_bytes >= self.cfg.compact_dead_min;
                    let r = 1.0 - plive as f64 / total as f64;
                    if std::env::var("CSAVES_GC_DEBUG").as_deref() == Ok("1") {
                        eprintln!(
                            "[c-saves] gc-cand seg-{id:05} total={total} plive={plive} virt={} dead={r:.3} cand={candidate}",
                            s.virt_extra.load(Ordering::Relaxed)
                        );
                    }
                    if candidate && worst.map(|w| r > w.1).unwrap_or(true) {
                        worst = Some((*id, r));
                    }
                }
            }
            worst
        };
        if let Some((worst_id, ratio)) = worst {
            if ratio >= self.cfg.compact_ratio {
                if std::env::var("CSAVES_GC_DEBUG").as_deref() == Ok("1") {
                    eprintln!("[c-saves] gc-fire seg-{worst_id:05} dead={ratio:.3}");
                }
                return self.pack_segment(worst_id, true);
            }
        }
        if std::env::var("CSAVES_GC_DEBUG").as_deref() == Ok("1") {
            eprintln!("[c-saves] gc-fallback writer={writer_id}");
        }
        self.pack_fallback(writer_id)
    }

    /// Mark this store as whole-mode (entity/POI payloads): slab streams are
    /// then compressed WITH the shared dictionary (measured win on raw-NBT
    /// payloads; section stores measure a win WITHOUT it).
    pub fn set_whole_mode(&self) {
        self.whole_mode.store(true, Ordering::Relaxed);
        // Entity/POI stores never persist a shared dictionary: batched 4 MiB
        // slabs self-compress to the concatenated floor, and a trained dict
        // (up to 112 KiB on disk) measured a net LOSS on the real JJThunder
        // entity corpus (dict saved ~38 KiB of compressed bytes but cost 114 KiB).
        self.dict_enabled.store(false, Ordering::Relaxed);
    }

    /// v0.9.53: mark this (whole-mode) store as a POI store running in
    /// ELIDE mode. Opt-in per process via CSAVES_POI_ELIDE=1, wired by
    /// engine::attach for kind=="poi" only — entities never elide.
    /// Effects: whole-mode writes ACK into a bounded volatile scratchpad
    /// (read-your-writes within the session); nothing reaches the disk;
    /// after a reopen every payload reads None and vanilla rebuilds the
    /// index from chunk block states (PoiManager.checkConsistencyWithBlocks
    /// / Yarn initForPalette — the same call Moonrise redirects).
    pub fn set_poi_elide(&self) {
        self.poi_elide.store(true, Ordering::Relaxed);
    }

    pub fn poi_elide_enabled(&self) -> bool {
        self.poi_elide.load(Ordering::Relaxed)
    }

    /// Scratchpad byte cap (operators may tighten; tests shrink it).
    pub fn set_elide_cap(&self, bytes: u64) {
        self.elide_cap.store(bytes, Ordering::Relaxed);
    }

    /// Current scratchpad RAM footprint (operator/telemetry surface).
    pub fn elide_ram_bytes(&self) -> u64 {
        self.elide_ram.load(Ordering::Relaxed)
    }

    /// ACK a whole-mode poi write: stash in the scratchpad (LRU-bounded),
    /// count the telemetry. Payloads above the cap are ACKed and dropped
    /// entirely — regenerable either way.
    fn elide_write(&self, key: u64, payload: &[u8]) {
        self.elide_writes.fetch_add(1, Ordering::Relaxed);
        self.elide_bytes.fetch_add(payload.len() as u64, Ordering::Relaxed);
        let cap = self.elide_cap.load(Ordering::Relaxed);
        if payload.len() as u64 > cap {
            return; // too big to even stage — a missing poi file is the semantics
        }
        let mut map = self.elide_map.lock();
        let mut order = self.elide_order.lock();
        // re-write of a staged key: drop the old copy, move to the back
        if let Some(old) = map.remove(&key) {
            self.elide_ram.fetch_sub(old.len() as u64, Ordering::Relaxed);
            if let Some(i) = order.iter().position(|&k| k == key) {
                order.remove(i);
            }
        }
        while self.elide_ram.load(Ordering::Relaxed) + payload.len() as u64 > cap {
            match order.pop_front() {
                Some(old) => {
                    if let Some(v) = map.remove(&old) {
                        self.elide_ram.fetch_sub(v.len() as u64, Ordering::Relaxed);
                    }
                }
                None => break,
            }
        }
        map.insert(key, payload.to_vec());
        order.push_back(key);
        self.elide_ram.fetch_add(payload.len() as u64, Ordering::Relaxed);
    }

    fn elide_read(&self, key: u64) -> Option<Vec<u8>> {
        self.elide_map.lock().get(&key).cloned()
    }

    /// Request a pack pass (slab-packing + cold-tier recompression) without
    /// waiting for dead bytes. Used after Anvil imports and for fresh data
    /// accumulation (auto-watermark).
    pub fn request_pack(&self) {
        self.pack_requested.store(true, Ordering::Relaxed);
    }

    /// Pack pass without dead bytes: picks the sealed non-writer segment
    /// holding the most hot-tier bytes and re-packs only its hot blobs
    /// (small -> kind-5 slabs, big -> cold-tier BLOB2). Cold and slab data
    /// is left in place, so repeated passes never re-compress packed bytes.
    fn pack_fallback(&self, writer_id: u32) -> bool {
        let mut do_pack = self.pack_requested.swap(false, Ordering::Relaxed);
        if !do_pack && self.cfg.auto_pack_bytes > 0 {
            let disk = self.disk_bytes();
            if disk.saturating_sub(self.pack_watermark.load(Ordering::Relaxed))
                >= self.cfg.auto_pack_bytes
            {
                do_pack = true;
            }
        }
        if !do_pack {
            return self.optimize_fields_step();
        }
        let mut hot: HashMap<u32, u64> = HashMap::new();
        {
            let blobs = self.blobs.read();
            for l in blobs.values() {
                // hot material = anything not on the cold tier: fresh
                // individual blobs AND hot-tier slab frames (write-path
                // batches, cold=false by the 0x40 bit). Pack-produced slabs
                // are cold=true and stay in place.
                if l.cold || l.seg == writer_id {
                    continue;
                }
                *hot.entry(l.seg).or_default() += l.body_len();
            }
        }
        let pick = hot.iter().max_by_key(|(_, b)| **b).map(|(s, _)| *s);
        let did = match pick {
            Some(id) => self.pack_segment(id, false),
            None => false,
        };
        self.pack_watermark.store(self.disk_bytes(), Ordering::Relaxed);
        if !did {
            return self.optimize_fields_step();
        }
        true
    }

    /// Move one segment's live data to fresh records. `drop_seg=true` rewrites
    /// everything (recipes included) and removes the segment (dead-ratio
    /// compaction); `drop_seg=false` re-packs only hot blobs and keeps the
    /// segment (continuous pack pass).
    fn pack_segment(&self, worst_id: u32, drop_seg: bool) -> bool {
        self.pack_requested.store(false, Ordering::Relaxed);
        // Poison marker: any unreadable victim on the drop path must PREVENT
        // the segment removal (removal turns the victim's dangling references
        // into permanent chunk loss). The segment is kept, poisoned, and
        // never considered again — correctness over reclaim.
        let mark_broken = || {
            if drop_seg {
                if let Some(s) = self.segs.read().get(&worst_id) {
                    s.pack_broken.store(true, Ordering::Relaxed);
                }
            }
        };
        // Locality-ordered victims: take the segment's blobs DIRECTLY from
        // the blobs map and sort by blob id — blob ids are allocated in
        // section order as chunks are written, so id order approximates
        // chunk-key/section order (same-chunk sections become adjacent slab
        // members). The previous recipe-walk collected the same set but paid
        // a full chunks-map sort + recipe_at decompress per PACKED SEGMENT:
        // on a 262k-chunk world that was O(segments x chunks) batch
        // decompresses (~40+ min of drain). Measured -17% slab bytes came
        // from the locality itself, which id order preserves.
        let mut victims: Vec<(Hash, BlobLoc)> = {
            let blobs = self.blobs.read();
            let mut v: Vec<(Hash, BlobLoc)> = blobs
                .iter()
                .filter(|(_, l)| l.seg == worst_id && (drop_seg || !l.cold))
                .map(|(h, l)| (*h, *l))
                .collect();
            v.sort_by_key(|(_, l)| (l.id, l.off));
            v
        };
        let mut cands: Vec<(Hash, u32, BlobLoc, Vec<u8>)> = Vec::new();
        let mut cand_bytes = 0usize;
        let mut did = false;
        let _tv = std::time::Instant::now();
        for (h, loc) in victims {
            if !drop_seg && loc.cold {
                continue; // cold-tier material: leave in place
            }
            let _rb = std::time::Instant::now();
            let Some(data) = self.read_blob(loc, Some(worst_id), h) else {
                eprintln!(
                    "[c-saves] PACK LOSS RISK: blob {h:016x} unreadable in seg-{worst_id:05} — segment will be KEPT"
                );
                mark_broken();
                continue;
            };
            PK_READBLOB_NS.fetch_add(_rb.elapsed().as_nanos() as u64, Ordering::Relaxed);
            did = true;
            let member_cap = if self.whole_mode.load(Ordering::Relaxed) {
                self.cfg.slab_max_member_whole
            } else {
                self.cfg.slab_max_member
            };
            if (data.len() as u32) <= member_cap {
                let id = if loc.id != NO_ID {
                    loc.id
                } else {
                    self.next_blob_id.fetch_add(1, Ordering::Relaxed) as u32
                };
                cand_bytes += data.len();
                cands.push((h, id, loc, data));
                let slab_cap = if self.whole_mode.load(Ordering::Relaxed) {
                    self.cfg.slab_max_raw_whole
                } else {
                    self.cfg.slab_max_raw
                };
                if cand_bytes >= slab_cap {
                    self.flush_slab_cands(&mut cands, worst_id);
                    cand_bytes = 0;
                }
                continue;
            }
            let id = if loc.id != NO_ID {
                loc.id
            } else {
                self.next_blob_id.fetch_add(1, Ordering::Relaxed) as u32
            };
            let (dict_id, comp) = self.compress_tier(&data, true);
            let mut body = Vec::with_capacity(30 + comp.len());
            body.push(4u8);
            body.push(dict_id);
            body.extend_from_slice(&id.to_le_bytes());
            body.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
            body.extend_from_slice(&(h as u64).to_le_bytes());
            body.extend_from_slice(&loc.raw_len.to_le_bytes());
            body.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            body.extend_from_slice(&comp);
            let Ok((seg, off, _)) = self.append(&body) else { continue };
            let mut blobs = self.blobs.write();
            if let Some(l) = blobs.get_mut(&h) {
                if let Some(old) = self.segs.read().get(&worst_id) {
                    old.live.fetch_sub(l.body_len(), Ordering::Relaxed);
                }
                l.seg = seg;
                l.off = off;
                l.comp_len = comp.len() as u32;
                l.dict_id = dict_id;
                l.slab = false;
                l.cold = true;
                if l.id == NO_ID {
                    l.id = id;
                    self.ids.write().insert(id, h);
                }
            }
        }
        PK_VICTIMS_NS.fetch_add(_tv.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.flush_slab_cands(&mut cands, worst_id);
        if !drop_seg {
            // the segment may have emptied out entirely
            let empty = self
                .segs
                .read()
                .get(&worst_id)
                .map(|s| s.live.load(Ordering::Relaxed) == 0)
                .unwrap_or(true);
            if empty {
                let old = self.segs.write().remove(&worst_id);
                drop(old);
                let _ = fs::remove_file(self.seg_path(worst_id));
                self.gc_dicts();
            }
            return did;
        }
        // move live recipes byte-exact
        //
        // v0.9.31 LOSS FIX (CI, concurrent_supersede): the writer thread's
        // own 192 KiB auto-flush can land a NEW batch recipe INTO the dying
        // segment AFTER this rewrite's snapshot was taken. The loop below
        // only iterated the snapshot, so the late-arriving recipe was never
        // moved and the segment drop deleted its bytes — read_chunk() later
        // returned None ("chunk 19 lost"). The per-key pointer re-check
        // cannot see this: the recipe is genuinely NEW, not stale. Fix:
        // fixpoint — re-snapshot the chunks map until a full pass finds no
        // recipe still pointing at worst_id. Terminates: after seal() no NEW
        // appends target this segment, so only the one in-flight flush can
        // add pointers; each pass moves at least what it sees.
        let _tr = std::time::Instant::now();
        // v0.9.123: the batch-stream decode memo. The per-key path used to
        // decompress the WHOLE kind-0x0B/0x0C stream for EVERY entry it
        // moved — a 1700-entry record paid ~1700 zstd decodes of the same
        // ~340 KB bytes (36864 keys x 340 KB = 12.5 GB of decode work on
        // the 192x192 overworld = the 1.19 s recipes pole, measured via the
        // pack census). The record bytes are immutable inside the dying
        // segment (appends never rewrite, seal() stopped new ones), so one
        // decode per RECORD BODY OFFSET is exact; the memo lives across the
        // fixpoint passes (a re-snapshot can re-visit the same records).
        let mut batch_raw_memo: HashMap<u64, std::sync::Arc<Vec<u8>>> = HashMap::new();
        loop {
        let recs: Vec<(u64, u32, u64, u32)> = {
            let chunks = self.chunks.read();
            chunks
                .iter()
                .filter(|(_, (s, _, _))| *s == worst_id)
                .map(|(k, (s, o, l))| (*k, *s, *o, *l))
                .collect()
        };
        if recs.is_empty() {
            break;
        }
        // v0.9.35: keys whose NEWER version is still a PENDING batch entry
        // must not be moved — re-queueing the old bytes over the pending
        // would roll the chunk back (RecipeBatch is last-write-wins). The
        // end-of-pass flush re-points such keys at the writer segment and
        // the next fixpoint snapshot drains them.
        let mut pending_skipped: Vec<u64> = Vec::new();
        for (key, _s, off, len) in recs {
            // Re-check the CURRENT chunks-map pointer: a supersede after the
            // snapshot moved this key (pending batch entry or a newer batch)
            // and the snapshot's pointer is now DEAD bytes. Moving it anyway
            // would (a) trip the batch_idx-miss poison (the supersede removed
            // the entry) or (b) re-queue the OLD bare recipe over the newer
            // pending one — RecipeBatch is last-write-wins, so the chunk
            // would silently ROLL BACK. The pending/newer state is the truth.
            if self.chunks.read().get(&key).copied() != Some((_s, off, len)) {
                continue;
            }
            if self.recipe_batch.lock().index.contains_key(&key) {
                pending_skipped.push(key);
                continue;
            }
            // normalize to a bare batched recipe
            let bare: Vec<u8> = if len == BATCHED {
                // entry lives inside a compressed kind-9 batch: pull the
                // bare bytes out of the decompressed stream
                let Some((boff, soff, rl)) = self.batch_idx.lock().get(&key).copied() else {
                    eprintln!("[c-saves] LEAK: batch_idx miss key={key:016x} during seg-{worst_id} rewrite");
                    mark_broken();
                    continue;
                };
                if _s != worst_id {
                    continue;
                }
                let is_writer = Some(worst_id) == self.writer_seg_id();
                if is_writer {
                    self.flush_writer();
                }
                // v0.9.123: memo hit = zero reads, zero decompress. Miss =
                // the full header + body read + ONE decode, then shared.
                let raw_arc = if let Some(a) = batch_raw_memo.get(&boff) {
                    a.clone()
                } else {
                    let segs = self.segs.read();
                    let Some(seg) = segs.get(&worst_id) else { continue };
                    // v0.9.102: kind dispatch — kind 9 header is 13 B
                    // ([n][cl][raw]), kind 0x0B/0x0C/0x0D add [m] (17 B). The
                    // 0x0D payload is raw LZMA2 tuned (v0.9.128).
                    let Some(kindb) = seg.read_at(boff, 1, !is_writer) else {
                        eprintln!("[c-saves] LEAK: hdr read fail key={key:016x} boff={boff}");
                        mark_broken();
                        continue;
                    };
                    let kind0 = kindb.first().copied().unwrap_or(0);
                    let hlen = match kind0 {
                        9 => 13usize,
                        0x0B | 0x0C | 0x0D | 0x0E => 17usize,
                        k => {
                            eprintln!("[c-saves] LEAK: unknown batch kind {k} key={key:016x}");
                            mark_broken();
                            continue;
                        }
                    };
                    let Some(hdr) = seg.read_at(boff, hlen, !is_writer) else {
                        eprintln!("[c-saves] LEAK: hdr read fail key={key:016x} boff={boff}");
                        mark_broken();
                        continue;
                    };
                    let cl = u32::from_le_bytes(hdr[hlen - 8..hlen - 4].try_into().unwrap()) as usize;
                    let raw_total =
                        u32::from_le_bytes(hdr[hlen - 4..hlen].try_into().unwrap());
                    let Some(data) = seg.read_at(boff + hlen as u64, cl, !is_writer) else {
                        eprintln!("[c-saves] LEAK: body read fail key={key:016x} cl={cl}");
                        mark_broken();
                        continue;
                    };
                    drop(segs);
                    let bdec = if kind0 == BATCH_KIND_LZ {
                        SLAB_CODEC_LZMA2_TUNE
                    } else if kind0 == BATCH_KIND_LZ_LC0 {
                        SLAB_CODEC_LZMA2_LC0
                    } else {
                        0
                    };
                    let Some(raw) = self.decompress(bdec, &data, raw_total) else {
                        eprintln!("[c-saves] LEAK: batch decompress fail key={key:016x}");
                        mark_broken();
                        continue;
                    };
                    let a = std::sync::Arc::new(raw);
                    batch_raw_memo.insert(boff, a.clone());
                    a
                };
                let Some(e) = raw_arc.get(soff as usize..(soff + rl) as usize) else {
                    eprintln!("[c-saves] LEAK: slice fail key={key:016x} soff={soff} rl={rl} rawlen={}", raw_arc.len());
                    mark_broken();
                    continue;
                };
                e.to_vec()
            } else {
                let segs = self.segs.read();
                let Some(seg) = segs.get(&worst_id) else { continue };
                let Some(body) = seg.read_at(off, len as usize, false) else {
                    mark_broken();
                    continue;
                };
                drop(segs);
                if body.first() == Some(&0xFF) {
                    body
                } else if body.first() == Some(&2) && body.len() >= 13 {
                    let rl = u32::from_le_bytes(body[9..13].try_into().unwrap()) as usize;
                    if body.len() < 13 + rl {
                        mark_broken();
                        continue;
                    }
                    let mut b = Vec::with_capacity(1 + rl);
                    b.push(0xFFu8);
                    b.extend_from_slice(&body[13..13 + rl]);
                    b
                } else {
                    mark_broken();
                    continue;
                }
            };
            // capture the OLD virtual length and batch location BEFORE the
            // re-queue: an in-loop flush may already give this key a fresh
            // batch in the writer segment, and the cleanup below must only
            // retire the OLD index entry (pointing into the dying segment).
            let old_rl = self.batched_len(key, len);
            {
                // v0.9.35: atomic check-and-push — a supersede during the
                // pull may have queued a NEWER pending entry; last-write-wins
                // means pushing after it would roll the chunk back.
                let mut batch = self.recipe_batch.lock();
                if batch.index.contains_key(&key) {
                    drop(batch);
                    pending_skipped.push(key);
                    continue;
                }
                batch.push(key, bare);
                let total = batch.bytes;
                drop(batch);
                if total >= 192 * 1024 {
                    self.flush_recipe_batch();
                }
            }
            if let Some(old) = self.segs.read().get(&worst_id) {
                old.live.fetch_sub(8 + old_rl as u64, Ordering::Relaxed);
            }
            if len == BATCHED {
                let mut b = self.batch_idx.lock();
                // retire only the OLD index entry (pointing into the dying
                // segment): an in-loop flush may already have given this key
                // a fresh batch in the writer segment — that entry must stay.
                if b.get(&key).map(|(bo, _, _)| *bo == off).unwrap_or(false) {
                    b.remove(&key);
                }
            }
        }
        self.flush_recipe_batch();
        // v0.9.35 anti-spin: pending-skip keys drain via this flush; if a
        // persistent append failure left them pending, the snapshot would
        // never empty — keep the segment (poisoned) instead of spinning.
        if !pending_skipped.is_empty() {
            let b = self.recipe_batch.lock();
            let stuck = pending_skipped.iter().any(|k| b.index.contains_key(k));
            drop(b);
            if stuck {
                mark_broken();
                break;
            }
        }
        // poison escape: a pass that hit mark_broken() leaves its key
        // pointing at worst_id (the snapshot would never drain) — the
        // segment is kept below; do not spin
        if self
            .segs
            .read()
            .get(&worst_id)
            .map(|s| s.pack_broken.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            break;
        }
        }
        // preserve interned keys recorded in this segment (kind-6 records
        // are not referenced by recipes but the key table must survive)
        self.preserve_keys(worst_id);
        let broken = self
            .segs
            .read()
            .get(&worst_id)
            .map(|s| s.pack_broken.load(Ordering::Relaxed))
            .unwrap_or(false);
        if broken {
            // Never remove a segment whose victims could not all be moved:
            // the recipes still pointing into it would dangle forever. The
            // segment stays on disk (dead bytes included) and is never
            // considered by compaction again.
            eprintln!(
                "[c-saves] packed seg-{worst_id:05} PARTIAL — segment KEPT (poisoned) to preserve dangling references"
            );
            return true;
        }
        // drop the segment
        let old = self.segs.write().remove(&worst_id);
        drop(old);
        let _ = fs::remove_file(self.seg_path(worst_id));
        self.gc_dicts();
        eprintln!("[c-saves] packed seg-{worst_id:05} (full rewrite, cold-tier recompressed)");
        PK_RECIPES_NS.fetch_add(_tr.elapsed().as_nanos() as u64, Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use fastnbt::Value;
    use std::collections::HashMap as Map;

    pub(crate) fn key(cx: i32, cz: i32) -> u64 {
        ((cx as u64) << 32) | (cz as u64 & 0xffff_ffff)
    }

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "csaves-test-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// Recursive byte size of a directory — the same worst-case accounting
    /// the scale probe uses for the container weight.
    pub(crate) fn dir_size_of(p: &Path) -> u64 {
        let mut n = 0u64;
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                let m = match e.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if m.is_dir() {
                    n += dir_size_of(&e.path());
                } else {
                    n += m.len();
                }
            }
        }
        n
    }

    pub(crate) fn bench_cfg() -> Cfg {
        Cfg {
            compact_min: 512 * 1024,
            compact_ratio: 0.30,
            dict_train: 40,
            ..Cfg::default()
        }
    }

    /// Semi-realistic chunk: 24 sections, some shared via `variant`,
    /// palette + packed longs, heightmaps, block entities.
    // v0.9.134: the store-level autoregen pins live here; the c-chunkky
    // BRIDGE contract (bridge payload class, byte-exact first serve,
    // block-level self-heal across the palette-normalizing write path,
    // reopen durability) lives in tests/chunkgen_bridge.rs — wgen is an
    // examples/ module and cannot be #[path]'d from an inline src/ test
    // module, so that contract runs as an integration test against the
    // real examples/wgen directory.
    #[test]
    fn autoregen_off_by_default_absent_is_a_miss() {
        // v0.9.133 CONTRACT PIN: the flag is OFF by default, and even with a
        // source registered an absent key is a plain miss — byte-for-byte
        // the v0.9.132 behavior. The source must never be consulted.
        let dir = temp_dir("autoregen-off");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        s.set_autoregen_source(Some(Arc::new(|_k| {
            panic!("source must not run while the flag is off");
        })));
        assert!(s.read_chunk(0x0000_0001_0000_0002).is_none());
        assert_eq!(ST_AUTOREGEN.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn autoregen_opt_in_regenerates_stores_and_self_heals() {
        // v0.9.133: flag ON + source wired. First read of an absent key
        // regenerates, STORES through the import pipeline and serves; the
        // second read is a plain store hit (self-healed); a source that
        // declines (None) degrades to a plain miss.
        let dir = temp_dir("autoregen-on");
        let cfg = Cfg { autoregen: true, ..Cfg::default() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let k = |cx: i32, cz: i32| ((cx as u64) << 32) | (cz as u32 as u64);
        let expected = chunk_payload(3, 4, 9);
        let exp2 = expected.clone();
        let target = k(3, 4);
        s.set_autoregen_source(Some(Arc::new(move |key| {
            if key == target {
                Some(exp2.clone())
            } else {
                None
            }
        })));
        let got = s.read_chunk(k(3, 4)).expect("absent key regenerates");
        assert!(semantic(&got, &expected), "served bytes = source payload");
        // self-heal: the chunk is IN the store now (a plain read again)
        let got2 = s.read_chunk(k(3, 4)).expect("stored on first touch");
        assert!(semantic(&got2, &expected), "store hit = the same chunk");
        assert!(
            ST_AUTOREGEN.0.load(Ordering::Relaxed) >= 1,
            "attempt counted"
        );
        // a source that declines -> plain miss, no panic
        assert!(s.read_chunk(k(9, 9)).is_none());
    }

    #[test]
    fn autoregen_flag_on_without_source_is_inert() {
        // flag ON, source never wired: identical to off — the fallback is
        // inert, absent stays absent.
        let dir = temp_dir("autoregen-nosrc");
        let cfg = Cfg { autoregen: true, ..Cfg::default() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        assert!(s.read_chunk(0x0000_000A_0000_000B).is_none());
    }

    pub(crate) fn chunk_payload(cx: i32, cz: i32, variant: u64) -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        root.insert(
            "Position".to_string(),
            Value::List(vec![Value::Int(cx), Value::Int(0), Value::Int(cz)]),
        );
        let mut hm: Map<String, Value> = Map::new();
        let la: Vec<i64> = (0..37).map(|i| (i as i64) * 7 + variant as i64).collect();
        hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la)));
        root.insert("Heightmaps".to_string(), Value::Compound(hm));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let shared = (y % 4) != 0; // 3 of 4 sections identical for same variant
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            pal.push(Value::String("minecraft:stone".to_string()));
            pal.push(Value::String("minecraft:deepslate".to_string()));
            pal.push(Value::String("minecraft:air".to_string()));
            bs.insert("palette".to_string(), Value::List(pal));
            let data: Vec<i64> = (0..64)
                .map(|i| {
                    if shared {
                        (i as i64).wrapping_mul(0x1234_5678_9abc_def0u64 as i64) ^ (variant as i64)
                    } else {
                        (i as i64).wrapping_mul(0x1234_9abc_def0_5678i64) ^ (cx as i64) ^ (cz as i64) ^ (y as i64)
                    }
                })
                .collect();
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        let mut be = Vec::new();
        let mut chest: Map<String, Value> = Map::new();
        chest.insert("id".to_string(), Value::String("minecraft:chest".to_string()));
        chest.insert("x".to_string(), Value::Int(cx * 16 + 5));
        chest.insert("y".to_string(), Value::Int(64));
        chest.insert("z".to_string(), Value::Int(cz * 16 + 5));
        be.push(Value::Compound(chest));
        root.insert("block_entities".to_string(), Value::List(be));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    pub(crate) fn semantic(a: &[u8], b: &[u8]) -> bool {
        let va: Value = fastnbt::from_bytes(a).unwrap();
        let vb: Value = fastnbt::from_bytes(b).unwrap();
        va == vb
    }

    #[test]
    fn durability_tick_persists_without_sync() {
        // v0.9.89: the crash-durability contract — accepted writes reach the
        // OS page cache within one maintenance tick even when the process
        // dies WITHOUT a graceful sync (a JVM exit never runs the Rust
        // Drop). The tick hands the writer buffer to the flusher and the
        // pending batch to the batcher; a fresh open must see every chunk.
        let dir = temp_dir("durability-tick");
        {
            let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
            let p = chunk_payload(1, 2, 7);
            for i in 0..40usize {
                s.write_chunk(i as u64, &p, false).unwrap();
            }
            // NO sync(), NO seal() — the raw kill -9 shape: the buffer and
            // the pending batch are the only homes of this data.
            s.durability_tick();
            // give the flusher + batcher threads a moment to land the bytes
            std::thread::sleep(std::time::Duration::from_millis(700));
            // simulate process death: the store drops WITHOUT the blocking
            // drain — Leak the store instead of dropping it, like a killed
            // process would.
            std::mem::forget(s);
        }
        let s2 = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let p = chunk_payload(1, 2, 7);
        for i in 0..40usize {
            let got = s2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("durability: chunk {i} lost without sync"));
            assert!(semantic(&got, &p), "durability: chunk {i} mismatched");
        }
    }

    #[test]
    fn lzma2_low_ratio_stream_roundtrip() {
        // v0.9.128 LATENT-CORRUPTION FIX regression: process_vec runs ONE
        // pass over the output Vec's spare capacity (len/3 + 64 here). A
        // stream whose compressed size EXCEEDS that capacity came back Ok
        // with the input only PARTIALLY consumed — a valid chunk header
        // declaring the full unpacked size over a truncated payload (the
        // decoder then hits the zero end-marker early and returns short).
        // Incompressible data compresses ~1:1 and MUST roundtrip exactly;
        // the old one-pass encode truncated it silently.
        let mut rng = 0x9E3779B97F4A7C15u64;
        let mut data = Vec::with_capacity(64 * 1024);
        for _ in 0..64 * 1024 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            data.push(rng as u8);
        }
        for stamp in [SLAB_CODEC_LZMA2_TUNE, SLAB_CODEC_LZMA2] {
            let (got_stamp, comp) = lzma2_compress_as(&data, stamp).expect("low-ratio encode");
            assert_eq!(got_stamp, stamp);
            assert!(
                comp.len() > data.len() / 3 + 64,
                "incompressible stream must exceed the initial capacity ({}, want > {}) — the regression only bites past the line",
                comp.len(),
                data.len() / 3 + 64
            );
            let dec = if stamp == SLAB_CODEC_LZMA2_TUNE {
                lzma2_decompress_tuned(&comp, data.len())
            } else {
                lzma2_decompress(&comp, data.len())
            }
            .expect("low-ratio decode");
            assert_eq!(
                dec.len(),
                data.len(),
                "decoded length must match (comp={})",
                comp.len()
            );
            let diff = dec
                .iter()
                .zip(data.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(usize::MAX);
            assert!(diff == usize::MAX, "first divergence at byte {diff} of {}", data.len());
            assert_eq!(dec, data, "low-ratio stream must roundtrip byte-exact");
        }
    }

    #[test]
    fn lzma2_mt_stream_roundtrip() {
        // v0.9.85: the MT (blocked .xz) cold-slab codec must roundtrip
        // through the SAME dispatch the read path uses (dict_id=0xFD) and
        // stay decodable below the MT threshold (small streams take the
        // raw encoder, big ones the blocked container).
        // v0.9.120: the ST cross-over rises to 16 MB (the block-boundary
        // context resets priced +5.1..+41% on the real Tectonic g26 frame),
        // so the mid stream that used to mint the MT stamp now takes the
        // raw encoder + raw stamp, and only a > 16 MB stream crosses.
        let mid: Vec<u8> = (0..3 * 1024 * 1024usize)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i / 4096) as u8))
            .collect();
        let big: Vec<u8> = (0..17 * 1024 * 1024usize)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i / 4096) as u8))
            .collect();
        // small + mid streams: RAW encoder and MUST carry the raw stamp (a
        // raw stream under the MT stamp would land in the .xz decoder and
        // corrupt — the stamp decision lives inside the helper)
        let small: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
        let want_raw = if cold_lzma_tuned() { SLAB_CODEC_LZMA2_TUNE } else { SLAB_CODEC_LZMA2 };
        for (name, s) in [("small", &small), ("mid", &mid)] {
            let (stamp, sb) = lzma2_compress_maybe_mt(s, 4).expect("st encode");
            assert_eq!(stamp, want_raw, "{name} stream keeps the raw-stamp family");
            assert_eq!(
                match stamp {
                    SLAB_CODEC_LZMA2_TUNE => lzma2_decompress_tuned(&sb, s.len()),
                    _ => lzma2_decompress(&sb, s.len()),
                }
                .unwrap(),
                *s,
                "{name} stream decodes through the raw dispatch",
            );
        }
        // big stream: MT container stamp + .xz decode
        let (stamp2, eb) = lzma2_compress_maybe_mt(&big, 4).expect("mt encode");
        assert_eq!(stamp2, SLAB_CODEC_LZMA2_MT, "big stream takes the MT stamp");
        assert_eq!(lzma2_mt_decompress(&eb, big.len()).unwrap(), big);
    }

    #[test]
    fn lzma2_tune_stamp_separation() {
        // v0.9.90: the tuned literal coder (0xFC) and the legacy preset-6
        // default (0xFE) are DIFFERENT wire configs. Each must decode with
        // its own branch, and each must be rejected by the other — lc/lp/pb
        // are wire-format parts, so a config mismatch is silent corruption
        // unless the stamps route it.
        let data: Vec<u8> = (0..64 * 1024usize)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add((i / 512) as u8))
            .collect();
        // tuned encoder -> tuned decoder
        let (st, c) = lzma2_compress(&data).expect("tuned encode");
        if cold_lzma_tuned() {
            assert_eq!(st, SLAB_CODEC_LZMA2_TUNE);
            assert_eq!(lzma2_decompress_tuned(&c, data.len()).unwrap(), data);
        } else {
            assert_eq!(st, SLAB_CODEC_LZMA2);
        }
        // legacy encoder (shipped 0xFE config: preset 6|E, default lc3/lp0/pb2)
        let legacy_opts =
            liblzma::stream::LzmaOptions::new_preset(LZMA2_COLD_PRESET | LZMA2_COLD_EXTREME)
                .unwrap();
        let mut f = liblzma::stream::Filters::new();
        f.lzma2(&legacy_opts);
        let mut s = liblzma::stream::Stream::new_raw_encoder(&f).unwrap();
        let mut legacy = Vec::with_capacity(data.len() / 3 + 64);
        s.process_vec(&data, &mut legacy, liblzma::stream::Action::Run).unwrap();
        s.process_vec(&[], &mut legacy, liblzma::stream::Action::Finish).unwrap();
        // legacy bytes decode with the LEGACY decoder forever (old stores
        // stay readable byte-for-byte as stored)
        assert_eq!(lzma2_decompress(&legacy, data.len()).unwrap(), data);
        // cross-decoding a tuned stream with the legacy decoder must not
        // silently succeed when the configs differ (lc4/pb0 vs lc3/pb2):
        // the stamp is what keeps them apart on the wire.
        if cold_lzma_tuned() {
            let tuned = lzma2_compress(&data).unwrap().1;
            let legacy_decode = std::panic::catch_unwind(|| {
                lzma2_decompress(&tuned, data.len())
            });
            if let Ok(Some(out)) = legacy_decode {
                assert_eq!(out, data, "if the legacy decoder happens to succeed it must be correct");
            }
        }
    }

    #[test]
    fn cold_lzma2_slab_roundtrip() {
        // v0.9.41: the LZMA2 cold codec must produce a fully readable,
        // drainable, reopenable store — same contract as the zstd default,
        // different slab codec on the wire (dict_id=0xFE sentinel).
        set_cold_codec_for_tests(Some("lzma2"));
        let dir = temp_dir("cold-lzma2-roundtrip");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let n = 40usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(|i| chunk_payload((i % 8) as i32, (i / 8) as i32, (i % 5) as u64)).collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        s.sync();
        s.seal();
        s.request_pack();
        for _ in 0..200 {
            if !s.compact_step() {
                break;
            }
        }
        assert!(!s.compact_step(), "drain did not converge");
        s.sync();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "lzma2 post-pack chunk {i}");
        }
        // reopen: the raw LZMA2 decoder path rebuilds from disk records
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "lzma2 post-reopen chunk {i}");
        }
        set_cold_codec_for_tests(None);
    }

    #[test]
    fn cold_zstd_optout_slab_roundtrip() {
        // v0.9.42 mirror of the lzma2 roundtrip: CSAVES_COLD_CODEC=zstd opts
        // back out of the new default — the zstd wire (dict_id stamps) must
        // stay fully functional for stores that pinned it.
        set_cold_codec_for_tests(Some("zstd"));
        let dir = temp_dir("cold-zstd-optout-roundtrip");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let n = 40usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(|i| chunk_payload((i % 8) as i32, (i / 8) as i32, (i % 5) as u64)).collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        s.sync();
        s.seal();
        s.request_pack();
        for _ in 0..200 {
            if !s.compact_step() {
                break;
            }
        }
        assert!(!s.compact_step(), "drain did not converge");
        s.sync();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "zstd post-pack chunk {i}");
        }
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "zstd post-reopen chunk {i}");
        }
        set_cold_codec_for_tests(None);
    }

    #[test]
    fn shared_sections_pack_rewrite_roundtrip() {
        // Regression guard for the ref-loss the unchanged-write fast path
        // exposed on the speed bench: many chunks share section blobs;
        // import -> pack -> full rewrite rounds must keep EVERY chunk
        // readable with identical content.
        let dir = temp_dir("shared-pack-rewrite");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let n = 40usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(|i| chunk_payload((i % 8) as i32, (i / 8) as i32, (i % 5) as u64)).collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        s.sync();
        s.seal();
        s.request_pack();
        // bounded drain: compact_step must converge, otherwise the test would
        // spin forever (a non-converging maintenance loop is itself a bug)
        for _ in 0..200 {
            if !s.compact_step() {
                break;
            }
        }
        assert!(
            !s.compact_step(),
            "drain did not converge: compact_step still finds work"
        );
        s.sync();
        // reopen (fresh caches, recipes + refs rebuilt from disk)
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "post-pack-reopen chunk {i}");
        }
        // rewrite rounds (the speed-bench G model)
        for _ in 0..3 {
            for (i, p) in payloads.iter().enumerate() {
                s.write_chunk(i as u64, p, false).unwrap();
            }
        }
        s.sync();
        for (i, p) in payloads.iter().enumerate() {
            assert!(semantic(&s.read_chunk(i as u64).unwrap(), p), "post-rewrite chunk {i}");
        }
    }

    /// All-unique-sections payload: every section's data depends on
    /// (cx, cz, y, salt) so a rewrite strands ~24 dead section blobs per
    /// chunk (chunk_payload shares 18 of 24 sections per variant, which
    /// keeps them alive across rewrites). Tail stays < tail_blob_min so it
    /// is stored INLINE in the kind-2 recipe (the loss vector under test).
    fn unique_payload(cx: i32, salt: u64) -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        root.insert(
            "Position".to_string(),
            Value::List(vec![Value::Int(cx), Value::Int(0), Value::Int(cx * 7)]),
        );
        let mut hm: Map<String, Value> = Map::new();
        let la: Vec<i64> = (0..37).map(|i| (i as i64) * 7 + salt as i64).collect();
        hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la)));
        root.insert("Heightmaps".to_string(), Value::Compound(hm));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            pal.push(Value::String("minecraft:stone".to_string()));
            pal.push(Value::String("minecraft:deepslate".to_string()));
            pal.push(Value::String("minecraft:air".to_string()));
            bs.insert("palette".to_string(), Value::List(pal));
            let data: Vec<i64> = (0..64)
                .map(|i| {
                    (i as i64)
                        .wrapping_mul(0x1234_9abc_def0_5678)
                        ^ (cx as i64).wrapping_mul(0x9e37_79b9)
                        ^ ((salt as i64) << 8)
                        ^ (y as i64)
                })
                .collect();
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn seg_fds_stay_bounded_across_rolls() {
        // v0.9.132: every rolled segment used to hold its read handle open
        // for the store's whole life (2 fds/segment with the writer handle).
        // At the shipped 64 MiB roll rate a huge-world import broke the
        // 1024-fd default mid-run ("Too many open files" on the batcher
        // commit, observed at 1,536 rolled segments in the spatial probe).
        // The mmap alone covers all sealed reads (file-backed clean pages
        // survive the fd close), so the store must map + drop per segment:
        // the fd count stays flat no matter how many segments roll.
        let dir = temp_dir("seg-fd-bounded");
        let cfg = Cfg {
            seg_roll: 16 * 1024,
            compact_min: u64::MAX,
            auto_pack_bytes: 0,
            ..bench_cfg()
        };
        let st = Store::open_cfg(&dir, true, cfg).unwrap();
        let n = 60u64;
        let payloads: Vec<Vec<u8>> = (0..n).map(|i| unique_payload(i as i32, 1700 + i)).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        let seg_files = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().to_string_lossy().to_string();
                name.starts_with("seg-").then_some(name)
            })
            .count();
        assert!(seg_files >= 6, "expected several rolled segments, got {seg_files}");
        let dir_str = dir.to_string_lossy().to_string();
        let fd_count = || -> usize {
            std::fs::read_dir("/proc/self/fd")
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| {
                            match std::fs::read_link(e.path()) {
                                Ok(p) => p.to_string_lossy().contains(&dir_str),
                                Err(_) => false,
                            }
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let open_fds = fd_count();
        assert!(
            open_fds <= 4,
            "unbounded fd lifecycle: {seg_files} segments but {open_fds} open fds (pre-0.9.132 behavior leaked 2 fds per roll)"
        );
        // every chunk still readable (the mmap path carries the data)
        for (i, p) in payloads.iter().enumerate() {
            let got = st
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable after fd drops"));
            assert!(semantic(&got, p), "chunk {i} corrupted after fd drops");
        }
        // reopen: the scan maps every segment and the count stays flat
        drop(st);
        let st2 = Store::open_cfg(&dir, true, Cfg {
            seg_roll: 16 * 1024,
            compact_min: u64::MAX,
            auto_pack_bytes: 0,
            ..bench_cfg()
        })
        .unwrap();
        let open_fds2 = fd_count();
        assert!(
            open_fds2 <= 4,
            "reopen leaked fds: {open_fds2} open after scan (pre-0.9.132 behavior: ~2 per segment)"
        );
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable after reopen"));
            assert!(semantic(&got, p), "chunk {i} corrupted after reopen");
        }
    }

    #[test]
    fn seg_roll_with_pending_buffer_keeps_every_record() {
        // Regression for the 23,380-chunk bigworld-survival loss: the writer
        // roll seeked to `written` instead of `written - buf.len()`, writing
        // the pending append buffer a buffer-length TOO FAR and zeroing the
        // segment tail records. Batch records in the hole decoded rawlen=0
        // ("LEAK: slice fail") and blobs decompressed to garbage; the next
        // full-rewrite pack skipped them and the segment drop made the loss
        // permanent ("blob ... segment N removed from segs" forensics).
        // JJ-corpus benches never rolled a segment with a non-empty buffer
        // (whole store < 64 MiB), so only the 262k-chunk world ever hit it.
        // seg_roll (192 KiB) < BUF_CAP (1 MiB) guarantees the append buffer
        // is non-empty at EVERY roll in this test.
        let dir = temp_dir("seg-roll-buffer");
        let cfg = Cfg {
            seg_roll: 192 * 1024,
            compact_min: u64::MAX, // keep every segment: only the roll path is under test
            auto_pack_bytes: 0,
            ..bench_cfg()
        };
        let st = Store::open_cfg(&dir, true, cfg).unwrap();
        // ~1+ MiB of appends -> several rolls; all-unique sections so a hole
        // cannot hide behind dedup
        let n = 120u64;
        let payloads: Vec<Vec<u8>> = (0..n).map(|i| unique_payload(i as i32, 700 + i)).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for (i, p) in payloads.iter().enumerate() {
            let got = st
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable after segment rolls (roll-hole regression)"));
            assert!(semantic(&got, p), "chunk {i} corrupted after segment rolls");
        }
    }

    #[test]
    fn concurrent_supersede_during_pack_keeps_newest_state() {
        // Production firing (tps-bench phase B): the runtime's compaction
        // thread packed seg-11 while Paper's save thread superseded chunk
        // recipes — the pack's recs snapshot held DEAD pointers whose
        // batch_idx entries were already removed by the supersede. Moving
        // them anyway would (a) trip the batch_idx-miss poison or (b)
        // re-queue the OLD bare recipe over the newer pending one and
        // silently ROLL the chunk back (RecipeBatch is last-write-wins).
        // The loop must re-check the current chunks-map pointer.
        let dir = temp_dir("supersede-during-pack");
        let cfg = Cfg {
            compact_min: 16 * 1024,
            compact_ratio: 0.10,
            dict_train: 16,
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        // seed: 80 chunks committed in sealed segments
        for i in 0..80u64 {
            s.write_chunk(i, &unique_payload(i as i32, 900), false).unwrap();
        }
        s.sync();
        s.seal();
        // writer: supersede a slice of keys continuously
        let sw = Arc::clone(&s);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let writer = std::thread::spawn(move || {
            // bounded: 12 rounds x 20 keys, small pauses so the packer can
            // interleave (the race window is snapshot-vs-supersede)
            for r in 0..12u64 {
                for i in 0..20u64 {
                    let _ = sw.write_chunk(i, &unique_payload(i as i32, 910 + r), false);
                }
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            stop2.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        // packer: dead-ratio compaction waves on the main thread
        for _ in 0..60 {
            s.request_pack();
            for _ in 0..4 {
                s.compact_step();
            }
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        s.sync();
        s.seal();
        // nothing may be lost, and every survivor must be valid NBT
        for i in 0..80u64 {
            let got = s
                .read_chunk(i)
                .unwrap_or_else(|| panic!("chunk {i} lost after concurrent supersede+pack"));
            assert!(
                fastnbt::from_bytes::<Value>(&got).is_ok(),
                "chunk {i} unreadable after concurrent supersede+pack"
            );
        }
    }

    #[test]
    fn dict_gc_keeps_files_inline_tails_readable() {
        // Regression for the bigworld-survival 11,819-missing loss: gc_dicts
        // used to DELETE dictionary files. Kind-2 recipe inline tails (raw
        // tail < tail_blob_min) are compressed on the hot tier WITH the
        // then-current dictionary version, and that reference lives in the
        // RECIPE — invisible to the blobs-map-only GC accounting. Deleting
        // dict-vN.bin made every such chunk permanently unreadable.
        // Scenario: train v1 -> write 60 all-unique-section chunks + rewrite
        // 40 (current tails carry dict v1; rewrites strand dead blobs so the
        // dead-ratio compaction fires) -> train v2 -> drain (drop_seg re-tiers
        // v1 blobs to plain slabs / v2 colds; gc sees no live blob on v1).
        // The FILE must survive; reads must succeed via lazy disk reload.
        let dir = temp_dir("dict-gc-tails");
        let cfg = Cfg { dict_train: 16, compact_min: 128 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let mk = |i: u64, salt: u64| unique_payload(i as i32, salt);
        // warm-up: populate dict samples, train v1
        for i in 0..4u64 {
            s.write_chunk(9000 + i, &mk(9000 + i, 50), false).unwrap();
        }
        assert!(s.train_dict_if_needed(), "dict v1 must train");
        // batch: written while cur_dict = v1 -> inline tails carry dict v1
        for i in 0..60u64 {
            s.write_chunk(i, &mk(i, 0), false).unwrap();
        }
        // rewrite 40 with different content (still cur_dict = v1): old
        // section blobs die -> dead-ratio compaction candidate
        for i in 0..40u64 {
            s.write_chunk(i, &mk(i, 1), false).unwrap();
        }
        // more samples -> train v2 (cur_dict = v2 from here on)
        for i in 0..4u64 {
            s.write_chunk(9100 + i, &mk(9100 + i, 51), false).unwrap();
        }
        assert!(s.train_dict_if_needed(), "dict v2 must train");
        // drain: dead-ratio drop_seg compaction re-tiers the v1 blobs;
        // pack_segment's gc_dicts then sees no live blob on v1
        s.sync();
        s.seal();
        s.request_pack();
        loop {
            if !s.compact_step() {
                break;
            }
        }
        // the dict FILE survives (old code deleted it)
        let d1 = dir.join("dicts").join("dict-1.bin");
        assert!(d1.exists(), "dict-1.bin must never be deleted");
        // every chunk readable, incl. current inline tails carrying dict v1
        // (lazy disk reload)
        for i in 0..60u64 {
            let want = if i < 40 { mk(i, 1) } else { mk(i, 0) };
            let got = s
                .read_chunk(i)
                .unwrap_or_else(|| panic!("chunk {i} unreadable after dict gc"));
            assert!(semantic(&got, &want), "chunk {i} drifted");
        }
    }

    #[test]
    fn dict_close_prune_unreferenced_file_gone_and_reopen_decodes() {
        // v0.9.107 archive flow: a store whose recipes carry NO inline-tail
        // dict references (all tails clear tail_blob_min -> blob path) pays
        // the dict FILE in the shipped container forever. The close-time
        // prune must remove it (measured 18.6 KB of a 289.6 KB Tectonic
        // drain), and every read must still decode after reopen (blob
        // tails are cold-tier dict-free; the hot tier falls back to
        // dict-less zstd and re-trains on demand).
        let dir = temp_dir("dict-close-prune");
        let cfg = Cfg { dict_train: 8, ..bench_cfg() };
        let mk = |i: u64, salt: u64| {
            // unique_payload's tail stays under tail_blob_min (inline path,
            // dict 0 pre-training); the padding list pushes the tail over
            // 512 B so every chunk rides the blob path (no dict reference).
            let mut p = unique_payload(i as i32, salt);
            let mut root: Value = fastnbt::from_bytes(&p).unwrap();
            if let Value::Compound(m) = &mut root {
                let pad: Vec<Value> = (0..40)
                    .map(|k| Value::String(format!("pad-{salt}-{k:04}-{}", "x".repeat(24))))
                    .collect();
                m.insert("Padding".to_string(), Value::List(pad));
            }
            fastnbt::to_bytes(&root).unwrap()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        // pre-dict warm-up: inline tails carry dict 0 (plain zstd) — no refs
        for i in 0..8u64 {
            s.write_chunk(100 + i, &unique_payload(100 + i as i32, 50), false).unwrap();
        }
        assert!(s.train_dict_if_needed(), "dict v1 must train");
        for i in 0..40u64 {
            s.write_chunk(i, &mk(i, 0), false).unwrap();
        }
        s.sync();
        s.seal();
        s.request_pack();
        for _ in 0..8 {
            while s.compact_step() {}
        }
        s.sync();
        let census = s.tail_census_json();
        assert!(
            census.contains(r#""dict_use":{}"#),
            "fat-tail chunks must not reference any dict version: {census}"
        );
        drop(s);
        assert!(
            !dir.join("dicts").join("dict-1.bin").exists(),
            "the unreferenced dict file must leave the shipped container"
        );
        // reopen: every read decodes, invariants hold
        let s2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for i in 0..40u64 {
            let got = s2
                .read_chunk(i)
                .unwrap_or_else(|| panic!("chunk {i} lost after dict prune"));
            assert!(semantic(&got, &mk(i, 0)), "chunk {i} drifted after dict prune");
        }
        assert_eq!(s2.slab_invariant_scan().len(), 0, "invariants hold post-prune");
        drop(s2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dict_refs_pin_file_until_last_inline_retires() {
        // v0.9.107 refcount lifecycle: inline-tail recipes pin their dict
        // version against gc_dicts (the 11,819-missing loss class, now
        // OBSERVABLE); the last retire releases it; the live store keeps
        // the current version (a concurrent hot write could still mint a
        // reference), and the close-time prune removes it when the store
        // is quiesced. Reopen after the prune decodes everything.
        let dir = temp_dir("dict-refs-pin");
        let cfg = Cfg { dict_train: 8, ..bench_cfg() };
        let fat = |i: u64, salt: u64| {
            let mut p = unique_payload(i as i32, salt);
            let mut root: Value = fastnbt::from_bytes(&p).unwrap();
            if let Value::Compound(m) = &mut root {
                let pad: Vec<Value> = (0..40)
                    .map(|k| Value::String(format!("pad-{salt}-{k:04}-{}", "x".repeat(24))))
                    .collect();
                m.insert("Padding".to_string(), Value::List(pad));
            }
            fastnbt::to_bytes(&root).unwrap()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        for i in 0..8u64 {
            s.write_chunk(100 + i, &unique_payload(100 + i as i32, 50), false).unwrap();
        }
        assert!(s.train_dict_if_needed(), "dict v1 must train");
        // 12 chunks with small tails -> INLINE tails compressed with dict v1
        for i in 0..12u64 {
            s.write_chunk(i, &unique_payload(i as i32, 0), false).unwrap();
        }
        let census = s.tail_census_json();
        assert!(census.contains(r#""v1":12"#), "12 inline recipes must pin v1: {census}");
        s.gc_dicts();
        assert!(
            dir.join("dicts").join("dict-1.bin").exists(),
            "a referenced dict file must survive gc_dicts"
        );
        // rewrite ALL with fat tails: every inline recipe retires -> refs 0
        for i in 0..12u64 {
            s.write_chunk(i, &fat(i, 7), false).unwrap();
        }
        s.sync();
        let census = s.tail_census_json();
        assert!(
            census.contains(r#""dict_use":{}"#),
            "retired inline tails must release v1: {census}"
        );
        // the live store keeps the CURRENT version (v == cur guard)
        s.gc_dicts();
        assert!(
            dir.join("dicts").join("dict-1.bin").exists(),
            "cur_dict stays on disk while the store is live"
        );
        // the close-time prune (quiesced store) removes it
        drop(s);
        assert!(
            !dir.join("dicts").join("dict-1.bin").exists(),
            "close-time prune must remove the unreferenced cur dict"
        );
        // reopen: reads decode, invariants hold
        let s2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for i in 0..12u64 {
            let got = s2
                .read_chunk(i)
                .unwrap_or_else(|| panic!("chunk {i} lost after close prune"));
            assert!(semantic(&got, &fat(i, 7)), "chunk {i} drifted after close prune");
        }
        for i in 0..8u64 {
            assert!(s2.read_chunk(100 + i).is_some(), "warm-up chunk {i} lost");
        }
        assert_eq!(s2.slab_invariant_scan().len(), 0, "invariants hold post-prune");
        drop(s2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_write_skip_and_invalidation() {
        let dir = temp_dir("skip-test");
        let s = Store::open_cfg(&dir, false, Cfg::default()).unwrap();
        let p = chunk_payload(7, 42, 1);
        s.write_chunk(1, &p, false).unwrap();
        // v0.9.31: assert on the PER-STORE counter — the global
        // ST_WRITE_SKIP is shared by every Store in the process, and
        // cargo runs tests in parallel threads, so other tests' identical
        // re-saves bumped it mid-window on CI (left: 81, right: 1).
        let before = s.write_skips.load(Ordering::Relaxed);
        // identical re-save (autosave of an unchanged chunk): skipped
        s.write_chunk(1, &p, false).unwrap();
        assert_eq!(
            s.write_skips.load(Ordering::Relaxed),
            before + 1,
            "identical re-write must hit the skip path"
        );
        assert!(semantic(&s.read_chunk(1).unwrap(), &p));
        // changed content: full path again
        let p2 = chunk_payload(7, 43, 2);
        s.write_chunk(1, &p2, false).unwrap();
        assert_eq!(s.write_skips.load(Ordering::Relaxed), before + 1);
        assert!(semantic(&s.read_chunk(1).unwrap(), &p2));
        // delete invalidates the cache: same content re-writes fully
        s.delete_chunk(1).unwrap();
        assert!(s.read_chunk(1).is_none());
        s.write_chunk(1, &p, false).unwrap();
        assert_eq!(s.write_skips.load(Ordering::Relaxed), before + 1);
        assert!(semantic(&s.read_chunk(1).unwrap(), &p));
    }

    #[test]
    fn write_read_persist_reopen() {
        let dir = temp_dir("persist");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 60;
        let mut payloads = Vec::new();
        for i in 0..n {
            let p = chunk_payload(i - 30, (i * 7) - 30, (i % 5) as u64);
            payloads.push(p.clone());
            st.write_chunk(key(i - 30, (i * 7) - 30), &p, false).unwrap();
        }
        for i in 0..n {
            let got = st.read_chunk(key(i - 30, (i * 7) - 30)).expect("read");
            assert!(semantic(&got, &payloads[i as usize]), "chunk {i} mismatch");
        }
        st.sync();
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), n as usize);
        for i in 0..n {
            let got = st2.read_chunk(key(i - 30, (i * 7) - 30)).expect("read after reopen");
            assert!(semantic(&got, &payloads[i as usize]), "chunk {i} mismatch after reopen");
        }
        let logical: u64 = payloads.iter().map(|p| p.len() as u64).sum();
        let disk = st2.disk_bytes();
        eprintln!("persist: logical {:.1} KB, disk {:.1} KB (ratio {:.2})",
            logical as f64 / 1024.0, disk as f64 / 1024.0, disk as f64 / logical as f64);
        assert!(disk < logical, "container must be smaller than logical payload");
        let _ = fs::remove_dir_all(&dir);
    }

    /// JJThunder-style extreme-height chunk: 131 sections dominated by long
    /// Y-runs of identical uniform sections. Exercises recipe mode 6 (RLE
    /// over the delta-id stream) through write, read, reopen-scan and read.
    #[test]
    fn recipe_mode6_rle_tall_chunk_roundtrip() {
        let dir = temp_dir("mode6");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();

        let uniform_section = |y: i8, block: &str| -> Value {
            let mut sec: std::collections::HashMap<String, Value> = Default::default();
            sec.insert("Y".to_string(), Value::Byte(y));
            let mut bs: std::collections::HashMap<String, Value> = Default::default();
            bs.insert(
                "palette".to_string(),
                Value::List(vec![Value::String(block.to_string())]),
            );
            sec.insert("block_states".to_string(), Value::Compound(bs));
            Value::Compound(sec)
        };
        let mut root: std::collections::HashMap<String, Value> = Default::default();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        // y -32..-29: stone boundary sections with data; -28..71: air runs
        for y in -32..-28i32 {
            let mut sec: std::collections::HashMap<String, Value> = Default::default();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: std::collections::HashMap<String, Value> = Default::default();
            // unequal counts keep the frequency-canonical palette order equal
            // to the source order, so raw NBT equality holds after decode.
            // Pack at the vanilla-clamped 4-bit width: the decoder normalizes
            // narrow streams back to max(4, bits) — the input must already be
            // in that shape for raw equality.
            let entries: Vec<u8> = (0..4096).map(|i| if i < 1024 { 1u8 } else { 0u8 }).collect();
            bs.insert(
                "palette".to_string(),
                Value::List(vec![
                    Value::String("minecraft:stone".to_string()),
                    Value::String("minecraft:deepslate".to_string()),
                ]),
            );
            bs.insert(
                "data".to_string(),
                Value::LongArray(fastnbt::LongArray::new(crate::chunknbt::pack_nostroddle(
                    &entries, 4,
                ))),
            );
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        for y in -28..100i32 {
            let block = if y < 60 { "minecraft:air" } else { "minecraft:cave_air" };
            sec_list.push(uniform_section(y as i8, block));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        let payload = fastnbt::to_bytes(&Value::Compound(root)).unwrap();

        st.write_chunk(key(9, -9), &payload, false).unwrap();
        let got = st.read_chunk(key(9, -9)).expect("read");
        assert!(semantic(&got, &payload), "mode-6 tall chunk mismatch");
        st.sync();
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), 1, "reopen must scan the mode-6 recipe");
        let got2 = st2.read_chunk(key(9, -9)).expect("read after reopen");
        assert!(semantic(&got2, &payload), "mode-6 tall chunk mismatch after reopen");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_tombstone_compact() {
        let dir = temp_dir("compact");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 30;
        for round in 0..7u64 {
            for i in 0..n {
                let p = chunk_payload(i - 15, i - 15, round * 100 + i as u64);
                st.write_chunk(key(i - 15, i - 15), &p, false).unwrap();
            }
        }
        assert_eq!(st.chunk_count(), n as usize);
        st.sync();
        let mut compacted = false;
        for _ in 0..40 {
            if st.compact_step() {
                compacted = true;
            } else {
                break;
            }
        }
        eprintln!("compact: ran={compacted} disk={:.1} KB", st.disk_bytes() as f64 / 1024.0);
        for i in 0..n {
            let p = chunk_payload(i - 15, i - 15, 6 * 100 + i as u64);
            let got = st.read_chunk(key(i - 15, i - 15)).expect("read post-compact");
            assert!(semantic(&got, &p), "chunk {i} mismatch post-compact");
        }
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), n as usize);
        for i in 0..n {
            let p = chunk_payload(i - 15, i - 15, 6 * 100 + i as u64);
            let got = st2.read_chunk(key(i - 15, i - 15)).expect("read post-compact reopen");
            assert!(semantic(&got, &p), "chunk {i} mismatch post-compact reopen");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// v0.9.111 REGRESSION: the batch virtual credit hid physically-dead
    /// bytes from the dead-ratio. A segment holding LIVE batch records
    /// (virtual live = Σ(8+recipe) far above the physical bytes) plus
    /// superseded hot blobs computed a sub-gate dead ratio (measured 0.229
    /// < the 0.25 gate on an 81%-dead segment — the 192x192 full-dimension
    /// nether import shipped 255,717 B of dead hot blobs, 9.3 B/chunk
    /// instead of the honest 1.9) and the GC stalled every step. The
    /// physical walk must reclaim them: after the pack moves the blobs out
    /// (the exact pack_fallback path that creates the geometry), the
    /// container must SHRINK below its pre-pack weight — pre-fix it GREW
    /// (dead blobs kept + slabs added) — and every chunk must read back.
    #[test]
    fn physical_dead_ratio_reclaims_virtual_credit_stall() {
        let dir = temp_dir("phys-gc");
        let mut cfg = bench_cfg();
        cfg.compact_min = 64 * 1024; // the drain's default gate
        cfg.compact_ratio = 0.25;
        let st = Store::open_cfg(&dir, true, cfg).unwrap();
        // the pregen geometry that bred the stall: a handful of payload
        // shapes shared across THOUSANDS of coordinates (ocean_bare —
        // byte-identical chunks except the coord pair). The section blobs
        // dedup to a few KiB while the batch virtual credit accrues
        // Σ(8+recipe) per chunk — virtual mass ~15x the blob mass, exactly
        // the ratio that held the nether segment at 0.229 < the 0.25 gate.
        let shapes: Vec<Vec<u8>> = (0..8u64)
            .map(|v| chunk_payload(0, 0, v * 1000 + 7))
            .collect();
        let n = 24_000usize;
        let mut want: Vec<(u64, usize)> = Vec::with_capacity(n);
        for i in 0..n {
            let (cx, cz) = ((i % 200) as i32, (i / 200) as i32);
            want.push((key(cx, cz), i % 8));
        }
        for (k, si) in &want {
            st.write_chunk_import(*k, &shapes[*si]).unwrap();
        }
        st.sync();
        st.seal();
        let d0 = st.disk_bytes();
        // the pack pass: pack_fallback moves the hot blobs into slabs in a
        // fresh segment — the old segment is left with live batch records
        // (virtual credit) + dead blob bytes. The physical dead ratio must
        // fire the drop and RECLAIM; the old virtualized ratio stalled
        // (pre-fix post >= pre: dead bytes kept + slabs added).
        st.request_pack();
        for _ in 0..16 {
            if !st.compact_step() {
                break;
            }
        }
        st.sync();
        let d1 = st.disk_bytes();
        eprintln!(
            "phys-gc: pre={d0} post={d1} reclaimed={} ({:.1}%)",
            d0.saturating_sub(d1),
            100.0 * d0.saturating_sub(d1) as f64 / d0.max(1) as f64
        );
        assert!(
            d1 < d0,
            "the pack must reclaim the physically-dead bytes: pre={d0} post={d1}"
        );
        // the CI verify's own contract: compound fields strict, sections
        // palette-permutation-safe (the canonical CSEC re-encode reorders
        // palettes by frequency — semantically neutral); the import path's
        // isLightOn=0 insertion (v0.9.53 light-strip contract) tolerated
        let safe = |a: &[u8], b: &[u8]| -> bool {
            let (Ok(Value::Compound(ma0)), Ok(Value::Compound(mb))) =
                (fastnbt::from_bytes::<Value>(a), fastnbt::from_bytes::<Value>(b))
            else {
                return false;
            };
            let mut ma = ma0.clone();
            ma.remove("isLightOn");
            if ma.len() != mb.len() {
                return false;
            }
            for (k, va) in &ma {
                let Some(vb) = mb.get(k) else { return false };
                if k == "sections" {
                    let (Value::List(la), Value::List(lb)) = (va, vb) else { return false };
                    if la.len() != lb.len() {
                        return false;
                    }
                    for (sa, sb) in la.iter().zip(lb.iter()) {
                        if !chunknbt::sections_semantically_equal(sa, sb) {
                            return false;
                        }
                    }
                } else if va != vb {
                    return false;
                }
            }
            true
        };
        for (k, si) in &want {
            let got = st.read_chunk(*k).expect("read post-gc");
            assert!(safe(&got, &shapes[*si]), "chunk {k:016x} mismatch post-gc");
        }
        drop(st);
        let cfg2 = bench_cfg();
        let st2 = Store::open_cfg(&dir, true, cfg2).unwrap();
        assert_eq!(st2.chunk_count(), n);
        for (k, si) in &want {
            let got = st2.read_chunk(*k).expect("read post-gc reopen");
            assert!(safe(&got, &shapes[*si]), "chunk {k:016x} mismatch post-gc reopen",);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_and_dedup() {
        let dir = temp_dir("dedup");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let p = chunk_payload(1, 1, 9);
        for i in 0..50 {
            st.write_chunk(key(i, 0), &p, true).unwrap();
        }
        assert_eq!(st.chunk_count(), 50);
        let disk_all = st.disk_bytes();
        assert!(disk_all < p.len() as u64 * 25, "identical whole payloads must dedup");
        for i in 0..25 {
            st.delete_chunk(key(i, 0)).unwrap();
        }
        assert_eq!(st.chunk_count(), 25);
        assert!(st.read_chunk(key(30, 0)).is_some());
        assert!(st.read_chunk(key(0, 0)).is_none());
        // v0.9.74: sync is the durability point under parallel test load —
        // the batcher + flusher are async by design and this test's
        // contract is delete+dedup correctness across a reopen, not
        // drop-timing (drop durability is pinned by the single-threaded
        // drop_durable_without_sync below)
        st.sync();
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), 25);
        assert!(st2.read_chunk(key(30, 0)).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_durable_without_sync() {
        // v0.9.74: a graceful close with NO explicit sync must be durable —
        // Store::drop drains the batcher (stop -> exited -> inline FIFO
        // commit) and the flusher (flush_writer -> drain). Single-threaded:
        // deterministic, no parallel-load timing.
        let dir = temp_dir("drop-durable");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        s.set_whole_mode();
        let mut payloads = Vec::new();
        for i in 0..40u64 {
            let (cx, cz) = ((i % 8) as i32 - 4, (i / 8) as i32 - 2);
            let p = chunk_payload(cx, cz, i);
            s.write_chunk_fresh(key(cx, cz), &p, true, false).unwrap();
            payloads.push((cx, cz, p));
        }
        drop(s);
        let s2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for (cx, cz, p) in &payloads {
            assert_eq!(
                s2.read_chunk(key(*cx, *cz)).as_deref(),
                Some(p.as_slice()),
                "drop-without-sync read of ({cx},{cz}) must be byte-exact"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recipes_use_id_encoding() {
        let dir = temp_dir("ids");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let p = chunk_payload(3, 4, 1);
        st.write_chunk(key(3, 4), &p, false).unwrap();
        let p2 = chunk_payload(3, 5, 1);
        st.write_chunk(key(3, 5), &p2, false).unwrap();
        // verify id-encoded recipes decode
        let got = st.read_chunk(key(3, 4)).unwrap();
        assert!(semantic(&got, &p));
        let got2 = st.read_chunk(key(3, 5)).unwrap();
        assert!(semantic(&got2, &p2));
        // both chunks share most sections: dedup hits expected
        assert!(st.dedup_hits.load(Ordering::Relaxed) > 0, "sections must dedup");
        // blobs got ids
        assert!(!st.ids.read().is_empty(), "blob ids must be assigned");
        let _ = fs::remove_dir_all(&dir);
    }

    /// v0.9.102: a real region-chunk payload (xPos/zPos Ints at the root —
    /// the Paper shape) at two coordinate keys. The strip removes the
    /// key-verified coordinate pair, so both chunks produce IDENTICAL
    /// recipes (mode 8/10 + shared tail blob); the kind-0x0B batch stores
    /// the body once and both keys decode with their own coords back.
    fn coord_chunk_payload() -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut hm: Map<String, Value> = Map::new();
        let la: Vec<i64> = (0..37).map(|i| 900i64 + i as i64 * 13).collect();
        hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la)));
        root.insert("Heightmaps".to_string(), Value::Compound(hm));
        let mut sec_list = Vec::new();
        for y in 0..6i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            pal.push(Value::String("minecraft:stone".to_string()));
            pal.push(Value::String("minecraft:water".to_string()));
            pal.push(Value::String("minecraft:air".to_string()));
            bs.insert("palette".to_string(), Value::List(pal));
            let data: Vec<i64> = (0..64).map(|i| (i as i64) * 77 + y as i64).collect();
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        root.insert("block_entities".to_string(), Value::List(vec![]));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn posfree_tails_dedup_identical_chunks() {
        let dir = temp_dir("posfree");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        // same terrain, different coordinates: the payloads differ ONLY in
        // xPos/zPos (real Paper region-chunk shape)
        let mk = |cx: i32, cz: i32| {
            let mut root: Value =
                fastnbt::from_bytes::<Value>(&coord_chunk_payload()).unwrap();
            if let Value::Compound(m) = &mut root {
                m.insert("xPos".to_string(), Value::Int(cx));
                m.insert("zPos".to_string(), Value::Int(cz));
            }
            fastnbt::to_bytes(&root).unwrap()
        };
        let p0 = mk(10, 20);
        let p1 = mk(11, 21);
        assert_ne!(p0, p1, "payloads differ in coords only");
        s.write_chunk(key(10, 20), &p0, false).unwrap();
        s.durability_tick();
        let d1 = s.disk_bytes();
        // the marginal cost of an IDENTICAL chunk at a different key: one
        // batch body ref (the recipe is shared) + pointers — nothing else.
        s.write_chunk(key(11, 21), &p1, false).unwrap();
        s.durability_tick();
        let d2 = s.disk_bytes();
        let marginal = d2 - d1;
        assert!(
            marginal < 400,
            "identical chunk must add only a recipe ref: marginal={marginal} B"
        );
        // batch-path reads (kind-0x0B shared body, per-key coords back)
        assert!(semantic(&s.read_chunk(key(10, 20)).unwrap(), &p0));
        assert!(semantic(&s.read_chunk(key(11, 21)).unwrap(), &p1));
        drop(s);
        // reopen: scan rebuilds batch_idx from the dedup record
        let s2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(s2.chunk_count(), 2);
        assert!(semantic(&s2.read_chunk(key(10, 20)).unwrap(), &p0));
        assert!(semantic(&s2.read_chunk(key(11, 21)).unwrap(), &p1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_write_strips_coords_but_keeps_light() {
        // v0.9.109: the LIVE path strips its own key-verified coordinates
        // (identical terrain at different keys shares the tail blob; the
        // read reinserts from the key) while the DERIVED LIGHT stays
        // verbatim (light_strip=false — Paper hands back relit light and
        // the store keeps it; no isLightOn=0 trigger is inserted).
        let dir = temp_dir("live-posfree");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let mk = |cx: i32, cz: i32, salt: i64| {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            root.insert("xPos".to_string(), Value::Int(cx));
            root.insert("zPos".to_string(), Value::Int(cz));
            let mut hm: Map<String, Value> = Map::new();
            let la: Vec<i64> = (0..37).map(|i| 900 + i * 13 + salt).collect();
            hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la)));
            root.insert("Heightmaps".to_string(), Value::Compound(hm));
            let mut sec_list = Vec::new();
            for y in 0..6i32 {
                let mut sec: Map<String, Value> = Map::new();
                sec.insert("Y".to_string(), Value::Byte(y as i8));
                sec.insert("SkyLight".to_string(), Value::ByteArray(fastnbt::ByteArray::new(vec![15i8; 64])));
                sec.insert("BlockLight".to_string(), Value::ByteArray(fastnbt::ByteArray::new(vec![salt as i8; 64])));
                let mut bs: Map<String, Value> = Map::new();
                bs.insert("palette".to_string(), Value::List(vec![
                    Value::String("minecraft:stone".to_string()),
                    Value::String("minecraft:water".to_string()),
                    Value::String("minecraft:air".to_string()),
                ]));
                let data: Vec<i64> = (0..64).map(|i| (i as i64) * 77 + y as i64 + salt).collect();
                bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
                sec.insert("block_states".to_string(), Value::Compound(bs));
                sec_list.push(Value::Compound(sec));
            }
            root.insert("sections".to_string(), Value::List(sec_list));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let p0 = mk(10, 20, 1);
        s.write_chunk(key(10, 20), &p0, false).unwrap();
        // identical terrain one key over: the stripped recipe collapses to
        // the same body — the marginal disk cost is a pointer + key row
        let p1 = mk(11, 21, 1);
        let before = s.disk_bytes();
        s.write_chunk(key(11, 21), &p1, false).unwrap();
        s.durability_tick();
        let marginal = s.disk_bytes() - before;
        assert!(marginal < 400, "live identical terrain must share the body: marginal={marginal} B");
        // reads reinsert coords AND keep the light arrays; no isLightOn
        let got = s.read_chunk(key(10, 20)).unwrap();
        assert!(semantic(&got, &p0), "live roundtrip must be semantically exact");
        let Value::Compound(m) = fastnbt::from_bytes::<Value>(&got).unwrap() else { panic!() };
        assert!(m.contains_key("SkyLight") || m.contains_key("sections"), "light must survive");
        let got1 = s.read_chunk(key(11, 21)).unwrap();
        assert!(semantic(&got1, &p1), "second key roundtrip");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn posfree_mismatched_coords_stay_verbatim() {
        // a payload whose coordinates do NOT match the chunk key must keep
        // them verbatim (the safe side of the exact-shape strip) and read
        // back byte-faithfully.
        let dir = temp_dir("posfree-safe");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let mut root: Value = fastnbt::from_bytes::<Value>(&coord_chunk_payload()).unwrap();
        if let Value::Compound(m) = &mut root {
            m.insert("xPos".to_string(), Value::Int(999));
            m.insert("zPos".to_string(), Value::Int(888));
        }
        let p = fastnbt::to_bytes(&root).unwrap();
        s.write_chunk(key(1, 2), &p, false).unwrap();
        s.durability_tick();
        let got = s.read_chunk(key(1, 2)).unwrap();
        assert!(semantic(&got, &p), "mismatched coords must not be touched");
        let _ = fs::remove_dir_all(&dir);
    }

    /// v0.9.105: a structure-carrying chunk (Structures.starts with the
    /// vanilla chunkX/chunkZ pair). The starts' coords equal the OWNING
    /// chunk's key, so the strip removes them and two identical structures
    /// at different coordinates share ONE recipe body — the run lever for
    /// jigsaw-heavy pregen worlds (villages, ruins, wrecks on shared terrain).
    fn starts_chunk_payload(cx: i32, cz: i32) -> Vec<u8> {
        let mut root: Value = fastnbt::from_bytes::<Value>(&coord_chunk_payload()).unwrap();
        if let Value::Compound(m) = &mut root {
            m.insert("xPos".to_string(), Value::Int(cx));
            m.insert("zPos".to_string(), Value::Int(cz));
            let mut start: Map<String, Value> = Map::new();
            start.insert("id".to_string(), Value::String("minecraft:shipwreck".to_string()));
            start.insert("chunkX".to_string(), Value::Int(cx));
            start.insert("chunkZ".to_string(), Value::Int(cz));
            start.insert("Biome".to_string(), Value::String("minecraft:ocean".to_string()));
            let mut starts: Map<String, Value> = Map::new();
            starts.insert("minecraft:shipwreck".to_string(), Value::Compound(start));
            let mut structs: Map<String, Value> = Map::new();
            structs.insert("starts".to_string(), Value::Compound(starts));
            structs.insert("References".to_string(), Value::Compound(Map::new()));
            m.insert("Structures".to_string(), Value::Compound(structs));
        }
        fastnbt::to_bytes(&root).unwrap()
    }

    #[test]
    fn starts_strip_dedup_identical_structure_chunks() {
        let dir = temp_dir("starts-free");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let p0 = starts_chunk_payload(30, 40);
        let p1 = starts_chunk_payload(31, 41);
        assert_ne!(p0, p1, "payloads differ in coords only (root + starts)");
        s.write_chunk(key(30, 40), &p0, false).unwrap();
        s.durability_tick();
        let d1 = s.disk_bytes();
        s.write_chunk(key(31, 41), &p1, false).unwrap();
        s.durability_tick();
        let marginal = s.disk_bytes() - d1;
        assert!(
            marginal < 400,
            "identical structure chunk must add only a recipe ref: marginal={marginal} B"
        );
        assert!(semantic(&s.read_chunk(key(30, 40)).unwrap(), &p0));
        assert!(semantic(&s.read_chunk(key(31, 41)).unwrap(), &p1));
        drop(s);
        let s2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(s2.chunk_count(), 2);
        assert!(semantic(&s2.read_chunk(key(30, 40)).unwrap(), &p0));
        assert!(semantic(&s2.read_chunk(key(31, 41)).unwrap(), &p1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn starts_mismatched_coords_stay_verbatim() {
        // a start whose chunkX does NOT match the owning key must keep the
        // whole tail verbatim (the safe side of the exact-shape strip).
        let dir = temp_dir("starts-safe");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let mut root: Value = fastnbt::from_bytes::<Value>(&starts_chunk_payload(999, 888)).unwrap();
        // keep the root coords matching the key so the pos strip engages, but
        // the start's coords stay foreign
        if let Value::Compound(m) = &mut root {
            m.insert("xPos".to_string(), Value::Int(1));
            m.insert("zPos".to_string(), Value::Int(2));
            if let Some(Value::Compound(st)) = m.get_mut("Structures") {
                if let Some(Value::Compound(starts)) = st.get_mut("starts") {
                    if let Some(Value::Compound(sc)) = starts.get_mut("minecraft:shipwreck") {
                        sc.insert("chunkX".to_string(), Value::Int(777));
                        sc.insert("chunkZ".to_string(), Value::Int(778));
                    }
                }
            }
        }
        let p = fastnbt::to_bytes(&root).unwrap();
        s.write_chunk(key(1, 2), &p, false).unwrap();
        s.durability_tick();
        let got = s.read_chunk(key(1, 2)).unwrap();
        assert!(semantic(&got, &p), "mismatched start coords must not be touched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_blob_roundtrip_and_dedup() {
        let dir = temp_dir("tail");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        // big heightmap tail (> tail_blob_min compressed) shared across chunks
        let mut base: Map<String, Value> = Map::new();
        base.insert("DataVersion".to_string(), Value::Int(4189));
        let mut hm: Map<String, Value> = Map::new();
        let la: Vec<i64> = (0..37).map(|i| 0x1DEAD_0000i64 + i as i64 * 911).collect();
        hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la.clone())));
        base.insert("Heightmaps".to_string(), Value::Compound(hm.clone()));
        let mut sec: Map<String, Value> = Map::new();
        sec.insert("Y".to_string(), Value::Byte(0));
        let mut bs: Map<String, Value> = Map::new();
        bs.insert("palette".to_string(), Value::List(vec![Value::String("minecraft:stone".into())]));
        sec.insert("block_states".to_string(), Value::Compound(bs));
        base.insert("sections".to_string(), Value::List(vec![Value::Compound(sec.clone())]));
        base.insert(
            "block_entities".to_string(),
            Value::List((0..40).map(|i| {
                let mut be: Map<String, Value> = Map::new();
                be.insert("id".to_string(), Value::String(format!("minecraft:sign_{i}")));
                be.insert("text".to_string(), Value::String("hello world this is a long sign text".into()));
                Value::Compound(be)
            }).collect()),
        );
        let payload = fastnbt::to_bytes(&Value::Compound(base)).unwrap();
        for i in 0..8 {
            st.write_chunk(key(i, 100), &payload, false).unwrap();
        }
        for i in 0..8 {
            let got = st.read_chunk(key(i, 100)).unwrap();
            assert!(semantic(&got, &payload));
        }
        // identical tails dedup: tail blobs shared, container stays small
        let disk = st.disk_bytes();
        assert!(disk < payload.len() as u64 * 3, "identical tails must dedup: disk {disk} vs payload {}", payload.len());
        let _ = fs::remove_dir_all(&dir);
    }

    /// v0.9.119: the map-alias contract through the store — the end pattern
    /// (two identical heightmap pairs, no water / no leaves) aliases within
    /// the tail, rehydrates byte-identical on read (both the join path and
    /// the direct emit), and identical chunks still dedup.
    #[test]
    fn hmap_alias_store_roundtrip_and_dedup() {
        let dir = temp_dir("hmap_alias");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let payload = |seed: u64| -> Vec<u8> {
            let mut base: Map<String, Value> = Map::new();
            base.insert("DataVersion".to_string(), Value::Int(4189));
            let mut hm: Map<String, Value> = Map::new();
            let la: Vec<i64> = {
                let ea: Vec<u8> = (0..256).map(|i| (i % 199 + (seed as usize % 5)) as u8).collect();
                chunknbt::pack_nostroddle(&ea, 9)
            };
            let lb: Vec<i64> = {
                let eb: Vec<u8> = (0..256).map(|i| ((i * 7 + seed as usize) % 239 + 2) as u8).collect();
                chunknbt::pack_nostroddle(&eb, 9)
            };
            hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la.clone())));
            hm.insert("MOTION_BLOCKING_NO_LEAVES".to_string(), Value::LongArray(fastnbt::LongArray::new(la.clone())));
            hm.insert("OCEAN_FLOOR".to_string(), Value::LongArray(fastnbt::LongArray::new(lb.clone())));
            hm.insert("WORLD_SURFACE".to_string(), Value::LongArray(fastnbt::LongArray::new(lb.clone())));
            base.insert("Heightmaps".to_string(), Value::Compound(hm));
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(0));
            let mut bs: Map<String, Value> = Map::new();
            bs.insert("palette".to_string(), Value::List(vec![Value::String("minecraft:stone".into())]));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            base.insert("sections".to_string(), Value::List(vec![Value::Compound(sec)]));
            fastnbt::to_bytes(&Value::Compound(base)).unwrap()
        };
        for i in 0..6u64 {
            st.write_chunk(key(i as i32, 300), &payload(i), false).unwrap();
        }
        // a second pass of the SAME chunks: re-saves must stay identical
        for i in 0..6u64 {
            st.write_chunk(key(i as i32, 300), &payload(i), false).unwrap();
        }
        for i in 0..6u64 {
            let got = st.read_chunk(key(i as i32, 300)).unwrap();
            assert!(semantic(&got, &payload(i)), "chunk {i} must rehydrate semantically");
        }
        let disk = st.disk_bytes();
        assert!(disk < payload(0).len() as u64 * 7, "aliased tails must dedup: disk {disk}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slab_batching_roundtrip_and_reopen() {
        let dir = temp_dir("slab");
        let cfg = Cfg { compact_min: 16 * 1024, compact_ratio: 0.10, dict_train: 400, ..bench_cfg() };
        let st = Store::open_cfg(&dir, true, cfg).unwrap();
        // many small whole-mode payloads (entity-chunk-like)
        let payload = |i: u64| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            root.insert("Position".to_string(), Value::List(vec![
                Value::Int(i as i32), Value::Int(0), Value::Int((i % 97) as i32),
            ]));
            root.insert("Pad".to_string(), Value::String("e".repeat((i % 40 + 120) as usize)));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let n = 400u64;
        for i in 0..n {
            st.write_chunk(key(i as i32, 7), &payload(i), true).unwrap();
        }
        // delete 40% -> dead bytes -> compaction rewrites the rest into slabs
        for i in 0..n {
            if i % 5 < 2 {
                st.delete_chunk(key(i as i32, 7)).unwrap();
            }
        }
        st.sync();
        st.seal();
        let mut compacted = false;
        for _ in 0..50 {
            if st.compact_step() { compacted = true; } else { break; }
        }
        assert!(compacted, "compaction must run");
        // all survivors readable
        let mut live = 0;
        for i in 0..n {
            if i % 5 < 2 { continue; }
            let got = st.read_chunk(key(i as i32, 7)).expect("slab member readable");
            let vb = payload(i);
            let okv = match (fastnbt::from_bytes::<Value>(&got), fastnbt::from_bytes::<Value>(&vb)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if !okv {
                eprintln!("BAD member {i}: state={}", st.debug_blob_state(key(i as i32, 7)));
                panic!("slab member {i} mismatch");
            }
            live += 1;
        }
        assert_eq!(live, (n * 3 / 5) as usize);
        drop(st);
        let st2 = Store::open_cfg(&dir, true, Cfg { compact_min: 16 * 1024, ..bench_cfg() }).unwrap();
        assert_eq!(st2.chunk_count(), (n * 3 / 5) as usize);
        for i in 0..n {
            if i % 5 < 2 { continue; }
            let got = st2.read_chunk(key(i as i32, 7)).expect("slab member readable after reopen");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(&payload(i)).unwrap();
            assert_eq!(va, vb, "slab member {i} mismatch after reopen");
        }
        eprintln!("slab: disk {:.1} KB for {live} chunks", st2.disk_bytes() as f64 / 1024.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_recipe_modes_still_parse() {
        // mode 0: whole by hash
        let mut id2h = HashMap::new();
        let r0 = Recipe::parse(
            &{
                let mut v = vec![0u8];
                v.extend_from_slice(&1u64.to_le_bytes());
                v.extend_from_slice(&2u64.to_le_bytes());
                v
            },
            &id2h,
            &[],
        )
        .unwrap();
        assert_eq!(r0.whole, Some(((1u128) << 64) | 2));
        // mode 2 with ids resolved
        id2h.insert(7u32, 0xABu128);
        let mut v = vec![2u8, 1u8];
        put_u64(&mut v, zigzag(7i64));
        v.push(0u8); // tail none
        let r2 = Recipe::parse(&v, &id2h, &[]).unwrap();
        assert_eq!(r2.sections, vec![0xABu128]);
        // mode 2 with delta encoding: id 7 then id 9
        id2h.insert(9u32, 0xBCu128);
        let mut v = vec![2u8, 2u8];
        put_u64(&mut v, zigzag(7i64));
        put_u64(&mut v, zigzag(2i64));
        v.push(0u8);
        let r2 = Recipe::parse(&v, &id2h, &[]).unwrap();
        assert_eq!(r2.sections.len(), 2);
        // mode 3: whole by id
        let mut v = vec![3u8];
        put_u64(&mut v, 7);
        let r3 = Recipe::parse(&v, &id2h, &[]).unwrap();
        assert_eq!(r3.whole, Some(0xABu128));
    }

    /// A legacy kind-7 (uncompressed batch) record written by an older
    /// version must still scan, load and rewrite cleanly.
    #[test]
    fn legacy_kind7_batch_still_loads_and_rewrites() {
        let dir2 = temp_dir("k7legacy2");
        let st2 = Store::open_cfg(&dir2, true, bench_cfg()).unwrap();
        let mk = |i: i32| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            root.insert("Position".to_string(), Value::List(vec![
                Value::Int(i), Value::Int(0), Value::Int(i),
            ]));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let p0 = mk(1);
        let p1 = mk(2);
        // materialize the whole-payload blobs the forged recipes reference
        for p in [&p0, &p1] {
            let h = chunknbt::hash_of(p);
            st2.ensure_blob(h, p, false).unwrap();
        }
        // forge a legacy kind-7 record with two mode-0 whole recipes
        let bare = |p: &[u8]| -> Vec<u8> {
            let h = chunknbt::hash_of(p);
            let mut r = vec![0xFFu8, 0u8];
            r.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
            r.extend_from_slice(&(h as u64).to_le_bytes());
            r
        };
        let mut body: Vec<u8> = Vec::new();
        let mut starts: Vec<(u64, usize, usize)> = Vec::new();
        for (kx, p) in [(10i32, &p0), (11, &p1)] {
            let b = bare(p);
            let i = body.len() + 10;
            body.extend_from_slice(&key(kx, 0).to_le_bytes());
            body.extend_from_slice(&(b.len() as u16).to_le_bytes());
            body.extend_from_slice(&b);
            starts.push((key(kx, 0), i, b.len()));
        }
        let mut rec = vec![7u8];
        rec.extend_from_slice(&(starts.len() as u32).to_le_bytes());
        rec.extend_from_slice(&body);
        let (seg, off, _len) = st2.append(&rec).unwrap();
        {
            let mut chunks = st2.chunks.write();
            let base = off + 5;
            for (k, i, l) in &starts {
                chunks.insert(*k, (seg, base + *i as u64, *l as u32));
            }
        }
        st2.sync();
        drop(st2);
        // reopen: scan must index the kind-7 entries; reads resolve
        let st3 = Store::open_cfg(&dir2, true, bench_cfg()).unwrap();
        assert_eq!(st3.chunk_count(), 2, "legacy kind-7 entries must scan");
        for (kx, p) in [(10i32, &p0), (11, &p1)] {
            let got = st3.read_chunk(key(kx, 0)).expect("kind-7 readable");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(p).unwrap();
            assert_eq!(va, vb, "kind-7 payload mismatch");
        }
        // full rewrite must move kind-7 recipes into fresh batches without loss
        st3.sync();
        st3.seal();
        for _ in 0..10 {
            if !st3.compact_step() {
                break;
            }
        }
        for (kx, p) in [(10i32, &p0), (11, &p1)] {
            let got = st3.read_chunk(key(kx, 0)).expect("kind-7 readable after rewrite");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(p).unwrap();
            assert_eq!(va, vb);
        }
        let _ = fs::remove_dir_all(&dir2);
    }

    /// v0.9.135 CONTRACT (kind 0x0E, the lc0 literal coder): a forged
    /// varint-dense batch record carrying the 0x0E kind byte must decode
    /// through BOTH batch decode paths — the live batch_idx pointer
    /// (load_batched) and the reopen scan arm — and resolve whole-hash
    /// recipes to the real payloads. lc is a wire-format part of raw LZMA2:
    /// the record was compressed with the 0xFB stamp (lc0/lp0/pb0), so the
    /// decode MUST route to lzma2_decompress_lc0 or the stream misdecodes
    /// from the first literal. Old kinds (0x0B/0x0C/0x0D) stay untouched.
    #[test]
    fn batch_lc0_kind_roundtrip_and_reopen() {
        let dir = temp_dir("lc0");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let mk = |i: i32| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            root.insert("Position".to_string(), Value::List(vec![
                Value::Int(i), Value::Int(0), Value::Int(i),
            ]));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let p0 = mk(1);
        let p1 = mk(2);
        for p in [&p0, &p1] {
            let h = chunknbt::hash_of(p);
            st.ensure_blob(h, p, false).unwrap();
        }
        let bare = |p: &[u8]| -> Vec<u8> {
            let h = chunknbt::hash_of(p);
            let mut r = vec![0xFFu8, 0u8];
            r.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
            r.extend_from_slice(&(h as u64).to_le_bytes());
            r
        };
        // the varint-dense stream (the 0x0C family layout 0x0E declares):
        // [varint key0][varint key-delta]x(n-1) ++ [varint idx]x n ++
        // [u16 len]x m ++ concat(unique bodies), keys key-sorted
        let keys = [key(10, 0), key(11, 0)];
        let bodies: Vec<Vec<u8>> = vec![bare(&p0), bare(&p1)];
        let mut stream: Vec<u8> = Vec::new();
        let mut prev = 0u64;
        for (i, k) in keys.iter().enumerate() {
            let v = if i == 0 { *k } else { k.wrapping_sub(prev) };
            put_u64(&mut stream, v);
            prev = *k;
        }
        for i in 0..keys.len() as u64 {
            put_u64(&mut stream, i); // identity idx: body i per key
        }
        for b in &bodies {
            stream.extend_from_slice(&(b.len() as u16).to_le_bytes());
        }
        let mut soffs = Vec::with_capacity(bodies.len());
        let mut so = stream.len();
        for b in &bodies {
            soffs.push(so);
            so += b.len();
        }
        for b in &bodies {
            stream.extend_from_slice(b);
        }
        // mint the 0x0E record through the 0xFB stamp (lc0 literal coder)
        let (stamp, comp) = lzma2_compress_as(&stream, SLAB_CODEC_LZMA2_LC0)
            .expect("lc0 encode must succeed");
        assert_eq!(stamp, SLAB_CODEC_LZMA2_LC0);
        let mut rec = vec![BATCH_KIND_LZ_LC0];
        rec.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        rec.extend_from_slice(&(bodies.len() as u32).to_le_bytes());
        rec.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        rec.extend_from_slice(&(stream.len() as u32).to_le_bytes());
        rec.extend_from_slice(&comp);
        let (seg, off, _len) = st.append(&rec).unwrap();
        let base = off; // append returns the BODY offset (framing already stripped)
        {
            let mut chunks = st.chunks.write();
            let mut bidx = st.batch_idx.lock();
            for (i, k) in keys.iter().enumerate() {
                chunks.insert(*k, (seg, base, BATCHED));
                bidx.insert(
                    *k,
                    (base, soffs[i] as u32, bodies[i].len() as u32),
                );
            }
        }
        // LIVE path: batch_idx -> load_batched -> lc0 decode -> parse -> blob
        for (i, k) in keys.iter().enumerate() {
            let p = if i == 0 { &p0 } else { &p1 };
            let got = st.read_chunk(*k).expect("0x0E record readable live");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(p).unwrap();
            assert_eq!(va, vb, "0x0E payload mismatch live");
        }
        st.sync();
        drop(st);
        // REOPEN path: the scan arm walks the 0x0E record, rebuilds
        // batch_idx and the reads resolve through the same lc0 decode.
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), 2, "0x0E entries must scan");
        for (i, k) in keys.iter().enumerate() {
            let p = if i == 0 { &p0 } else { &p1 };
            let got = st2.read_chunk(*k).expect("0x0E readable after reopen");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(p).unwrap();
            assert_eq!(va, vb, "0x0E payload mismatch after reopen");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// v0.9.135 CONTRACT (the mint gate): a varint-dense 0x0C job commits
    /// through the three-way gate {zstd-19, LZ2-lc4 0x0D, LZ2-lc0 0x0E} —
    /// the kind byte on disk must be one of the three, the corresponding
    /// counter must have moved, and the record must decode to the original
    /// stream. Ties prefer the older kind, so the mint stays deterministic.
    #[test]
    fn batch_mint_gate_picks_smallest_and_roundtrips() {
        let dir = temp_dir("mintgate");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        // probe-shaped stream: sorted keys with small deltas (varint-dense
        // key column), identity idx column, dedup'd mode-0 bodies
        let lz_wins0 = BATCH_LZ_WINS.load(Ordering::Relaxed);
        let lc0_wins0 = BATCH_LC0_WINS.load(Ordering::Relaxed);
        let n = 64u64;
        let mut keys = Vec::with_capacity(n as usize);
        let mut uniq: Vec<Vec<u8>> = Vec::new();
        let mut idxs: Vec<u32> = Vec::with_capacity(n as usize);
        let mut seen = std::collections::HashMap::new();
        for i in 0..n {
            let k = key((i as i32) - 32, 3);
            keys.push(k);
            // 3 distinct recipe bodies, dedup'd the way the flush dedups
            let h = chunknbt::hash_of(&i.to_le_bytes());
            let body = {
                let mut r = vec![0xFFu8, 0u8];
                r.extend_from_slice(&((h >> 64) as u64).to_le_bytes());
                r.extend_from_slice(&(h as u64).to_le_bytes());
                r
            };
            let ix = match seen.get(&h) {
                Some(&ix) => ix,
                None => {
                    let ix = uniq.len() as u32;
                    uniq.push(body);
                    seen.insert(h, ix);
                    ix
                }
            };
            idxs.push(ix);
        }
        let mut stream: Vec<u8> = Vec::new();
        let mut prev = 0u64;
        for (i, k) in keys.iter().enumerate() {
            let v = if i == 0 { *k } else { k.wrapping_sub(prev) };
            put_u64(&mut stream, v);
            prev = *k;
        }
        for ix in &idxs {
            put_u64(&mut stream, *ix as u64);
        }
        for b in &uniq {
            stream.extend_from_slice(&(b.len() as u16).to_le_bytes());
        }
        let mut starts = Vec::with_capacity(uniq.len());
        let mut so = stream.len();
        for b in &uniq {
            starts.push(so as u32);
            so += b.len();
            stream.extend_from_slice(b);
        }
        let mut arcs: Vec<Arc<Vec<u8>>> = Vec::with_capacity(n as usize);
        {
            // seed the pending batch: commit_batch_job re-points only keys
            // whose pending entry still matches the job's snapshot
            let mut b = st.recipe_batch.lock();
            for (i, k) in keys.iter().enumerate() {
                let arc = std::sync::Arc::new(uniq[idxs[i] as usize].clone());
                let ix = b.entries.len();
                b.index.insert(*k, ix);
                b.entries.push((*k, arc.clone()));
                b.bytes += 10 + arc.len();
                arcs.push(arc);
            }
        }
        let job = BatchJob {
            keys,
            arcs,
            starts,
            m: uniq.len() as u32,
            stream: std::sync::Arc::new(stream.clone()),
            kind: 0x0C,
        };
        st.commit_batch_job(&job).unwrap();
        // the record that landed: read its kind byte straight off the wire
        let (seg, off, _len) = st.chunks.read().get(&key(-32, 3)).copied().unwrap();
        assert_eq!(_len, BATCHED, "committed keys point at the batch record");
        let kb = st.seg_read_body(seg, off, 1).unwrap()[0];
        assert!(
            matches!(kb, 0x0B..=0x0E),
            "mint gate must pick one of the batch kinds, got {kb:#x}"
        );
        match kb {
            0x0D => assert!(BATCH_LZ_WINS.load(Ordering::Relaxed) > lz_wins0, "0x0D win counted"),
            0x0E => assert!(
                BATCH_LC0_WINS.load(Ordering::Relaxed) > lc0_wins0,
                "0x0E win counted"
            ),
            _ => {}
        }
        // the committed record decodes back to the exact stream bytes via
        // the kind-routed decompress
        let hdr = st.seg_read_body(seg, off, 17).unwrap();
        let cl = u32::from_le_bytes(hdr[9..13].try_into().unwrap()) as usize;
        let raw_total = u32::from_le_bytes(hdr[13..17].try_into().unwrap()) as usize;
        let data = st.seg_read_body(seg, off + 17, cl).unwrap();
        let bdec = if kb == BATCH_KIND_LZ {
            SLAB_CODEC_LZMA2_TUNE
        } else if kb == BATCH_KIND_LZ_LC0 {
            SLAB_CODEC_LZMA2_LC0
        } else {
            0
        };
        let raw = st.decompress(bdec, &data, raw_total as u32).unwrap();
        assert_eq!(raw, stream, "the minted record roundtrips byte-exact");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Full pack rewrite under delete pressure: every survivor must stay
    /// byte-identical across batch re-batching, segment drops and reopen.
    /// (Companion to the batch_idx stale-removal guard in pack_segment:
    /// an in-loop flush_recipe_batch must never retire freshly-created
    /// index entries — caught on the real JJThunder corpus, see the
    /// `bo == off` location check.)
    #[test]
    fn batch_rewrite_under_flush_pressure() {
        let dir = temp_dir("k9pressure");
        let cfg = Cfg { compact_min: 64 * 1024, compact_ratio: 0.10, ..bench_cfg() };
        let st = Store::open_cfg(&dir, true, cfg).unwrap();
        // region-style payload: many sections (shared between chunks) + a
        // small unique tail -> mode-2 recipes with sizable bare bodies
        let payload = |i: u64| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            let mut sec_list = Vec::new();
            for y in 0..132i32 {
                let mut sec: Map<String, Value> = Map::new();
                sec.insert("Y".to_string(), Value::Byte(y as i8));
                // sections repeat across chunks so ids dedup and deltas stay tiny
                let mut bs: Map<String, Value> = Map::new();
                bs.insert("palette".to_string(), Value::List(vec![
                    Value::String(format!("minecraft:stone_{}", (i + y as u64) % 8)),
                ]));
                bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(vec![7i64; 37])));
                sec.insert("block_states".to_string(), Value::Compound(bs));
                sec_list.push(Value::Compound(sec));
            }
            root.insert("sections".to_string(), Value::List(sec_list));
            root.insert("Heightmaps".to_string(), Value::Compound({
                let mut hm: Map<String, Value> = Map::new();
                hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(vec![i as i64; 40])));
                hm
            }));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let n = 4000u64;
        for i in 0..n {
            st.write_chunk(key(i as i32, 3), &payload(i), false).unwrap();
        }
        // delete 40% -> dead bytes -> full rewrites; survivors must survive
        for i in 0..n {
            if i % 5 < 2 {
                st.delete_chunk(key(i as i32, 3)).unwrap();
            }
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            if !st.compact_step() {
                break;
            }
        }
        let mut live = 0;
        for i in 0..n {
            if i % 5 < 2 {
                continue;
            }
            let got = st.read_chunk(key(i as i32, 3)).expect("survivor readable after pack rewrite");
            let va: Value = fastnbt::from_bytes(&got).unwrap();
            let vb: Value = fastnbt::from_bytes(&payload(i)).unwrap();
            assert_eq!(va, vb, "chunk {i} mismatch after pack rewrite");
            live += 1;
        }
        assert_eq!(live, (n * 3 / 5) as usize);
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        assert_eq!(st2.chunk_count(), (n * 3 / 5) as usize);
        for i in 0..n {
            if i % 5 < 2 {
                continue;
            }
            st2.read_chunk(key(i as i32, 3)).expect("survivor readable after reopen");
        }
        let _ = fs::remove_dir_all(&dir);
    }
// v0.9.30: the dictionary-training pool must be arrival-order independent.
// The pre-0.9.30 pool truncated to the FIRST dict_train arrivals, so which
// payloads fs::read_dir coughed up first decided dictionary quality (a
// sandbox recycle flipped the JJ corpus between 2239 B and ~100 KB dicts).
// The bucket reservoir keys on content, so the SAME sample set fed in any
// order must train byte-identical dictionaries.
#[test]
fn dict_training_is_arrival_order_independent() {
    let base = temp_dir("dict-order");
    let cfg = Cfg { dict_train: 16, ..bench_cfg() };
    // 24 distinct >=2 KiB payloads; the store's dict_sample gate refuses
    // raws < 2048 B, so make the section payloads comfortably above it
    let mut samples: Vec<Vec<u8>> = (0..24u64)
        .map(|i| {
            let mut p = unique_payload(i as i32, 1000 + i);
            while p.len() < 4096 {
                p.extend_from_slice(&(i as u64).to_le_bytes());
            }
            p
        })
        .collect();
    let mk = |order_shift: u64| -> Vec<u8> {
        let dir = base.join(format!("s{order_shift}"));
        let s = Store::open_cfg(&dir, true, cfg.clone()).unwrap();
        // feed in different rotations: same SET, different arrival order
        let n = samples.len();
        for i in 0..n {
            let j = ((i as u64 + order_shift) % n as u64) as usize;
            s.dict_sample(&samples[j]);
        }
        assert!(s.train_dict_if_needed(), "must train");
        let (v, d) = s.current_dict().unwrap();
        assert_eq!(v, 1);
        d.as_ref().clone()
    };
    let a = mk(0);
    let b = mk(7);
    let c = mk(23);
    assert!(!a.is_empty());
    assert_eq!(a, b, "dict bytes must not depend on arrival order (rot7)");
    assert_eq!(a, c, "dict bytes must not depend on arrival order (rot23)");
    // and the set is genuinely diverse: no sample is a duplicate
    samples.dedup();
    assert_eq!(samples.len(), 24);
}
}

#[cfg(test)]
pub(crate) mod glob_slab_test {
    use super::tests::{bench_cfg, semantic, temp_dir};
    use super::*;
    use fastnbt::Value;
    use std::collections::HashMap as Map;
    use std::sync::{Mutex as StdMutex, MutexGuard as StdMutexGuard};

    /// set_var/remove_var are process-global: the two GLOB tests must not
    /// run concurrently or one's cleanup pulls the flags from under the
    /// other (observed: glob_slab_count() == 0 flake).
    static GLOB_TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// Shared with chunknbt's GLOB env-var tests (CSAVES_GID_RLE_DIV) —
    /// section_to_glob reads it on the pack path these tests exercise.
    pub(crate) fn tests_glob_lock() -> StdMutexGuard<'static, ()> {
        GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Dense multi-state section with PROPER vanilla packing (the shared
    /// chunk_payload helper predates the strict packing checks and falls
    /// back to whole-blob storage, which never reaches the slab path).
    /// 20-state palettes sliding over a 200-state pool: per-section palettes
    /// differ (canonical streams do not align cross-section), the content is
    /// strata-like so the GLOB gid streams do.
    fn glob_chunk_payload(i: usize) -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            for k in 0..20usize {
                let mut c: Map<String, Value> = Map::new();
                let id = (i * 7 + y as usize * 3 + k) % 200;
                c.insert("Name".to_string(), Value::String(format!("minecraft:st_{id}")));
                let mut props: Map<String, Value> = Map::new();
                props.insert("f".to_string(), Value::String(format!("{}", k % 2)));
                c.insert("Properties".to_string(), Value::Compound(props));
                pal.push(Value::Compound(c));
            }
            bs.insert("palette".to_string(), Value::List(pal));
            // strata voxels: bands by (x+z+y) with speckle — structured, so
            // gid streams align across sections while canonical indices do not
            let mut vox = [0u8; 4096];
            for x in 0..16usize {
                for z in 0..16usize {
                    for yy in 0..16usize {
                        let band = ((x + z + yy) / 4 + i + y as usize) % 20;
                        let speck = (x * 31 + z * 17 + yy * 7 + i) % 19 == 0;
                        vox[x * 256 + z * 16 + yy] = if speck { (band + 5) % 20 } else { band } as u8;
                    }
                }
            }
            // vanilla width for a 20-state palette: ceil(log2(20)) = 5 bits
            let vbits = ((20u32 - 1).ilog2() + 1).max(4);
            let data = chunknbt::dense_to_nostroddle(&vox, 4096, 8, vbits);
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    /// 16-distinct-state chunk (v0.9.118): every section's registry mapping
    /// tops at gid <= 15, so the whole group is narrow-eligible — the T
    /// stream packs every raw winner at 4 bits (gform 26).
    fn glob_chunk_payload_narrow(i: usize) -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            for k in 0..16usize {
                let mut c: Map<String, Value> = Map::new();
                let id = (i * 5 + y as usize * 2 + k) % 16;
                c.insert("Name".to_string(), Value::String(format!("minecraft:nst_{id}")));
                // props derive from the STATE id (not the palette position):
                // one (name, props) pair per distinct block, so the registry
                // holds exactly 16 states and every member's gids stay 0..15
                let mut props: Map<String, Value> = Map::new();
                props.insert("f".to_string(), Value::String(format!("{}", id % 2)));
                c.insert("Properties".to_string(), Value::Compound(props));
                pal.push(Value::Compound(c));
            }
            bs.insert("palette".to_string(), Value::List(pal));
            let mut vox = [0u8; 4096];
            for x in 0..16usize {
                for z in 0..16usize {
                    for yy in 0..16usize {
                        let band = ((x + z + yy) / 4 + i + y as usize) % 16;
                        let speck = (x * 31 + z * 17 + yy * 7 + i) % 23 == 0;
                        vox[x * 256 + z * 16 + yy] = if speck { (band + 7) % 16 } else { band } as u8;
                    }
                }
            }
            // vanilla width for a 16-state palette: 4 bits
            let vbits = ((16u32 - 1).ilog2() + 1).max(4);
            let data = chunknbt::dense_to_nostroddle(&vox, 4096, 8, vbits);
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    /// Chunk-level SEMANTIC comparator: sections compared with
    /// sections_semantically_equal (palette-permutation and unused-state
    /// tolerant — the GLOB rebuild drops unused palette entries), every
    /// other root key exactly.
    pub(crate) fn chunk_semantic_glob(a: &[u8], b: &[u8]) -> bool {
        let (Ok(va), Ok(vb)) = (
            fastnbt::from_bytes::<Value>(a),
            fastnbt::from_bytes::<Value>(b),
        ) else {
            return false;
        };
        let (Value::Compound(ma), Value::Compound(mb)) = (&va, &vb) else {
            return va == vb;
        };
        if ma.len() != mb.len() {
            return false;
        }
        for (k, v) in ma {
            let Some(w) = mb.get(k) else { return false };
            if k == "sections" {
                let (Value::List(sa), Value::List(sb)) = (v, w) else { return false };
                if sa.len() != sb.len() {
                    return false;
                }
                for (s1, s2) in sa.iter().zip(sb.iter()) {
                    if !chunknbt::sections_semantically_equal(s1, s2) {
                        return false;
                    }
                }
            } else if v != w {
                return false;
            }
        }
        true
    }

    #[test]
    fn glob_slab_roundtrip_and_reopen() {
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Integration for the 0xCB GLOB slab form under CSAVES_FORCE_GLOB=1:
        // the pack stores glob slabs, reads convert members back to
        // canonical CSEC (byte-semantically equal), and scan rebuilds the
        // blob map from the 13-byte glob slab header on reopen. The natural
        // size heuristic is gated by the real-corpus CI benches (synthetic
        // payloads cannot reproduce vanilla terrain's palette-diversity
        // statistics where the glob form measured x2.16).
        // v0.9.35: CSAVES_GLOB defaults to enabled (glob_enabled rejects
        // only the explicit "0"), so no env write is needed here — the old
        // set_var("1")/remove_var pair was a semantic no-op AND a
        // setenv/getenv UB source against parallel tests.
        set_force_glob_for_tests(Some(true));
        let dir = temp_dir("glob-slab");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 120usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(glob_chunk_payload).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        assert!(
            Store::glob_slab_count() > 0,
            "no GLOB slabs were produced under CSAVES_FORCE_GLOB=1"
        );
        for (i, p) in payloads.iter().enumerate() {
            let got = st.read_chunk(i as u64).unwrap_or_else(|| panic!("chunk {i} unreadable post-pack"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong post-pack");
        }
        // reopen: scan must rebuild the blob map from glob slabs
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong post-reopen");
        }
        // the registry must be persisted alongside the glob slabs
        assert!(dir.join("states-1.bin").exists(), "states-1.bin missing");
        set_force_glob_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_dead_entry_class_goes_hashless() {
        // v0.9.114: the FORMER divergent class. The sliding-window payload
        // (glob_chunk_payload) carries dead palette entries — under the
        // v0.9.113 canonical form the reconstruction was byte-DIFFERENT
        // (0/144 in glob_stable_probe) and the group kept the hashed wire.
        // The write-time dead-entry drop aligns the canonical form with the
        // rebuild, so the SAME content now passes the stability gate and
        // mints the HASHLESS family (0xF7/0xF6/0xF5) — no hybrid stamps, no
        // hash column, derivation closed, invariant scan clean.
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        let dir = temp_dir("glob-dead-entry-hashless");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 24usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(glob_chunk_payload).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        let stamps: Vec<u8> = st
            .blobs
            .read()
            .values()
            .filter(|l| l.slab)
            .map(|l| l.dict_id)
            .collect();
        assert!(
            Store::glob_slab_count() > 0,
            "no GLOB slabs were produced under CSAVES_FORCE_GLOB=1"
        );
        assert!(
            stamps.iter().any(|d| [
                SLAB_CODEC_LZMA2_GNH,
                SLAB_CODEC_LZMA2_GMT_NH,
                SLAB_CODEC_ZSTD_GNH
            ]
            .contains(d)),
            "the dead-entry class must mint the HASHLESS glob family, stamps={stamps:?}"
        );
        assert!(
            !stamps.iter().any(|d| [
                SLAB_CODEC_LZMA2_TUNE,
                SLAB_CODEC_LZMA2_MT,
                SLAB_CODEC_LZMA2_HYB,
                SLAB_CODEC_LZMA2_MT_HYB
            ]
            .contains(d)),
            "the dead-entry class kept a hash column, stamps={stamps:?}"
        );
        // the derivation must close: every glob member passes the scan-side
        // identity recompute (no drift, no kept hashes)
        let gate = st.glob_hashless_gate_json();
        assert!(
            gate.contains("\"fail_drift\":0")
                && gate.contains("\"fail_reconstruct\":0"),
            "gate census must show zero drift on the dead-entry class: {gate}"
        );
        assert!(
            st.slab_invariant_scan().is_empty(),
            "invariant scan must stay clean on the hashless wire"
        );
        for (i, p) in payloads.iter().enumerate() {
            let got = st
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong");
        }
        set_force_glob_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The BYTE-EXACT class (glob_stable_probe variant 1: 144/144): the
    /// palette order equals the voxel first-reference order, so the glob
    /// reconstruction + canonical re-encode reproduce the stored member bit
    /// for bit and the scan re-derives the write-time identity.
    fn glob_chunk_payload_ordered(i: usize) -> Vec<u8> {
        use chunknbt::dense_to_nostroddle;
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            for k in 0..20usize {
                let mut c: Map<String, Value> = Map::new();
                let id = (i * 7 + y as usize * 3 + k) % 200;
                c.insert("Name".to_string(), Value::String(format!("minecraft:st_{id}")));
                let mut props: Map<String, Value> = Map::new();
                props.insert("f".to_string(), Value::String(format!("{}", k % 2)));
                c.insert("Properties".to_string(), Value::Compound(props));
                pal.push(Value::Compound(c));
            }
            bs.insert("palette".to_string(), Value::List(pal));
            // voxel t references state t%20 IN THE LINEAR ORDER: the k-th
            // distinct state the conversion's first-reference scan discovers
            // is exactly palette entry k — the reconstruction's rebuilt
            // palette order matches the original
            let mut vox = [0u8; 4096];
            for (t, v) in vox.iter_mut().enumerate() {
                *v = (t % 20) as u8;
            }
            let vbits = ((20u32 - 1).ilog2() + 1).max(4);
            let data = dense_to_nostroddle(&vox, 4096, 8, vbits);
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn glob_hashless_gated_stable_class_mints_and_survives_reopen() {
        // v0.9.97: the other half of the gate. The first-reference-ordered
        // payload class reconstructs BYTE-EXACTLY, so the whole group passes
        // the recompute check and the glob slab drops its hash column
        // (0xF7/0xF6/0xF5 family). End to end: mint -> reopen (scan
        // recomputes identities through the persistent registry) ->
        // invariant scan empty -> semantic reads -> a NEW chunk whose
        // sections equal a stored one dedups against the SCAN-rebuilt
        // identities (zero blob growth — the exact hole 0.9.95 retired the
        // family for).
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        let dir = temp_dir("glob-gated-stable");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 24usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(glob_chunk_payload_ordered).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        let stamps: Vec<u8> = st
            .blobs
            .read()
            .values()
            .filter(|l| l.slab)
            .map(|l| l.dict_id)
            .collect();
        assert!(
            stamps
                .iter()
                .any(|d| [SLAB_CODEC_LZMA2_GNH, SLAB_CODEC_LZMA2_GMT_NH, SLAB_CODEC_ZSTD_GNH]
                    .contains(d)),
            "the byte-exact class must mint the hashless family, stamps={stamps:?}"
        );
        drop(st);
        // reopen: the scan rebuilds identities WITHOUT the hash column
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let v = st2.slab_invariant_scan();
        assert!(
            v.is_empty(),
            "scan identities must equal the write-time keys on the hashless wire: {v:?}"
        );
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong post-reopen");
        }
        // dedup through the reopened, hashless identities: a fresh chunk key
        // whose sections equal chunk 0's must hit the existing members
        let before = st2.blobs.read().len();
        st2.write_chunk(99_999u64, &payloads[0], false).unwrap();
        st2.sync();
        let after = st2.blobs.read().len();
        assert_eq!(
            before, after,
            "identity drift after reopen: a same-content write minted new blobs"
        );
        drop(st2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The MIXED class (v0.9.113): half the sections of every chunk come
    /// from the byte-exact ordered generator, half from the divergent
    /// strata generator — the per-member mask must mint the HYBRID stamps
    /// (0xF4/0xF3/0xF2, n-bit bitmap) and the reopen must rebuild every
    /// identity exactly: bitmap-0 rows through the recompute derivation,
    /// bitmap-1 rows through the stored hash. A same-content write after
    /// reopen must dedup against BOTH row classes (the exact hole the
    /// all-or-nothing gate left open: mixed groups rode 0xFC and paid the
    /// full hash column).
    fn glob_chunk_payload_mixed(i: usize) -> Vec<u8> {
        use chunknbt::dense_to_nostroddle;
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            for k in 0..20usize {
                let mut c: Map<String, Value> = Map::new();
                let id = (i * 7 + y as usize * 3 + k) % 200;
                c.insert("Name".to_string(), Value::String(format!("minecraft:st_{id}")));
                let mut props: Map<String, Value> = Map::new();
                props.insert("f".to_string(), Value::String(format!("{}", k % 2)));
                c.insert("Properties".to_string(), Value::Compound(props));
                pal.push(Value::Compound(c));
            }
            bs.insert("palette".to_string(), Value::List(pal));
            let mut vox = [0u8; 4096];
            if y % 2 == 0 {
                // byte-exact class: first-reference order == palette order
                for (t, v) in vox.iter_mut().enumerate() {
                    *v = (t % 20) as u8;
                }
            } else {
                // divergent class: strata bands + speckle
                for x in 0..16usize {
                    for z in 0..16usize {
                        for yy in 0..16usize {
                            let band = ((x + z + yy) / 4 + i + y as usize) % 20;
                            let speck = (x * 31 + z * 17 + yy * 7 + i) % 19 == 0;
                            vox[x * 256 + z * 16 + yy] =
                                if speck { (band + 5) % 20 } else { band } as u8;
                        }
                    }
                }
            }
            let vbits = ((20u32 - 1).ilog2() + 1).max(4);
            let data = dense_to_nostroddle(&vox, 4096, 8, vbits);
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn glob_hybrid_mixed_group_mints_and_survives_reopen() {
        // v0.9.114: the mixed mask mints when the WRITE-TIME canonical form
        // carries dead block entries. The dead-drop knob OFF restores the
        // v0.9.113 canonical form — the old-container simulation: stored
        // bytes carry dead entries, the rebuild drops them, the stability
        // gate fails those members and they keep their 16 B hash column,
        // while the byte-exact ordered members drop theirs. The per-member
        // bitmap carries BOTH row classes through pack, reopen and dedup.
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        chunknbt::set_glob_dead_drop_for_tests(Some(false));
        let dir = temp_dir("glob-hybrid-mixed");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 24usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(glob_chunk_payload_mixed).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        let stamps: Vec<u8> = st
            .blobs
            .read()
            .values()
            .filter(|l| l.slab)
            .map(|l| l.dict_id)
            .collect();
        assert!(
            stamps.iter().any(
                |d| *d == SLAB_CODEC_LZMA2_HYB || *d == SLAB_CODEC_LZMA2_MT_HYB
            ),
            "the mixed class must mint the HYBRID glob family, stamps={stamps:?}"
        );
        assert!(
            !stamps
                .iter()
                .any(|d| [SLAB_CODEC_LZMA2_GNH, SLAB_CODEC_LZMA2_GMT_NH, SLAB_CODEC_ZSTD_GNH]
                    .contains(d)),
            "a mixed group must never mint the fully-hashless family, stamps={stamps:?}"
        );
        // the mask: every hybrid slab carries BOTH row classes (12 divergent
        // + 12 byte-exact members per chunk); the walk reports bitmap-0 rows
        // as hash 0
        let (mut zero, mut kept, mut hybrid_members) = (0u64, 0u64, 0u64);
        for (cls, _stamp, h, _body) in st.slab_members_with_hashes() {
            if cls.starts_with("glob_g") {
                hybrid_members += 1;
                if h == 0 {
                    zero += 1;
                } else {
                    kept += 1;
                }
            }
        }
        assert!(kept > 0, "the divergent members must keep their hashes");
        assert!(zero > 0, "the byte-exact members must drop their hashes");
        assert_eq!(
            kept, zero,
            "the mixed generator halves the mask: kept {kept} vs hashless {zero}"
        );
        drop(st);
        // reopen: scan rebuilds identities — bitmap-0 through the recompute,
        // bitmap-1 through the stored column
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let v = st2.slab_invariant_scan();
        assert!(
            v.is_empty(),
            "scan identities must equal the write-time keys on the hybrid wire: {v:?}"
        );
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong post-reopen");
        }
        // dedup through the reopened hybrid identities: BOTH row classes
        let before = st2.blobs.read().len();
        st2.write_chunk(99_999u64, &payloads[0], false).unwrap();
        st2.sync();
        let after = st2.blobs.read().len();
        assert_eq!(
            before, after,
            "identity drift after reopen: a same-content write minted new blobs"
        );
        drop(st2);
        set_force_glob_for_tests(None);
        chunknbt::set_glob_dead_drop_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_narrow_members_survive_pack_and_reopen() {
        // v0.9.118 narrow gid streams: a group whose every member's registry
        // mapping tops at gid <= 15 packs its raw winners at 4 bits in the T
        // stream (gform 26). The drained container must carry narrow
        // members, every identity must survive reopen through the scan-side
        // derivation (decode narrow -> canonical re-encode), and a
        // same-content write through the reopened store must dedup.
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        let dir = temp_dir("glob-narrow-reopen");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let payloads: Vec<Vec<u8>> = (0..8).map(glob_chunk_payload_narrow).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        let mut narrow_members = 0usize;
        for (cls, _stamp, _h, _body) in st.slab_members_with_hashes() {
            if cls.starts_with("glob_g26") {
                narrow_members += 1;
            }
        }
        assert!(narrow_members > 0, "no narrow member minted after drain");
        st.sync();
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} semantically wrong post-reopen");
        }
        let before = st2.blobs.read().len();
        st2.write_chunk(99_999u64, &payloads[0], false).unwrap();
        st2.sync();
        let after = st2.blobs.read().len();
        assert_eq!(
            before, after,
            "identity drift after reopen: a same-content write minted new blobs"
        );
        drop(st2);
        set_force_glob_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_reconstruction_not_byte_exact() {
        // v0.9.95, v0.9.97 CONTEXT: the hashless-GLOB family (0xF7/0xF6/
        // 0xF5) is minted ONLY for groups whose every converted member
        // passes the pack-side recompute check (see flush_slab_cands stage
        // 3). The scan-side identity recompute needs
        // glob_any_to_section(stored) -> canonical_reencode to reproduce
        // the ORIGINAL canonical member bytes bit for bit.
        // v0.9.114 BOTH SIDES: with the write-time dead-entry drop ON the
        // sliding-palette class reconstructs BYTE-EXACTLY (the canonical
        // form and the rebuild agree — the whole former divergence class is
        // closed); with the knob OFF (the v0.9.113 canonical form, the
        // old-container simulation) the reconstruction is semantically equal
        // and byte-DIFFERENT (canonical 3056 B vs reconstruction 2444 B
        // measured) — the gate refuses those groups, keeping the hashed
        // wire. The divergence class must never silently vanish from the
        // suite.
        // v0.9.118: the test READS the dead-drop knob through the encoder,
        // so it must hold GLOB_TEST_LOCK like every knob-touching test —
        // the 0.9.118 additions shifted the 4-thread schedule enough to
        // expose the race (a concurrent drop-OFF phase made the whole
        // first phase diverge: exact=0 diverged=144 on CI).
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use chunknbt::{SecBytes, Split, StateRegistry};
        let mut reg = StateRegistry::new();
        let mut diverged = 0usize;
        let mut exact = 0usize;
        for i in 0..6usize {
            let payload = glob_chunk_payload(i);
            let Ok(Split::Split { sections, .. }) =
                chunknbt::split(&payload, false, None, true)
            else {
                panic!("split failed");
            };
            for (h, sb) in &sections {
                let csec = match sb {
                    SecBytes::Shared(a) => (**a).clone(),
                    SecBytes::Owned(b) => b.clone(),
                };
                let Some(glob) = chunknbt::section_to_glob(&csec, &mut reg) else {
                    continue; // non-convertible member: not the recompute's job
                };
                let Some(direct) = chunknbt::glob_any_to_section(&glob, &reg) else {
                    panic!("member {h:016x}: reconstruction refused");
                };
                if direct == csec && chunknbt::hash_of(&direct) == *h {
                    exact += 1;
                    continue; // the byte-exact class (drop ON: every convertible member)
                }
                diverged += 1;
                assert_ne!(
                    chunknbt::hash_of(&direct),
                    *h,
                    "member {h:016x}: drifted reconstruction must not collide with the write-time key"
                );
            }
        }
        // drop ON (the shipped default): the former divergent class closed —
        // every convertible member reconstructs byte-exactly
        assert!(
            exact > 0 && diverged == 0,
            "the dead-entry class must reconstruct byte-exactly under the drop: exact={exact} diverged={diverged}"
        );
        // drop OFF (the old-container simulation): the reconstruction is
        // byte-different again — the gate's reason to exist stays pinned.
        // Fresh content (i 6..12): the encode cache keys on the structural
        // hash, which does not know the knob — re-splitting the phase-1
        // payloads would return the phase-1 canonical bytes from the cache.
        chunknbt::set_glob_dead_drop_for_tests(Some(false));
        let mut reg2 = StateRegistry::new();
        let mut diverged_off = 0usize;
        for i in 6..12usize {
            let payload = glob_chunk_payload(i);
            let Ok(Split::Split { sections, .. }) =
                chunknbt::split(&payload, false, None, true)
            else {
                panic!("split failed");
            };
            for (h, sb) in &sections {
                let csec = match sb {
                    SecBytes::Shared(a) => (**a).clone(),
                    SecBytes::Owned(b) => b.clone(),
                };
                let Some(glob) = chunknbt::section_to_glob(&csec, &mut reg2) else {
                    continue;
                };
                let Some(direct) = chunknbt::glob_any_to_section(&glob, &reg2) else {
                    panic!("member {h:016x}: reconstruction refused (knob off)");
                };
                if !(direct == csec && chunknbt::hash_of(&direct) == *h) {
                    diverged_off += 1;
                }
            }
        }
        chunknbt::set_glob_dead_drop_for_tests(None);
        assert!(
            diverged_off > 0,
            "the v0.9.113 canonical form must still diverge under the knob off"
        );
    }

    #[test]
    fn glob_hashless_zstd_cold_roundtrip() {
        // v0.9.95 regression: under the zstd cold codec (CSAVES_COLD_CODEC=
        // zstd) the pack's pure-zstd branches must stamp GLOB streams with
        // the HASHED zstd stamp (0) — the 0.9.93 triples briefly let the
        // LZMA stamp (0xFC) ride a zstd stream there, which would land in
        // the LZMA decoder on read and corrupt. Hashed glob rows under the
        // zstd cold codec must survive pack, reopen and the invariant scan
        // end to end.
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        set_cold_codec_for_tests(Some("zstd"));
        let dir = temp_dir("glob-hashless-zstd");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let n = 90usize;
        let payloads: Vec<Vec<u8>> = (0..n).map(glob_chunk_payload).collect();
        for (i, p) in payloads.iter().enumerate() {
            st.write_chunk(i as u64, p, false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        assert!(Store::glob_slab_count() > 0, "no GLOB slabs under force+zstd");
        for (i, p) in payloads.iter().enumerate() {
            let got = st
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-pack (zstd cold)"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} wrong post-pack (zstd cold)");
        }
        let viol = st.slab_invariant_scan();
        for v in viol.iter().take(4) {
            eprintln!("[dbg-zstd] {v}");
        }
        assert!(
            viol.is_empty(),
            "slab invariant violations after zstd-cold drain"
        );
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen (zstd cold)"));
            assert!(chunk_semantic_glob(&got, p), "chunk {i} wrong post-reopen (zstd cold)");
        }
        assert!(
            st2.slab_invariant_scan().is_empty(),
            "slab invariant violations after zstd-cold reopen"
        );
        set_force_glob_for_tests(None);
        set_cold_codec_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Chunk with a k=1 vertical shift-ref member (0xC9) whose target is a
    /// dense 3-state section with strictly descending counts. Under GLOB
    /// packing the target is rebuilt from the gid stream — the rebuild MUST
    /// reproduce the canonical (count-DESC) palette order, because the
    /// shift-ref stores its top plane as TARGET-CANONICAL indices.
    ///
    /// REGRESSION: glob_to_section once sorted counts ASCENDING; the rebuilt
    /// target's palette positions rotated and every shift whose target was
    /// glob-rebuilt decoded with permuted states (JJ corpus: 32 chunks where
    /// andesite appeared at palette index 0). The top plane below uses the
    /// state at canonical index 0, which the ascending sort moved to the
    /// END — pre-fix code reads it back as a different block.
    #[test]
    fn glob_rebuild_keeps_shiftref_target_order() {
        let _g = GLOB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_force_glob_for_tests(Some(true));
        let dir = temp_dir("glob-shift");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();

        // Biased pseudo-random strata-free content: r = (x*31+z*17+yy*7)%10,
        // S0 for r<6, S1 for r<9, else S2 — counts ~62/31/6% (strictly
        // descending canonical order [S0, S1, S2]) with no runs longer than
        // a few blocks, so neither RLE form is admitted and the sections
        // stay DENSE (section_to_glob refuses RLE members). The member
        // section is the target rotated down one plane (k=1 shift) with the
        // top plane repeating the target's plane 0 (S0-dominant: canonical
        // index 0, which the once-ascending rebuild sort moved to the END).
        // Vanilla palette order is deliberately non-canonical ([S2, S0, S1])
        // so canonicalization really reorders.
        let payload = |parity: usize| -> Vec<u8> {
            let sfx = format!("_p{parity}");
            let states = [
                format!("minecraft:gl_a{sfx}"),
                format!("minecraft:gl_b{sfx}"),
                format!("minecraft:gl_c{sfx}"),
            ];
            let vox_at = |lin: usize| -> usize {
                let x = lin / 256;
                let z = (lin / 16) % 16;
                let yy = lin % 16;
                let r = (x * 31 + z * 17 + yy * 7 + parity) % 10;
                if r < 6 {
                    0
                } else if r < 9 {
                    1
                } else {
                    2
                }
            };
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            let mut sec_list = Vec::new();
            for y in 0..2i32 {
                let mut vox = [0u8; 4096];
                for lin in 0..4096usize {
                    // voxel values index the vanilla palette [S2, S0, S1]
                    let v = if y == 0 {
                        vox_at(lin)
                    } else {
                        vox_at((lin + 256) % 4096) // k=1 plane shift
                    };
                    vox[lin] = match v {
                        0 => 1u8, // S0 at vanilla index 1
                        1 => 2u8, // S1 at vanilla index 2
                        _ => 0u8, // S2 at vanilla index 0
                    };
                }
                let mut sec: Map<String, Value> = Map::new();
                sec.insert("Y".to_string(), Value::Byte(y as i8));
                let mut bs: Map<String, Value> = Map::new();
                // vanilla order deliberately non-canonical: [S2, S0, S1]
                bs.insert(
                    "palette".to_string(),
                    Value::List(vec![
                        Value::String(states[2].clone()),
                        Value::String(states[0].clone()),
                        Value::String(states[1].clone()),
                    ]),
                );
                let data = chunknbt::dense_to_nostroddle(&vox, 4096, 8, 4);
                bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
                sec.insert("block_states".to_string(), Value::Compound(bs));
                sec_list.push(Value::Compound(sec));
            }
            root.insert("sections".to_string(), Value::List(sec_list));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };

        for i in 0..40u64 {
            st.write_chunk(i as u64, &payload(i as usize % 2), false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        assert!(
            Store::glob_slab_count() > 0,
            "no GLOB slabs were produced — target was never glob-rebuilt"
        );
        for i in 0..40u64 {
            let want = payload(i as usize % 2);
            let got = st
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-pack"));
            assert!(
                chunk_semantic_glob(&got, &want),
                "chunk {i} semantically wrong post-pack (shift-ref target order broken)"
            );
        }
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for i in 0..40u64 {
            let want = payload(i as usize % 2);
            let got = st2
                .read_chunk(i as u64)
                .unwrap_or_else(|| panic!("chunk {i} unreadable post-reopen"));
            assert!(
                chunk_semantic_glob(&got, &want),
                "chunk {i} semantically wrong post-reopen"
            );
        }
        set_force_glob_for_tests(None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn class_partition_tails_own_their_slabs() {
        // v0.9.98 class partition: every post-drain slab holds members of
        // exactly ONE pool — tails (0x0A fallback NBT) or section members —
        // because the mixed stream prices the g0 marginal +31 KB over
        // standalone. The partition is a pure function of the first byte,
        // so reopen + re-pack must converge (invariant scan stays clean).
        // The payload's tail must clear tail_blob_min (512 B) — a fat
        // block_entities list makes sure the tail becomes a slab member —
        // AND the chunk must carry sections, so both pools exist.
        let fat_tail_payload = |variant: u64| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            let mut hm: Map<String, Value> = Map::new();
            let la: Vec<i64> = (0..37).map(|i| (i as i64) * 7 + variant as i64).collect();
            hm.insert("MOTION_BLOCKING".to_string(), Value::LongArray(fastnbt::LongArray::new(la)));
            root.insert("Heightmaps".to_string(), Value::Compound(hm));
            let mut be = Vec::new();
            for b in 0..40usize {
                let mut chest: Map<String, Value> = Map::new();
                chest.insert("id".to_string(), Value::String("minecraft:chest".to_string()));
                chest.insert("x".to_string(), Value::Int(b as i32));
                chest.insert("y".to_string(), Value::Int(64));
                chest.insert("z".to_string(), Value::Int((b * 7 + variant as usize) as i32));
                let mut item: Map<String, Value> = Map::new();
                item.insert("id".to_string(), Value::String("minecraft:diamond".to_string()));
                item.insert("Count".to_string(), Value::Byte(b as i8));
                chest.insert("Items".to_string(), Value::List(vec![Value::Compound(item)]));
                be.push(Value::Compound(chest));
            }
            root.insert("block_entities".to_string(), Value::List(be));
            let mut sec_list = Vec::new();
            for y in 0..6i32 {
                let mut sec: Map<String, Value> = Map::new();
                sec.insert("Y".to_string(), Value::Byte(y as i8));
                let mut bs: Map<String, Value> = Map::new();
                bs.insert(
                    "palette".to_string(),
                    Value::List(vec![
                        Value::String("minecraft:stone".to_string()),
                        Value::String("minecraft:deepslate".to_string()),
                        Value::String("minecraft:air".to_string()),
                    ]),
                );
                // vanilla 4-bit packing over real 4096-voxel content — the
                // canonical encoder accepts this (a wrong-length data array
                // falls back to a 0x0A NBT member and the test premise dies)
                let vox: Vec<u8> = (0..4096usize)
                    .map(|i| {
                        let x = (i / 256) as u64;
                        let zz = ((i / 16) % 16) as u64;
                        let yy = (i % 16) as u64;
                        let r = (x * 31 + zz * 17 + yy * 7 + variant + y as u64) % 10;
                        if r < 6 {
                            0u8
                        } else if r < 9 {
                            1u8
                        } else {
                            2u8
                        }
                    })
                    .collect();
                bs.insert(
                    "data".to_string(),
                    Value::LongArray(fastnbt::LongArray::new(chunknbt::dense_to_nostroddle(
                        &vox, 4096, 8, 4,
                    ))),
                );
                sec.insert("block_states".to_string(), Value::Compound(bs));
                sec_list.push(Value::Compound(sec));
            }
            root.insert("sections".to_string(), Value::List(sec_list));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };
        let dir = temp_dir("cls-part");
        let st = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for i in 0..60u64 {
            st.write_chunk(i, &fat_tail_payload(i), false).unwrap();
        }
        st.sync();
        st.seal();
        for _ in 0..50 {
            st.request_pack();
            if !st.compact_step() {
                break;
            }
        }
        let walks = st.slab_disk_walk();
        if walks.len() < 2 {
            for w in &walks {
                eprintln!(
                    "[cls-part-dbg] slab seg={} off={} stamp={:02x} n={} failed={} classes={:?}",
                    w.seg,
                    w.off,
                    w.stamp,
                    w.members.len(),
                    w.failed,
                    w.members.iter().map(|(c, _)| c.as_str()).take(8).collect::<Vec<_>>()
                );
            }
        }
        assert!(walks.len() >= 2, "the partition must split the pools apart (walks={})", walks.len());
        let mut saw_tail = false;
        let mut saw_sec = false;
        for w in &walks {
            assert!(!w.failed, "slab failed to parse after the partition");
            let tails = w.members.iter().filter(|(c, _)| c == "tail_nbt").count();
            let secs = w.members.len() - tails;
            assert!(
                tails == 0 || secs == 0,
                "slab mixes pools: {tails} tails + {secs} sections"
            );
            if tails > 0 {
                saw_tail = true;
            }
            if secs > 0 {
                saw_sec = true;
            }
        }
        assert!(saw_tail && saw_sec, "both pools must exist on disk");
        drop(st);
        let st2 = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        for i in 0..60u64 {
            assert!(st2.read_chunk(i).is_some(), "chunk {i} missing post-reopen");
        }
        assert_eq!(st2.slab_invariant_scan().len(), 0, "invariants hold post-reopen");
        drop(st2);
        let _ = fs::remove_dir_all(&dir);
    }

}
#[cfg(test)]
mod repro {
    use super::*;
    use super::tests::{bench_cfg, chunk_payload, dir_size_of, semantic, temp_dir};
    use fastnbt::Value;
    use std::collections::HashMap as Map;

    pub(crate) fn key(cx: i32, cz: i32) -> u64 {
        ((cx as u64) << 32) | (cz as u64 & 0xffff_ffff)
    }

    /// Whole-mode payloads (entity chunks) with unique positions + rewrites.
    #[test]
    fn whole_mode_rewrite_readback() {
        let dir = std::env::temp_dir().join(format!(
            "csaves-repro-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Cfg { compact_min: 256 * 1024, compact_ratio: 0.10, dict_train: 400, ..Cfg::default() };
        let st = Store::open_cfg(&dir, true, cfg).unwrap();

        let payload = |i: u64, r: u64| -> Vec<u8> {
            let mut root: Map<String, Value> = Map::new();
            root.insert("DataVersion".to_string(), Value::Int(4189));
            root.insert("Position".to_string(), Value::List(vec![
                Value::Int(i as i32), Value::Int(0), Value::Int((i * 7 % 1000) as i32),
            ]));
            root.insert("Round".to_string(), Value::Int(r as i32));
            root.insert("Pad".to_string(), Value::String("x".repeat((i % 50 + 100) as usize)));
            fastnbt::to_bytes(&Value::Compound(root)).unwrap()
        };

        let n = 300u64;
        for i in 0..n {
            st.write_chunk(key(i as i32 - 150, (i as i32) * 3 - 150), &payload(i, 0), true).unwrap();
        }
        // rewrite 12.5%
        let mut rewritten: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        for r in 1..=3u64 {
            for i in 0..n {
                if (i * 13 + r * 5) % 8 == 0 {
                    let k = key(i as i32 - 150, (i as i32) * 3 - 150);
                    st.write_chunk(k, &payload(i, r), true).unwrap();
                    rewritten.insert(k, r);
                }
            }
        }
        st.sync();
        st.seal();
        st.train_dict_if_needed();
        // read all back
        let mut bad = 0;
        for i in 0..n {
            let k = key(i as i32 - 150, (i as i32) * 3 - 150);
            let r = rewritten.get(&k).copied().unwrap_or(0);
            match st.read_chunk(k) {
                Some(got) => {
                    let want = payload(i, r);
                    let va: Value = fastnbt::from_bytes(&got).unwrap();
                    let vb: Value = fastnbt::from_bytes(&want).unwrap();
                    assert_eq!(va, vb, "chunk {i} content mismatch");
                }
                None => {
                    eprintln!("REPRO: chunk {i} key {k:016x} unreadable; stats={}", st.stats_json());
                    bad += 1;
                }
            }
        }
        assert_eq!(bad, 0, "{bad} unreadable chunks");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_slab_batch_roundtrip_reopen_repack() {
        // Hot-slab write batching (0x40 tier bit): a chunk's sections go to
        // disk as ONE hot-tier slab frame. The frame must (a) read back
        // byte-correctly in the SAME session, (b) survive REOPEN with
        // scan() rebuilding its members as cold=false (the bit), (c) be
        // re-groupable by the pack pass into cold frames, (d) stay readable
        // and invariant-clean through every stage.
        let dir = temp_dir("hot-slab-batch");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let n = 30usize;
        let payloads: Vec<Vec<u8>> = (0..n)
            .map(|i| chunk_payload((i % 6) as i32, (i / 6) as i32, (i % 4) as u64))
            .collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        // in-session read: every chunk readable, semantically identical
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("in-session read");
            assert!(semantic(&got, p), "in-session mismatch chunk {i}");
        }
        // the batch path actually formed hot slabs (members in slabs, not
        // regular kind-4 blobs)
        let prof = s.profile_json();
        assert!(
            prof.contains("\"members\":") && !prof.contains("\"members\":0"),
            "expected hot slab members, profile={prof}"
        );
        s.sync();
        drop(s);
        // REOPEN: scan() must rebuild the hot slab members with cold=false
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("post-reopen read");
            assert!(semantic(&got, p), "post-reopen mismatch chunk {i}");
        }
        // drain: hot frames must be re-groupable (converging, not spinning)
        s.request_pack();
        let mut steps = 0;
        while s.compact_step() {
            steps += 1;
            assert!(steps < 500, "drain did not converge ({steps} steps)");
        }
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("post-drain read");
            assert!(semantic(&got, p), "post-drain mismatch chunk {i}");
        }
        assert!(
            s.slab_invariant_scan().is_empty(),
            "slab invariant violations after drain"
        );
        drop(s);
        // reopen AFTER the drain too: cold slabs rebuild, content intact
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("final read");
            assert!(semantic(&got, p), "final mismatch chunk {i}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_slab_below_threshold_keeps_per_blob_path() {
        // chunks below HOT_SLAB_MIN_SECS must stay on the per-blob path
        // (the entry-table overhead would dominate tiny writes) and remain
        // fully readable — regression guard for the fallback branch.
        let dir = temp_dir("hot-slab-small");
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        root.insert("Position".to_string(), Value::List(vec![Value::Int(1), Value::Int(0), Value::Int(1)]));
        let mut sec_list = Vec::new();
        for y in 0..4i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            pal.push(Value::String("minecraft:stone".to_string()));
            pal.push(Value::String("minecraft:deepslate".to_string()));
            pal.push(Value::String("minecraft:air".to_string()));
            bs.insert("palette".to_string(), Value::List(pal));
            let data: Vec<i64> = (0..64)
                .map(|i| (i as i64).wrapping_mul(0x1234_9abc_def0_5678i64) ^ (y as i64))
                .collect();
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        let payload = fastnbt::to_bytes(&Value::Compound(root)).unwrap();
        // runtime write path: write_chunk_import would add isLightOn=0 (the
        // derived-light strip) and break the byte-level Value comparison
        s.write_chunk(key(1, 1), &payload, false).unwrap();
        s.sync();
        let prof = s.profile_json();
        // no hot slab frame may exist; the sections are regular blobs
        assert!(
            !prof.contains("\"members\":") || prof.contains("\"members\":0"),
            "tiny write must not batch, profile={prof}"
        );
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        let got = s.read_chunk(key(1, 1)).expect("small-chunk read");
        assert!(semantic(&got, &payload));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.9.106: the SECTION slab pool walks members in lexicographic body
    /// order before the variant streams build — content-similarity adjacency
    /// for the cold window (sim_probe: csec3 -6.5% standalone on the
    /// Tectonic strata corpus, glob_g7 -16.6% / glob_g6 -2.9% on JJ; tails
    /// priced +0.26% and keep arrival order). Pinned contract: (a) every
    /// canon-class (csec*) member run on disk is lex-sorted — for canon
    /// slabs the stored body IS the sort key; (b) glob/tail runs still
    /// decode; (c) every read roundtrips through pack + reopen with the
    /// semantic comparator; (d) the slab invariant scan stays clean.
    ///
    /// Corpus shape: each section draws its 20-state palette from a
    /// DISJOINT 24-state pool, so no gid stream aligns across sections and
    /// the GLOB variant (1 B/voxel + registry) loses the window gate to the
    /// canon bit-packed form on every group — the stored csec* bodies are
    /// exactly the lex sort keys. A per-chunk block_entities chest keeps
    /// the tail pool populated (tails must stay arrival-ordered, untouched
    /// by the sort).
    fn lex_test_chunk(cx: i32, cz: i32, vi: usize) -> Vec<u8> {
        let mut root: Map<String, Value> = Map::new();
        root.insert("DataVersion".to_string(), Value::Int(4189));
        let mut sec_list = Vec::new();
        for y in 0..24i32 {
            let mut sec: Map<String, Value> = Map::new();
            sec.insert("Y".to_string(), Value::Byte(y as i8));
            let mut bs: Map<String, Value> = Map::new();
            let mut pal = Vec::new();
            let base = ((vi * 24 + y as usize) % 120) * 24;
            for k in 0..20usize {
                let mut c: Map<String, Value> = Map::new();
                let id = base + k;
                c.insert("Name".to_string(), Value::String(format!("minecraft:lx_{id}")));
                let mut props: Map<String, Value> = Map::new();
                props.insert("f".to_string(), Value::String(format!("{}", k % 2)));
                c.insert("Properties".to_string(), Value::Compound(props));
                pal.push(Value::Compound(c));
            }
            bs.insert("palette".to_string(), Value::List(pal));
            // strata voxels inside the section's own 20-state palette
            let mut vox = [0u8; 4096];
            for x in 0..16usize {
                for z in 0..16usize {
                    for yy in 0..16usize {
                        let band = ((x + z + yy) / 4 + vi + y as usize) % 20;
                        let speck = (x * 31 + z * 17 + yy * 7 + vi) % 19 == 0;
                        vox[x * 256 + z * 16 + yy] =
                            if speck { (band + 5) % 20 } else { band } as u8;
                    }
                }
            }
            // vanilla width for a 20-state palette: ceil(log2(20)) = 5 bits
            let vbits = ((20u32 - 1).ilog2() + 1).max(4);
            let data = chunknbt::dense_to_nostroddle(&vox, 4096, 8, vbits);
            bs.insert("data".to_string(), Value::LongArray(fastnbt::LongArray::new(data)));
            sec.insert("block_states".to_string(), Value::Compound(bs));
            sec_list.push(Value::Compound(sec));
        }
        root.insert("sections".to_string(), Value::List(sec_list));
        let mut be = Vec::new();
        let mut chest: Map<String, Value> = Map::new();
        chest.insert("id".to_string(), Value::String("minecraft:chest".to_string()));
        chest.insert("x".to_string(), Value::Int(cx * 16 + 5));
        chest.insert("y".to_string(), Value::Int(64));
        chest.insert("z".to_string(), Value::Int(cz * 16 + 5));
        // > tail_blob_min (512 B) so the chest becomes a real tail-blob
        // member instead of riding inline in the recipe body
        let items: Vec<Value> = (0..48)
            .map(|i| {
                let mut it: Map<String, Value> = Map::new();
                it.insert("Slot".to_string(), Value::Byte(i as i8));
                it.insert(
                    "id".to_string(),
                    Value::String(format!("minecraft:stone_{:04}", (vi * 48 + i) % 997)),
                );
                it.insert("Count".to_string(), Value::Byte(1));
                Value::Compound(it)
            })
            .collect();
        chest.insert("Items".to_string(), Value::List(items));
        be.push(Value::Compound(chest));
        root.insert("block_entities".to_string(), Value::List(be));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn slab_lex_section_walk_sorted_and_roundtrip() {
        // the walk contract assumes the NATURAL window gate (canon wins on
        // the disjoint-palette corpus): the GLOB tests flip the process-
        // global FORCE_GLOB_TEST static, which would push every group of
        // THIS test's pack into the glob variant mid-flight — take their
        // lock for the whole test.
        let _g = glob_slab_test::tests_glob_lock();
        let dir = temp_dir("slab-lex-a");
        let cfg = Cfg {
            slab_max_raw: 256 * 1024, // several slab groups from 48 chunks
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let n = 48usize;
        let payloads: Vec<Vec<u8>> = (0..n)
            .map(|i| lex_test_chunk((i % 7) as i32, (i / 7) as i32, i))
            .collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        s.request_pack();
        let mut steps = 0;
        while s.compact_step() {
            steps += 1;
            assert!(steps < 500, "drain did not converge ({steps} steps)");
        }
        // (a) canon-class members are lex-sorted WITHIN each slab (the disk
        // walk is per-slab; a flat run could merge several sorted slabs).
        // For canon slabs the stored body IS the sort key. Glob slabs store
        // gid streams — their adjacency follows the same sorted walk but the
        // stored bytes are not the keys, so only presence is asserted there.
        let walks = s.slab_disk_walk();
        let mut csec_slabs = 0usize;
        let mut glob_members = 0usize;
        let mut tail_members = 0usize;
        for w in &walks {
            if w.failed {
                continue;
            }
            let first = w.members.first().map(|(c, _)| c.clone()).unwrap_or_default();
            if first.starts_with("csec") {
                for (idx, win) in w.members.windows(2).enumerate() {
                    if win[0].1 > win[1].1 {
                        panic!(
                            "canon slab walk not lex-sorted: n={} idx={} a_len={} b_len={} a_head={:02x?} b_head={:02x?}",
                            w.members.len(),
                            idx,
                            win[0].1.len(),
                            win[1].1.len(),
                            &win[0].1[..win[0].1.len().min(16)],
                            &win[1].1[..win[1].1.len().min(16)]
                        );
                    }
                }
                csec_slabs += 1;
            }
            for (cls, _) in &w.members {
                if cls.starts_with("glob") {
                    glob_members += 1;
                } else if cls == "tail_nbt" {
                    tail_members += 1;
                }
            }
        }
        assert!(csec_slabs > 0, "no canon slab walked");
        assert!(tail_members > 0, "corpus produced no tail members");
        // (b)+(c) reads roundtrip after the reordered walk — the comparator
        // must be palette-permutation-safe: the canonical CSEC re-encode
        // reorders palettes by frequency, so a strict root compare would
        // reject honest reads (same reason chunk_semantic_glob exists).
        for (k, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(k as u64).expect("post-drain read");
            assert!(
                glob_slab_test::chunk_semantic_glob(&got, p),
                "post-drain mismatch chunk {k}"
            );
        }
        assert!(
            s.slab_invariant_scan().is_empty(),
            "slab invariant violations after lex walk"
        );
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (k, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(k as u64).expect("reopen read");
            assert!(
                glob_slab_test::chunk_semantic_glob(&got, p),
                "reopen mismatch chunk {k}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pack-pass zstd-MT (intra-frame nbWorkers): same input + level +
    /// worker count compresses deterministically, decodes with the stock
    /// single-threaded decoder, and worker-count variants stay
    /// wire-compatible. Container-level: an MT-drained store stays
    /// semantically clean with clean slab invariants, and the census
    /// proves the MT path actually fired.
    #[test]
    fn pack_mt_deterministic_and_wire_compatible() {
        // codec level: determinism + decode compatibility across workers
        let data: Vec<u8> = (0..2_000_000u32)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(i as u8 % 251))
            .collect();
        let a = mt_compress(&data, 19, 2).expect("mt compress w2");
        let b = mt_compress(&data, 19, 2).expect("mt compress w2 again");
        assert_eq!(a, b, "zstd-MT must be deterministic per (input, level, workers)");
        let w4 = mt_compress(&data, 19, 4).expect("mt compress w4");
        for (name, frame) in [("w2", &a), ("w4", &w4)] {
            let back = zstd::stream::decode_all(std::io::Cursor::new(frame))
                .expect("stock decoder must read MT frames");
            assert_eq!(back, data, "{name} frame decoded wrong");
        }
        // container level: MT threshold low + explicit 2 workers (host-core
        // independent), 2 MiB slabs so the canon/glob variant streams clear
        // the 512 KiB admission threshold. v0.9.42: intra-frame MT stays a
        // ZSTD-path feature (the lzma2 default compresses serially inside
        // the frame; its parallelism is the outer per-stream scope) — pin
        // the zstd codec explicitly for the MT assertion.
        set_cold_codec_for_tests(Some("zstd"));
        let dir = temp_dir("pack-mt-a");
        let cfg = Cfg {
            slab_max_raw: 2 * 1024 * 1024,
            pack_mt_min: 512 * 1024,
            pack_mt_workers: 2,
            slab_lex: true,
            ..Cfg::default()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let n = 70usize;
        // variant = i: every chunk unique, otherwise content-addressed dedup
        // collapses the packed candidates below the MT admission threshold
        let payloads: Vec<Vec<u8>> = (0..n)
            .map(|i| chunk_payload((i % 10) as i32, (i / 10) as i32, i as u64))
            .collect();
        for (i, p) in payloads.iter().enumerate() {
            s.write_chunk(i as u64, p, false).unwrap();
        }
        s.request_pack();
        let mut steps = 0;
        while s.compact_step() {
            steps += 1;
            assert!(steps < 500, "drain did not converge ({steps} steps)");
        }
        let census = pack_census_json();
        assert!(!census.contains("mtjobs:0"), "MT path never fired: {census}");
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("post-drain read");
            assert!(semantic(&got, p), "post-drain mismatch chunk {i}");
        }
        assert!(
            s.slab_invariant_scan().is_empty(),
            "slab invariant violations after MT drain"
        );
        drop(s);
        let s = Store::open_cfg(&dir, true, Cfg::default()).unwrap();
        for (i, p) in payloads.iter().enumerate() {
            let got = s.read_chunk(i as u64).expect("reopen read");
            assert!(semantic(&got, p), "reopen mismatch chunk {i}");
        }
        let _ = fs::remove_dir_all(&dir);
        set_cold_codec_for_tests(None);
    }

    #[test]
    fn canon_cache_lru_bounds_and_disable() {
        // The GLOB→canon result cache must (a) return the stored Arc for a
        // known hash, (b) evict LRU-style when the byte budget is exceeded,
        // (c) refuse entries bigger than the cap, (d) store nothing at cap=0
        // (CSAVES_CANON_CACHE=0 disables the cache entirely).
        let mut c = CanonCache::new(100);
        let v1 = Arc::new(vec![1u8; 40]);
        let v2 = Arc::new(vec![2u8; 40]);
        let v3 = Arc::new(vec![3u8; 40]);
        c.put(1, v1.clone());
        c.put(2, v2.clone());
        assert!(Arc::ptr_eq(&c.get(&1).unwrap(), &v1));
        assert!(Arc::ptr_eq(&c.get(&2).unwrap(), &v2));
        // v1 is now LRU; inserting v3 (total would be 120 > 100) evicts it
        c.put(3, v3.clone());
        assert!(c.get(&1).is_none(), "LRU entry must be evicted");
        assert!(Arc::ptr_eq(&c.get(&2).unwrap(), &v2));
        assert!(Arc::ptr_eq(&c.get(&3).unwrap(), &v3));
        // oversize entry: refused, cache state untouched
        let big = Arc::new(vec![4u8; 200]);
        c.put(4, big);
        assert!(c.get(&4).is_none());
        // re-put of an existing key must not double-count its size
        c.put(2, v2.clone());
        c.put(3, v3.clone());
        assert!(Arc::ptr_eq(&c.get(&2).unwrap(), &v2));
        // cap=0 disables
        let mut d = CanonCache::new(0);
        d.put(9, Arc::new(vec![5u8; 8]));
        assert!(d.get(&9).is_none());
    }
    #[test]
    fn pristine_contract_roundtrip_and_flip() {
        // Opt-in per-store cfg (no process-global env race): contracts form
        // ONLY on this store. Region-kind store (whole_mode off).
        let dir = temp_dir("pristine-contract");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let k = key(10, 20);
        let a = chunk_payload(10, 20, 0);

        // first-ever write -> regeneration contract, nothing stored
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k), "first write must form a contract");
        assert!(s.read_chunk(k).is_none(), "contract reads as absent (regenerate)");
        assert!(s.chunk_intact(k), "contract is trivially intact (no blobs)");
        assert_eq!(s.chunk_count(), 1, "the contract is a live chunk record");

        // identical re-save (same session: last_written fast path) -> stays
        // a contract, O(1), no content storage
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k), "identical re-save must not flip the contract");

        // whole-mode write path (entities/POI) must NEVER form contracts
        let ke = key(30, 40);
        let e = chunk_payload(30, 40, 1);
        s.write_chunk(ke, &e, true).unwrap();
        assert!(!s.is_pristine(ke), "whole-mode writes must stay normal");
        assert!(s.read_chunk(ke).is_some(), "whole-mode content is stored");

        // a contract that is never flipped must survive reopen as a contract
        let kp = key(50, 60);
        let p = chunk_payload(50, 60, 2);
        s.write_chunk(kp, &p, false).unwrap();
        assert!(s.is_pristine(kp));

        // mutation flips the contract to normal storage through the
        // ordinary supersede pipeline
        let b = chunk_payload(10, 20, 7);
        s.write_chunk(k, &b, false).unwrap();
        assert!(!s.is_pristine(k), "different content must flip to normal");
        let got = s.read_chunk(k).expect("flipped chunk must read back");
        assert!(semantic(&got, &b), "flipped chunk must be the new content");

        // sync + reopen: the contract persists (scan parses mode 7)
        s.sync();
        drop(s);
        let cfg2 = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s2 = Store::open_cfg(&dir, true, cfg2).unwrap();
        assert_eq!(s2.chunk_count(), 3, "all records survive reopen");
        // the flipped key is normal forever; the never-touched contract
        // persists and reads absent; the whole-mode chunk reads back
        assert!(!s2.is_pristine(k), "flipped key must stay normal after reopen");
        assert!(s2.is_pristine(kp), "contract must persist across reopen");
        assert!(s2.read_chunk(kp).is_none(), "contract reads absent after reopen");
        let got2 = s2.read_chunk(ke).expect("normal chunk reads after reopen");
        assert!(semantic(&got2, &e), "normal chunk survives reopen");

        // post-restart identical re-save hits the pristine fast path and
        // STAYS a contract (the restart would otherwise re-store it)
        let a2 = chunk_payload(10, 20, 99);
        s2.write_chunk(key(11, 21), &a2, false).unwrap();
        assert!(s2.is_pristine(key(11, 21)));
        s2.sync();
        drop(s2);
        let cfg3 = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s3 = Store::open_cfg(&dir, true, cfg3).unwrap();
        s3.write_chunk(key(11, 21), &a2, false).unwrap();
        assert!(s3.is_pristine(key(11, 21)), "post-restart identical re-save must stay pristine");
        assert!(s3.read_chunk(key(11, 21)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tests-mod relight mutator (chunk_payload shape above has no light
    /// and no timers): adds junk section light arrays + volatile timers,
    /// re-serializes through the HashMap-backed Value (compound key order
    /// shuffles — the serializer-drift dimension).
    fn relit(cx: i32, cz: i32) -> Vec<u8> {
        let a = chunk_payload(cx, cz, 0);
        let v: Value = fastnbt::from_bytes(&a).unwrap();
        let mut root = match v {
            Value::Compound(m) => m,
            _ => unreachable!("chunk root is a compound"),
        };
        if let Some(Value::List(secs)) = root.get_mut("sections") {
            for s in secs.iter_mut() {
                if let Value::Compound(sm) = s {
                    sm.insert(
                        "SkyLight".to_string(),
                        Value::ByteArray(fastnbt::ByteArray::new(vec![0x7f; 2048])),
                    );
                    sm.insert(
                        "BlockLight".to_string(),
                        Value::ByteArray(fastnbt::ByteArray::new(vec![0x03; 2048])),
                    );
                }
            }
        }
        root.insert("lastUpdate".to_string(), Value::Long(1000));
        root.insert("InhabitedTime".to_string(), Value::Long(123));
        root.insert("isLightOn".to_string(), Value::Byte(1));
        fastnbt::to_bytes(&Value::Compound(root)).unwrap()
    }

    #[test]
    fn pristine_contract_canonical_survives_relight() {
        // v0.9.46: a relight re-save (fresh light arrays, bumped timers,
        // re-serialized key order) must NOT flip the contract — the
        // strip-canonical legend recognizes the same seeded content. A
        // semantic block change still flips through the ordinary pipeline.
        let dir = temp_dir("pristine-canon");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let k = key(7, 9);
        let a = chunk_payload(7, 9, 0);
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k), "first write forms a contract");

        let rel = relit(7, 9);
        assert_ne!(
            chunknbt::hash_of(&a),
            chunknbt::hash_of(&rel),
            "relight changes raw bytes (the raw-only contract would flip)"
        );
        assert_eq!(
            chunknbt::canonical_contract_hash(&a),
            chunknbt::canonical_contract_hash(&rel),
            "canon legend must be relight-stable"
        );
        s.write_chunk(k, &rel, false).unwrap();
        assert!(s.is_pristine(k), "relight re-save must stay contracted");
        assert!(s.read_chunk(k).is_none(), "still nothing stored");

        // semantic change (different variant = different blocks) flips
        let b = chunk_payload(7, 9, 5);
        s.write_chunk(k, &b, false).unwrap();
        assert!(!s.is_pristine(k), "semantic change must flip");
        let got = s.read_chunk(k).expect("flipped chunk reads back");
        assert!(semantic(&got, &b), "flipped chunk is the new content");
        s.sync();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_contract_raw_only_falls_back_clean() {
        // pristine_canon OFF (CSAVES_PRISTINE_CANON=0) = exact 0.9.44/45
        // semantics: a relight re-save (byte-different) flips; an
        // identical re-save still hits the O(1) raw fast path.
        let dir = temp_dir("pristine-rawonly");
        let cfg = Cfg {
            pristine: true,
            pristine_canon: false,
            compact_min: 512 * 1024,
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let k = key(11, 13);
        let a = chunk_payload(11, 13, 0);
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k));
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k), "identical re-save stays (raw fast path)");
        let rel = relit(11, 13);
        s.write_chunk(k, &rel, false).unwrap();
        assert!(
            !s.is_pristine(k),
            "raw-only contract flips on relight (old semantics preserved)"
        );
        let got = s.read_chunk(k).expect("flipped chunk reads back");
        assert!(semantic(&got, &rel));
        s.sync();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_audit_legend_accessor() {
        // v0.9.48 audit tooling: the public legend face returns the exact
        // hashes the write path formed — raw over the INCOMING payload
        // bytes (the form the corpus parser and the contract check both
        // use), canon alongside when pristine_canon is on. None for
        // whole-mode keys and after a flip to normal storage.
        let dir = temp_dir("pristine-audit-legend");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();

        let k = key(21, 23);
        let a = chunk_payload(21, 23, 0);
        s.write_chunk(k, &a, false).unwrap();
        let (raw_h, canon_h) =
            s.pristine_legend(k).expect("contract must expose its legend");
        assert_eq!(
            raw_h,
            chunknbt::hash_of(&a),
            "raw legend = hash of the incoming payload bytes"
        );
        assert_eq!(
            canon_h,
            Some(chunknbt::canonical_contract_hash(&a).expect("payload parses canonically")),
            "canon legend = canonical_contract_hash of the same bytes"
        );

        // whole-mode keys are exempt from contracts — no legend, stored
        let ke = key(24, 26);
        let e = chunk_payload(24, 26, 1);
        s.write_chunk(ke, &e, true).unwrap();
        assert!(s.pristine_legend(ke).is_none(), "whole-mode exposes no legend");
        assert!(s.read_chunk(ke).is_some());

        // a flipped contract exposes no legend (it is normal storage now)
        let b = chunk_payload(21, 23, 7);
        s.write_chunk(k, &b, false).unwrap();
        assert!(!s.is_pristine(k), "different content flips");
        assert!(s.pristine_legend(k).is_none(), "flipped key exposes no legend");
        s.sync();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);

        // raw-only container (0.9.44/45 semantics): the legend is (raw, None)
        let dir2 = temp_dir("pristine-audit-rawonly");
        let cfg2 = Cfg {
            pristine: true,
            pristine_canon: false,
            compact_min: 512 * 1024,
            ..bench_cfg()
        };
        let s2 = Store::open_cfg(&dir2, true, cfg2).unwrap();
        let k2 = key(31, 33);
        let p = chunk_payload(31, 33, 0);
        s2.write_chunk(k2, &p, false).unwrap();
        assert_eq!(
            s2.pristine_legend(k2),
            Some((chunknbt::hash_of(&p), None)),
            "raw-only container: canon half is None"
        );
        s2.sync();
        drop(s2);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn pristine_off_by_default_and_import_paths_exempt() {
        // default cfg: no contracts, everything stored (the CI gates run
        // with pristine OFF — behavior must be bit-identical to 0.9.43)
        let dir = temp_dir("pristine-off");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        let k = key(5, 6);
        let a = chunk_payload(5, 6, 0);
        s.write_chunk(k, &a, false).unwrap();
        assert!(!s.is_pristine(k), "pristine must be OFF by default");
        assert!(s.read_chunk(k).is_some(), "content stored when pristine off");

        // import/strip paths never form contracts even with pristine=1
        // (live-only mode — the import exemption stays the default pin)
        let dir2 = temp_dir("pristine-import-exempt");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s2 = Store::open_cfg(&dir2, true, cfg).unwrap();
        let k2 = key(7, 8);
        let b = chunk_payload(7, 8, 0);
        s2.write_chunk_import(k2, &b).unwrap();
        assert!(!s2.is_pristine(k2), "import writes must not form contracts");
        assert!(s2.read_chunk(k2).is_some(), "import content is stored");
        let c = chunk_payload(7, 8, 0);
        s2.write_chunk_stripped(key(9, 10), &c, true).unwrap();
        assert!(!s2.is_pristine(key(9, 10)), "strip writes must not form contracts");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn pristine_import_contracts_flip_and_persist() {
        // v0.9.45: pristine_import lets the import/strip path (the background
        // Anvil drain of huge pregenerated worlds) form regeneration
        // contracts too — the huge-world lever. Contracts read None BY
        // DESIGN, flip on any different-content write, persist across reopen.
        let dir = temp_dir("pristine-import-contract");
        let cfg = Cfg {
            pristine: true,
            pristine_import: true,
            compact_min: 512 * 1024,
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg.clone()).unwrap();
        let k = key(13, 17);
        let a = chunk_payload(13, 17, 0);
        s.write_chunk_import(k, &a).unwrap();
        assert!(
            s.is_pristine(k),
            "import write must form a contract under pristine_import"
        );
        assert!(s.read_chunk(k).is_none(), "contract reads None BY DESIGN");
        assert_eq!(s.chunk_count(), 1, "the contract is a live chunk record");

        // identical re-import hits the pristine fast path and stays a contract
        // (reuse the same payload BYTES: the NBT test model serializes
        // compounds in HashMap order, so a regenerated payload would be a
        // different byte string and flip BY DESIGN)
        let again = a.clone();
        s.write_chunk_import(k, &again).unwrap();
        assert!(s.is_pristine(k), "identical re-import must keep the contract");

        // a different-content import write flips to normal storage
        let b = chunk_payload(13, 17, 1);
        s.write_chunk_import(k, &b).unwrap();
        assert!(!s.is_pristine(k), "different import content must flip to normal");
        let got = s.read_chunk(k).expect("flipped chunk must read back");
        // the import path strips derived data (isLightOn=0 injected) — compare
        // against the equally-stripped source, like the real verifiers do
        let mut want: Value = fastnbt::from_bytes(&b).unwrap();
        crate::chunknbt::strip_derived_chunk(&mut want);
        let got_v: Value = fastnbt::from_bytes(&got).unwrap();
        assert!(got_v == want, "flipped chunk must be the new content");

        // write_chunk_stripped (explicit strip flag) also forms a contract
        let k2 = key(14, 18);
        let c = chunk_payload(14, 18, 0);
        s.write_chunk_stripped(k2, &c, true).unwrap();
        assert!(s.is_pristine(k2), "strip write must form a contract under pristine_import");

        // sync + reopen: contracts persist and still read None; the flipped
        // key stays normal and reads back its content
        s.sync();
        drop(s);
        let s2 = Store::open_cfg(&dir, true, cfg).unwrap();
        assert!(s2.is_pristine(k2), "import contract must persist across reopen");
        assert!(s2.read_chunk(k2).is_none(), "contract reads None after reopen");
        assert!(!s2.is_pristine(k), "flipped key stays normal after reopen");
        let got2 = s2.read_chunk(k).expect("flipped chunk reads after reopen");
        let mut want2: Value = fastnbt::from_bytes(&b).unwrap();
        crate::chunknbt::strip_derived_chunk(&mut want2);
        let got2_v: Value = fastnbt::from_bytes(&got2).unwrap();
        assert!(got2_v == want2, "flipped chunk content survives reopen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_fresh_gate_stores_unfresh_first_writes() {
        // v0.9.47: with the shim-evidence gate ON (default), a LIVE first
        // write that arrives NOT-fresh (the chunk tag showed tick evidence /
        // non-full status) stores HONESTLY instead of forming a contract —
        // a pre-first-save mutation can no longer ride into a contract hash
        // and be reverted on regeneration. A fresh first write still
        // contracts (the pure-pregen win is unchanged), and a stored chunk
        // keeps ordinary flip/edit semantics forever (the contract window
        // is the first durable save and nothing else).
        let dir = temp_dir("pristine-fresh-gate");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg.clone()).unwrap();

        // NOT-fresh first write: stored, readable, never contracted — the
        // 0.9.44 residual-risk scenario now lands in real storage
        let k = key(10, 20);
        let edited = chunk_payload(10, 20, 3);
        s.write_chunk_fresh(k, &edited, false, false).unwrap();
        assert!(
            !s.is_pristine(k),
            "not-fresh first write must NOT form a contract"
        );
        let got = s.read_chunk(k).expect("unfresh content must be stored");
        assert!(semantic(&got, &edited), "stored content is the edited payload");

        // fresh first write: contract forms exactly as before
        let kf = key(30, 40);
        let a = chunk_payload(30, 40, 0);
        s.write_chunk_fresh(kf, &a, false, true).unwrap();
        assert!(s.is_pristine(kf), "fresh first write must form a contract");
        assert!(s.read_chunk(kf).is_none(), "contract reads None BY DESIGN");
        // identical re-save of the fresh chunk stays contracted
        s.write_chunk_fresh(kf, &a, false, true).unwrap();
        assert!(s.is_pristine(kf), "identical fresh re-save stays contracted");

        // the stored (unfresh) chunk keeps ordinary semantics: a later
        // different-content write goes through the normal pipeline
        let b = chunk_payload(10, 20, 4);
        s.write_chunk_fresh(k, &b, false, true).unwrap();
        assert!(!s.is_pristine(k), "stored chunk never becomes a contract later");
        let got2 = s.read_chunk(k).expect("edited chunk reads back");
        assert!(semantic(&got2, &b), "re-edit is the new content");

        s.sync();
        drop(s);
        // reopen: the not-fresh chunk stays normal storage, the fresh
        // contract persists
        let s2 = Store::open_cfg(&dir, true, cfg).unwrap();
        assert!(!s2.is_pristine(k), "unfresh chunk stays normal after reopen");
        assert!(s2.is_pristine(kf), "fresh contract persists across reopen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_diagnostics_sweep() {
        // v0.9.50: every key-resolution diagnostic is contract-aware. A
        // pristine regeneration contract reads None BY DESIGN — forensics
        // must NAME the contract, not send the operator after a phantom
        // decompress failure; and the flip event (§12's "what the elision
        // chose not to risk") is counted per store and surfaced in
        // stats_json.
        let dir = temp_dir("pristine-diag");
        let cfg = Cfg { pristine: true, compact_min: 512 * 1024, ..bench_cfg() };
        let s = Store::open_cfg(&dir, true, cfg.clone()).unwrap();
        let k = key(42, 24);
        let a = chunk_payload(42, 24, 0);
        s.write_chunk(k, &a, false).unwrap();
        assert!(s.is_pristine(k));

        // pending state (before the batch flush): already contract-aware
        assert_eq!(s.read_chunk(k), None, "pending contract reads None BY DESIGN");
        let reason = s.read_fail_reason(k);
        assert!(
            reason.starts_with("pristine regeneration contract"),
            "pending contract must be named, got: {reason}"
        );
        s.sync();

        // the contract is a live key everywhere…
        assert!(s.has_chunk(k), "contract key is present (has_chunk)");
        assert!(s.chunk_intact(k), "contract is trivially intact (zero blobs)");
        assert!(s.keys().contains(&k));
        assert_eq!(s.read_chunk(k), None, "read=None BY DESIGN");
        // …and forensics name it instead of a phantom decompress failure
        let reason = s.read_fail_reason(k);
        assert!(
            reason.starts_with("pristine regeneration contract"),
            "read_fail_reason must name the contract, got: {reason}"
        );
        assert!(
            s.profile_json().contains("\"flips\":0"),
            "profile_json must surface the flip counter"
        );

        // the flip: different content supersedes the contract — counted
        let b = chunk_payload(42, 24, 9);
        s.write_chunk(k, &b, false).unwrap();
        assert!(!s.is_pristine(k), "different content flips the contract");
        assert_eq!(
            s.pristine_flips.load(Ordering::Relaxed),
            1,
            "exactly one flip event"
        );
        assert!(
            !s.read_fail_reason(k).starts_with("pristine regeneration contract"),
            "a flipped key is normal storage — forensics go back to blob checks"
        );
        let got = s.read_chunk(k).expect("flipped chunk reads back");
        assert!(semantic(&got, &b));
        assert!(s.profile_json().contains("\"flips\":1"));

        s.sync();
        drop(s);
        let s2 = Store::open_cfg(&dir, true, cfg).unwrap();
        assert!(!s2.is_pristine(k), "flipped key stays normal after reopen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_region_assert_tier() {
        // v0.9.52: the region-granular assert tier — ONE 136 B record
        // replaces the per-chunk legends of a region. Key-level semantics
        // must match the per-chunk contract everywhere (has_chunk/keys/
        // chunk_count/read=None/forensics), with ONE deliberate trade:
        // without a legend an identical re-save cannot be verified, so it
        // stores honestly (flip). The assert persists across reopen, the
        // export accounting includes asserted slots, and the default-off
        // tier keeps forming per-chunk legends exactly as before.
        let dir = temp_dir("pristine-region");
        let cfg = Cfg {
            pristine: true,
            pristine_import: true,
            pristine_region: true,
            compact_min: 512 * 1024,
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg.clone()).unwrap();
        // region (2, -1), slots 0, 5 and 999 asserted (partial bitmap)
        let slots = [0usize, 5, 999];
        let ks: Vec<u64> = slots
            .iter()
            .map(|&i| {
                let cx = 2 * 32 + (i & 31) as i32;
                let cz = -1 * 32 + (i >> 5) as i32;
                key(cx, cz)
            })
            .collect();
        for k in &ks {
            s.write_chunk_import(*k, &chunk_payload((k >> 32) as i32, *k as u32 as i32, 0))
                .unwrap();
        }
        s.pristine_region_assert(2, -1, &slots).unwrap();
        assert_eq!(s.pristine_region_count(), 1);

        // present-by-contract at region grain
        for k in &ks {
            assert!(s.is_pristine(*k), "asserted slot {k:016x} reads pristine");
            assert!(s.has_chunk(*k), "asserted slot is present");
            assert_eq!(s.read_chunk(*k), None, "asserted slot reads None BY DESIGN");
            assert!(
                s.read_fail_reason(*k).starts_with("region pristine assert"),
                "forensics must name the region assert, got: {}",
                s.read_fail_reason(*k)
            );
            assert!(s.pristine_legend(*k).is_none(), "no per-chunk legend at this tier");
        }
        assert_eq!(s.chunk_count(), 3);
        assert_eq!(s.keys().len(), 3);
        // a key OUTSIDE the bitmap is not covered
        let outside = key(2 * 32 + 1, -1 * 32 + 2); // slot 1*32... cx&31=1, cz&31=2 -> slot (2<<5)|1=65 — not asserted
        assert!(!s.is_pristine(outside));
        assert!(!s.has_chunk(outside));

        // ANY live write of a covered key stores honestly (no legend to
        // verify against — identical re-save included) and counts a flip
        let a = chunk_payload((ks[0] >> 32) as i32, ks[0] as u32 as i32, 0);
        s.write_chunk(ks[0], &a, false).unwrap();
        assert!(!s.is_pristine(ks[0]), "re-save supersedes the assert for this key");
        assert!(s.read_chunk(ks[0]).is_some(), "identical re-save stores honestly");
        assert_eq!(s.pristine_flips.load(Ordering::Relaxed), 1);
        // the other slots stay asserted
        assert!(s.is_pristine(ks[1]));
        assert!(s.is_pristine(ks[2]));
        assert_eq!(s.chunk_count(), 3, "flip keeps the key count stable");

        // export accounting includes asserted slots
        let out = dir.parent().unwrap().join("region-export");
        let rep = crate::anvil::export_dir(&s, &out).unwrap();
        assert_eq!(rep.chunks, 1, "only the flipped key materializes");
        assert_eq!(rep.pristine_skipped, 2, "asserted slots are absent by design");
        assert_eq!(rep.lost, 0);
        assert_eq!(rep.chunks + rep.pristine_skipped + rep.lost, s.keys().len());

        // persistence: the assert survives reopen, the flip stays stored
        s.sync();
        drop(s);
        let s2 = Store::open_cfg(&dir, true, cfg.clone()).unwrap();
        assert_eq!(s2.pristine_region_count(), 1);
        assert!(s2.is_pristine(ks[1]), "asserted slot survives reopen");
        assert!(!s2.is_pristine(ks[0]), "flipped key stays normal after reopen");
        assert!(s2.read_chunk(ks[0]).is_some());

        // the 0.13 B/chunk tier is opt-in: without pristine_region the
        // import path forms per-chunk legends exactly as before
        let dir3 = temp_dir("pristine-region-off");
        let cfg3 = Cfg { pristine: true, pristine_import: true, ..bench_cfg() };
        let s3 = Store::open_cfg(&dir3, true, cfg3).unwrap();
        s3.write_chunk_import(ks[0], &chunk_payload((ks[0] >> 32) as i32, ks[0] as u32 as i32, 0))
            .unwrap();
        assert!(s3.pristine_legend(ks[0]).is_some(), "default tier keeps per-chunk legends");
        assert!(!s3.region_enabled() || s3.pristine_region_count() == 0);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir3);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn poi_elide_scratchpad() {
        // v0.9.53: the poi store is a derived index. With the elide flag on,
        // whole-mode writes are ACKed into a bounded volatile scratchpad:
        // session reads return the exact payload (read-your-writes), the
        // container stays at the fresh-store baseline (0 B persisted), and
        // after a reopen every payload is gone — vanilla rebuilds the index
        // from chunk block states on load. Telemetry counts what the
        // elision ACKed without storing.
        let dir = temp_dir("poi-elide");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        s.set_whole_mode();
        s.set_poi_elide();
        assert!(s.poi_elide_enabled());

        let keys = [key(0, 0), key(31, 31), key(-5, 7)];
        let payloads: Vec<Vec<u8>> =
            keys.iter().map(|k| chunk_payload((*k >> 32) as i32, *k as u32 as i32, 0)).collect();
        for (k, p) in keys.iter().zip(payloads.iter()) {
            s.write_chunk_fresh(*k, p, true, false).unwrap();
        }
        // session read-your-writes: the scratchpad IS the store
        for (k, p) in keys.iter().zip(payloads.iter()) {
            assert_eq!(s.read_chunk(*k).as_deref(), Some(p.as_slice()), "session coherence");
        }
        // nothing persisted: dir stays at the fresh-store baseline
        s.sync();
        let used = dir_size_of(&dir);
        assert!(
            used <= 64 * 1024,
            "elided poi store must persist nothing (dir = {used} B)"
        );
        assert_eq!(s.elide_writes.load(Ordering::Relaxed), 3);
        assert_eq!(
            s.elide_bytes.load(Ordering::Relaxed),
            payloads.iter().map(|p| p.len()).sum::<usize>() as u64
        );
        // keys()/chunk_count stay empty: elided chunks are not stored data
        assert_eq!(s.chunk_count(), 0);

        // reopen: the scratchpad is RAM-only — everything reads None
        let cfg = bench_cfg();
        drop(s);
        let s2 = Store::open_cfg(&dir, true, cfg).unwrap();
        s2.set_whole_mode();
        s2.set_poi_elide();
        for k in keys {
            assert_eq!(s2.read_chunk(k), None, "scratchpad must not survive reopen");
        }
        assert_eq!(s2.chunk_count(), 0);
        assert!(
            dir_size_of(&dir) <= 64 * 1024,
            "reopen must not grow the container either"
        );

        // the default (flag off) keeps today's whole-mode semantics:
        // the write persists and survives a reopen
        let dir3 = temp_dir("poi-elide-off");
        let s3 = Store::open_cfg(&dir3, true, bench_cfg()).unwrap();
        s3.set_whole_mode();
        assert!(!s3.poi_elide_enabled());
        s3.write_chunk_fresh(keys[0], &payloads[0], true, false).unwrap();
        assert_eq!(s3.read_chunk(keys[0]).as_deref(), Some(payloads[0].as_slice()));
        s3.sync();
        drop(s3);
        let s4 = Store::open_cfg(&dir3, true, bench_cfg()).unwrap();
        assert!(
            s4.read_chunk(keys[0]).is_some(),
            "elide-off whole-mode writes persist exactly as before"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir3);
    }

    #[test]
    fn poi_elide_cap_evicts_lru() {
        // the scratchpad is bounded: staging beyond the cap evicts the
        // least-recently-written payloads (regenerable either way); payloads
        // larger than the whole cap are ACKed and dropped entirely.
        let dir = temp_dir("poi-elide-cap");
        let s = Store::open_cfg(&dir, true, bench_cfg()).unwrap();
        s.set_whole_mode();
        s.set_poi_elide();
        let big = chunk_payload(0, 0, 0);
        let small = chunk_payload(1, 1, 0);
        s.set_elide_cap(big.len() as u64);
        s.write_chunk_fresh(key(0, 0), &big, true, false).unwrap();
        assert!(s.read_chunk(key(0, 0)).is_some(), "first payload stages");
        // second payload does not fit: the oldest staged payload evicts
        s.write_chunk_fresh(key(1, 1), &small, true, false).unwrap();
        assert_eq!(s.read_chunk(key(0, 0)), None, "LRU eviction of the oldest");
        assert_eq!(s.read_chunk(key(1, 1)).as_deref(), Some(small.as_slice()));
        // staging the big payload again evicts the current front (the small
        // one no longer fits beside it), and a following small write evicts
        // the re-staged big one — the scratchpad never exceeds the cap
        s.write_chunk_fresh(key(0, 0), &big, true, false).unwrap();
        assert_eq!(s.read_chunk(key(1, 1)), None, "re-staging evicted the front");
        assert_eq!(s.read_chunk(key(0, 0)).as_deref(), Some(big.as_slice()));
        s.write_chunk_fresh(key(2, 2), &small, true, false).unwrap();
        assert_eq!(s.read_chunk(key(0, 0)), None, "the newest small evicted the big one");
        assert_eq!(s.read_chunk(key(2, 2)).as_deref(), Some(small.as_slice()));
        // RAM accounting stays within the cap at every point
        let ram = s.elide_ram.load(Ordering::Relaxed);
        assert!(ram <= big.len() as u64, "scratchpad bounded (ram={ram})");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pristine_fresh_gate_opt_out_restores_946() {
        // CSAVES_PRISTINE_FRESH=0 (cfg.pristine_fresh=false): exact 0.9.44-
        // 0.9.46 semantics — every first-ever live write contracts regardless
        // of the shim's evidence.
        let dir = temp_dir("pristine-fresh-off");
        let cfg = Cfg {
            pristine: true,
            pristine_fresh: false,
            compact_min: 512 * 1024,
            ..bench_cfg()
        };
        let s = Store::open_cfg(&dir, true, cfg).unwrap();
        let k = key(11, 13);
        let a = chunk_payload(11, 13, 0);
        s.write_chunk_fresh(k, &a, false, false).unwrap();
        assert!(
            s.is_pristine(k),
            "opt-out must restore unconditional first-write contracts"
        );
        assert!(s.read_chunk(k).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefetch_warms_every_sealed_body_and_reads_stay_exact() {
        // v0.9.65: the attach-time prefetch decompresses the sealed batch +
        // slab frames into the slab cache so the FIRST read of every chunk is
        // a cache hit (the live-path tail WAS the first touch: cold p99
        // ~700 us / max ~13 ms vs warm p99 ~13 us on the lat99 probe).
        // Contract under test: after sync+seal+pack+prefetch, (a) the cache
        // is non-empty, (b) every read returns the exact original payload.
        let dir = temp_dir("pf-warm");
        let s = Store::open_cfg(&dir, false, bench_cfg()).unwrap();
        s.set_whole_mode();
        let mut payloads = Vec::new();
        for i in 0..24u64 {
            let (cx, cz) = ((i % 8) as i32 - 4, (i / 8) as i32 - 2);
            let p = chunk_payload(cx, cz, i);
            s.write_chunk_fresh(key(cx, cz), &p, true, false).unwrap();
            payloads.push((cx, cz, p));
        }
        s.sync();
        s.seal();
        s.request_pack();
        while s.compact_step() {}
        s.sync();
        // the cache starts cold: nothing was read yet, the pack pass does
        // not populate the read cache
        let (nb, ns, bytes) = s.prefetch_slabs();
        assert!(
            nb + ns > 0,
            "prefetch must warm at least one sealed frame (nb={nb}, ns={ns})"
        );
        assert!(bytes > 0, "warmed bytes must be counted");
        assert!(
            s.slab_cache_entries() >= nb + ns,
            "every warmed frame must sit in the cache"
        );
        // every first read is exact — byte-identical to what was written
        for (cx, cz, p) in &payloads {
            assert_eq!(
                s.read_chunk(key(*cx, *cz)).as_deref(),
                Some(p.as_slice()),
                "prefetched read of ({cx},{cz}) must be byte-exact"
            );
        }
        // a second prefetch pass warms nothing new: cached frames are skipped
        let (nb2, ns2, _b2) = s.prefetch_slabs();
        assert_eq!((nb2, ns2), (0, 0), "re-prefetch must skip cached frames");
        drop(s);
        // REOPEN: the boot scan itself decompresses every batch to rebuild
        // the index — since 0.9.65 it caches those bodies, so a fresh open
        // starts with warm batches (no re-decompression on first reads)
        let s2 = Store::open_cfg(&dir, false, bench_cfg()).unwrap();
        assert!(s2.slab_cache_entries() > 0, "scan must warm batch bodies");
        for (cx, cz, p) in &payloads {
            assert_eq!(
                s2.read_chunk(key(*cx, *cz)).as_deref(),
                Some(p.as_slice()),
                "reopened read of ({cx},{cz}) must be byte-exact"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maintenance_pack_defers_under_live_traffic() {
        // v0.9.66: the maintenance entry defers a pack step while reads are
        // arriving (< 500 ms), forces one through after the 15 s starvation
        // cap, and behaves exactly like compact_step() when the store is
        // quiet (benches, tools, tests keep the direct entry).
        let dir = temp_dir("maint-defer");
        let s = Store::open_cfg(&dir, false, bench_cfg()).unwrap();
        s.set_whole_mode();
        for i in 0..24u64 {
            let (cx, cz) = ((i % 8) as i32 - 4, (i / 8) as i32 - 2);
            s.write_chunk_fresh(key(cx, cz), &chunk_payload(cx, cz, i), true, false)
                .unwrap();
        }
        s.sync();
        s.seal();
        s.request_pack();
        // fresh store, no reads yet: the maintenance entry MUST pack
        assert!(
            s.compact_step_maintenance(),
            "quiet store: the maintenance step must do work"
        );
        // live traffic: a read stamps the clock, the next step defers
        let (cx, cz) = (0, 0);
        assert!(s.read_chunk(key(cx, cz)).is_some());
        assert!(
            !s.compact_step_maintenance(),
            "a fetch 0 ms ago must defer the maintenance step"
        );
        // the direct entry is untouched by the guard: fresh hot material
        // packs DESPITE the fresh read stamp
        for i in 24..30u64 {
            let (cx, cz) = ((i % 8) as i32 - 4, (i / 8) as i32 - 2);
            s.write_chunk_fresh(key(cx, cz), &chunk_payload(cx, cz, i), true, false)
                .unwrap();
        }
        s.request_pack();
        assert!(
            s.compact_step(),
            "direct compact_step() ignores the traffic guard"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_reads_answer_through_the_append_buffer_without_flushing() {
        // v0.9.70: a read that hits the active writer segment must NOT flush
        // the append buffer. Before, every writer-segment read (recipe,
        // batch frame, section slab, tail blob — up to four per chunk) paid
        // a seek + write_all of the whole buffered tail under the writer
        // mutex, stalling concurrent appends. The flushed/buffered boundary
        // is a record boundary, so reads are served from the buffer itself
        // or by pread over already-written bytes. Observable: between the
        // last write and the reads the segment FILE must not grow (a flush
        // would extend it) while every read is byte-exact; after sync the
        // same reads are byte-exact from a reopened store.
        let dir = temp_dir("buf-read-through");
        let s = Store::open_cfg(&dir, false, bench_cfg()).unwrap();
        s.set_whole_mode();
        let mut payloads = Vec::new();
        for i in 0..16u64 {
            let (cx, cz) = ((i % 8) as i32 - 4, (i / 8) as i32 - 2);
            let p = chunk_payload(cx, cz, i);
            s.write_chunk_fresh(key(cx, cz), &p, true, false).unwrap();
            payloads.push((cx, cz, p));
        }
        let seg = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .expect("a writer segment file must exist")
            .path();
        let before = std::fs::metadata(&seg).unwrap().len();
        let written = s.disk_written.load(Ordering::Relaxed);
        assert!(
            written > before,
            "the append buffer must hold unflushed records for this contract \
             (written={written}, file={before})"
        );
        // live reads over the buffered tail: byte-exact, NO flush
        for (cx, cz, p) in &payloads {
            assert_eq!(
                s.read_chunk(key(*cx, *cz)).as_deref(),
                Some(p.as_slice()),
                "live read of ({cx},{cz}) must be byte-exact through the buffer"
            );
        }
        let after = std::fs::metadata(&seg).unwrap().len();
        assert_eq!(
            after,
            before,
            "live reads must not flush the append buffer to disk"
        );
        // the save-cycle flush makes the file catch up; the flushed state
        // is durable across reopen
        s.sync();
        s.seal();
        let s2 = Store::open_cfg(&dir, false, bench_cfg()).unwrap();
        for (cx, cz, p) in &payloads {
            assert_eq!(
                s2.read_chunk(key(*cx, *cz)).as_deref(),
                Some(p.as_slice()),
                "reopened read of ({cx},{cz}) must be byte-exact"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
