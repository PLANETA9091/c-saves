//! alt_tune_probe (0.9.135 pricing): the per-record batch tune ladder,
//! re-priced on the current (0.9.134) wire. The 0.9.134-census ladder found
//! preset 9|EXTREME lc0/lp0/pb0 the best batch-record tune at -1.7% of the
//! class; this probe confirms it on fresh dumps and prices the ENCODE WALL
//! (the batcher thread pays it), so the kind-0x0E decision is made on
//! today's numbers, not a stale ladder.
//!
//! Method: the EXACT batcher grouping is rebuilt from the
//! CSAVES_RECIPE_DUMP hook (192 KiB crossing with need=10+len, key-sort,
//! body dedup, varint columns) — the same stream bytes commit_batch_job
//! would compress. Each record stream is priced under five configs:
//!   zstd-19                  (the shipped 0x0C fact)
//!   LZ2 6|E lc4/lp0/pb0      (the shipped 0x0D)
//!   LZ2 9|E lc0/lp0/pb0      (the 0x0E candidate)
//!   LZ2 9|E lc4/lp0/pb0      (isolate preset-vs-context)
//!   LZ2 6|E lc0/lp0/pb0      (isolate)
//! Two policies are summed per dimension:
//!   shipped = min(zstd-19, 0x0D)   candidate = min(zstd-19, 0x0D, 0x0E)
//! with ties preferring the older kind. Diagnostic only — no store code
//! moves until the bound beats the surface.
//!
//! Usage: cargo run --release --example alt_tune_probe [footprint]

use c_saves::store::{Cfg, Store};
use std::collections::HashMap as Map;
use std::path::PathBuf;
use std::time::Instant;

#[path = "inc/tectonic_corpus.rs"]
mod tc;
#[path = "wgen/mod.rs"]
mod wgen;

fn drain(st: &Store) {
    st.sync();
    st.seal();
    st.request_pack();
    for _ in 0..8 {
        while st.compact_step() {}
    }
    st.sync();
}

/// Generic tuned raw-LZMA2 encode: (preset, lc, lp, pb) + the loop-till-
/// consumed discipline of lzma2_compress_as (the 0.9.128 latent-corruption
/// fix shape).
fn lz2_cfg(data: &[u8], preset: u32, lc: u32, lp: u32, pb: u32) -> Option<(Vec<u8>, f64)> {
    let t = Instant::now();
    let mut opts = liblzma::stream::LzmaOptions::new_preset(preset | liblzma::stream::PRESET_EXTREME)
        .ok()?;
    opts.literal_context_bits(lc).literal_position_bits(lp).position_bits(pb);
    let mut f = liblzma::stream::Filters::new();
    f.lzma2(&opts);
    let mut s = liblzma::stream::Stream::new_raw_encoder(&f).ok()?;
    let mut out = Vec::with_capacity(data.len() / 3 + 64);
    let mut consumed = 0usize;
    while consumed < data.len() {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let before = s.total_in() as usize;
        s.process_vec(&data[consumed..], &mut out, liblzma::stream::Action::Run).ok()?;
        let now = s.total_in() as usize;
        if now == before {
            return None;
        }
        consumed = now;
    }
    loop {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let st = s
            .process_vec(&[], &mut out, liblzma::stream::Action::Finish)
            .ok()?;
        if matches!(st, liblzma::stream::Status::StreamEnd) {
            break;
        }
    }
    Some((out, t.elapsed().as_secs_f64()))
}

fn zstd19(data: &[u8]) -> Vec<u8> {
    zstd::bulk::Compressor::new(19).unwrap().compress(data).unwrap()
}

/// Rebuild the EXACT batcher group streams from a dump:
/// [u64 key][u32 len][body..] entries in flush order, the 192 KiB crossing
/// with need = 10 + len, key-sort, hash dedup, varint columns, u16 lens,
/// unique bodies. Mirrors flush_recipe_batch_async.
fn rebuild_groups(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut entries: Vec<(u64, &[u8])> = Vec::new();
    let mut p = 0usize;
    while p + 12 <= raw.len() {
        let k = u64::from_le_bytes(raw[p..p + 8].try_into().unwrap());
        let l = u32::from_le_bytes(raw[p + 8..p + 12].try_into().unwrap()) as usize;
        entries.push((k, &raw[p + 12..p + 12 + l]));
        p += 12 + l;
    }
    const BATCH_BYTES: usize = 192 * 1024;
    let mut groups: Vec<Vec<(u64, &[u8])>> = Vec::new();
    let mut cur: Vec<(u64, &[u8])> = Vec::new();
    let mut cur_bytes = 0usize;
    for (k, b) in entries {
        let need = 10 + b.len();
        if !cur.is_empty() && cur_bytes + need > BATCH_BYTES {
            groups.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur_bytes += need;
        cur.push((k, b));
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    let mut streams = Vec::with_capacity(groups.len());
    for g in groups {
        let mut g = g;
        g.sort_by_key(|(k, _)| *k);
        let n = g.len();
        let mut uniq: Vec<&[u8]> = Vec::with_capacity(n);
        let mut seen: Map<u128, u32> = Map::new();
        let mut idxs: Vec<u32> = Vec::with_capacity(n);
        for (_, a) in &g {
            let h = c_saves::chunknbt::hash_of(a);
            let ix = match seen.get(&h) {
                Some(&ix) => ix,
                None => {
                    let ix = uniq.len() as u32;
                    uniq.push(a);
                    seen.insert(h, ix);
                    ix
                }
            };
            idxs.push(ix);
        }
        let m = uniq.len();
        let mut stream = Vec::with_capacity(BATCH_BYTES + 4096);
        let mut prev = 0u64;
        for (i, (k, _)) in g.iter().enumerate() {
            let v = if i == 0 { *k } else { k.wrapping_sub(prev) };
            let mut x = v;
            while x >= 0x80 {
                stream.push((x as u8) | 0x80);
                x >>= 7;
            }
            stream.push(x as u8);
            prev = *k;
        }
        for ix in &idxs {
            let mut x = *ix as u64;
            while x >= 0x80 {
                stream.push((x as u8) | 0x80);
                x >>= 7;
            }
            stream.push(x as u8);
        }
        for a in &uniq {
            stream.extend_from_slice(&(a.len() as u16).to_le_bytes());
        }
        for a in &uniq {
            stream.extend_from_slice(a);
        }
        let _ = m;
        streams.push(stream);
    }
    streams
}

fn main() {
    let f: i32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(192);
    let out = PathBuf::from(std::env::var("CSAVES_AT_OUT").unwrap_or_else(|_| "/tmp/atp".into()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();

    for name in ["overworld", "nether", "end", "wgen64"] {
        let dump = out.join(format!("{name}.dump"));
        std::env::set_var("CSAVES_RECIPE_DUMP", &dump);
        let mut payloads: Vec<(u64, Vec<u8>)> = Vec::new();
        match name {
            "overworld" => {
                let mut b = tc::Builder::new(f);
                for cz in 0..f {
                    for cx in 0..f {
                        payloads.push((((cx as u64) << 32) | (cz as u32) as u64, b.payload(cx, cz).0));
                    }
                }
            }
            "nether" => {
                let mut b = tc::NetherBuilder::new(f);
                for cz in 0..f {
                    for cx in 0..f {
                        payloads.push((((cx as u64) << 32) | (cz as u32) as u64, b.payload(cx, cz).0));
                    }
                }
            }
            "wgen64" => {
                // the bench_size corpus shape (the CI size metric): wgen
                // chunks with rounds=0 — prices the ladder on the wgen class
                let world = wgen::World::new(0xC0FFEE);
                let f64c = 64i32;
                for cz in 0..f64c {
                    for cx in 0..f64c {
                        payloads.push(
                            (((cx as u64) << 32) | (cz as u32) as u64,
                             wgen::chunk_payload(&world, cx, cz, 0)),
                        );
                    }
                }
            }
            _ => {
                let mut b = tc::EndBuilder::new(f);
                for cz in 0..f {
                    for cx in 0..f {
                        payloads.push((((cx as u64) << 32) | (cz as u32) as u64, b.payload(cx, cz).0));
                    }
                }
            }
        }
        let st = Store::open_cfg(&out.join(format!("store-{name}")), true, Cfg::from_env()).unwrap();
        for (k, p) in &payloads {
            st.write_chunk_import(*k, p).unwrap();
        }
        drain(&st);
        std::env::remove_var("CSAVES_RECIPE_DUMP");
        drop(st);

        let raw = std::fs::read(&dump).unwrap();
        let streams = rebuild_groups(&raw);
        let raw_sum: usize = streams.iter().map(|s| s.len()).sum();
        // per-config sums + win counters (ties prefer the older kind)
        let mut sum = [0usize; 5];
        let mut wins = [0usize; 5];
        let mut wall = [0f64; 5];
        let cfgs = [(6u32, 4u32, 0u32, 0u32), (9, 0, 0, 0), (9, 4, 0, 0), (6, 0, 0, 0)];
        for s in &streams {
            let t = Instant::now();
            let z19 = zstd19(s);
            wall[0] += t.elapsed().as_secs_f64();
            let mut lz: [Option<(Vec<u8>, f64)>; 4] = [None, None, None, None];
            for (i, (p, lc, lp, pb)) in cfgs.iter().enumerate() {
                let t = Instant::now();
                lz[i] = lz2_cfg(s, *p, *lc, *lp, *pb);
                wall[i + 1] += t.elapsed().as_secs_f64();
            }
            let lens = [
                z19.len(),
                lz[0].as_ref().map(|(b, _)| b.len()).unwrap_or(usize::MAX),
                lz[1].as_ref().map(|(b, _)| b.len()).unwrap_or(usize::MAX),
                lz[2].as_ref().map(|(b, _)| b.len()).unwrap_or(usize::MAX),
                lz[3].as_ref().map(|(b, _)| b.len()).unwrap_or(usize::MAX),
            ];
            for (i, l) in lens.iter().enumerate() {
                sum[i] += *l;
            }
            // shipped policy: zstd-19 vs 0x0D (config 1)
            if lens[1] < lens[0] {
                wins[1] += 1;
            } else {
                wins[0] += 1;
            }
            // candidate policy: argmin over all five, ties prefer older
            let bi = lens.iter().enumerate().min_by_key(|(i, l)| (**l, *i)).unwrap().0;
            wins[bi] += 1;
        }
        let ship = sum[0].min(sum[1]);
        let cand = *[sum[0], sum[1], sum[2]].iter().min().unwrap();
        println!(
            "== {name} == records {} raw {} B | shipped {} B | candidate {} B ({:+.2}%) | wins z19:{} 0x0D:{} 0x0E(9|E lc0):{} 9|E lc4:{} 6|E lc0:{}",
            streams.len(),
            raw_sum,
            ship,
            cand,
            100.0 * (cand as f64 - ship as f64) / ship.max(1) as f64,
            wins[0],
            wins[1],
            wins[2],
            wins[3],
            wins[4]
        );
        println!(
            "   config sums: z19 {} | 6|E lc4 {} | 9|E lc0 {} | 9|E lc4 {} | 6|E lc0 {}",
            sum[0], sum[1], sum[2], sum[3], sum[4]
        );
        println!(
            "   encode wall: z19 {:.2}s | 6|E {:.2}s | 9|E lc0 {:.2}s | 9|E lc4 {:.2}s | 6|E lc0 {:.2}s",
            wall[0], wall[1], wall[2], wall[3], wall[4]
        );
    }
    println!("== alt tune probe done ==");
}
