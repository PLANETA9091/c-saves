//! chunkgen_regen (v0.9.137): the c-chunkky bridge priced end to end —
//! the auto-regen serve fallback (v0.9.133, DEFAULT OFF) driven by the
//! REAL native generator, through the crate's own regen module (the
//! dlopen half moved into src/regen.rs in v0.9.137, so the probe and the
//! LIVE agent attach run the SAME code). `crussty_chunkgen_fill` fills
//! the u16[98304] ABI buffer, `chunk_payload_from_blocks` turns it into a
//! vanilla-shaped chunk payload, the store's autoregen serve step stores
//! it through the LIVE pipeline and serves it; re-reads are plain store
//! hits. Phase 4 drives the exact LIVE attach contract (Store::open +
//! regen::maybe_attach_live under CSAVES_AUTOREGEN=1 + CSAVES_REGEN_LIB)
//! — the path a real server process runs at world attach. This is the
//! first c-saves x c-chunkky co-run proof: two modules, one store, no
//! seed-regeneration anywhere — the generator module is an OPTIONAL peer,
//! absent .so means SKIP, never failure.
//!
//! Environment:
//!   CGREGEN_DIR=<dir>    work dir (required)
//!   CGREGEN_LIB=<path>   c-chunkky libcrussty_chunkgen.so (absent -> SKIP,
//!                        exit 0: the generator module is optional by
//!                        design and autoregen stays DEFAULT OFF without it)
//!   CGREGEN_N=<n>        absent keys to serve through the bridge (default
//!                        256 = a 16x16-chunk view)
//!   CGREGEN_SEED=<i64>   world seed passed to ctx_new (default 0xC0FFEE)
//!
//! Exit code 0 = every absent key served after regeneration through the
//! REAL generator AND every re-read hit the store AND the payload class
//! holds (24 sections, registry-clean palettes, pure-air top section,
//! heightmaps, Status full) AND the live attach path heals an untouched
//! far window; nonzero otherwise.

use c_saves::regen;
use c_saves::store::{Cfg, Store, ST_AUTOREGEN};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[path = "wgen/mod.rs"]
mod wgen;

const BLOCK_MIN_Y: i32 = -64;
const WORLD_HEIGHT: i32 = 384;

fn env_parse<T: std::str::FromStr>(name: &str, dflt: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(dflt)
}

fn key_of(cx: i32, cz: i32) -> u64 {
    ((cx as u64) << 32) | (cz as u32 as u64)
}

/// Recursive dir byte size (the container-cost number's base).
fn dir_bytes(p: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let meta = match e.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                total += dir_bytes(&e.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

fn wgen_registry_strings() -> Vec<String> {
    wgen::CGREGISTRY.iter().map(|s| s.to_string()).collect()
}

fn main() {
    let dir = std::env::var("CGREGEN_DIR").expect("CGREGEN_DIR required");
    let n: usize = env_parse("CGREGEN_N", 256);
    let seed: i64 = env_parse("CGREGEN_SEED", 0xC0FFEEi64);
    let lib = match std::env::var("CGREGEN_LIB") {
        Ok(l) if !l.is_empty() => l,
        _ => {
            println!("chunkgen_regen: SKIP — CGREGEN_LIB not set (the c-chunkky generator module is optional by design; autoregen stays DEFAULT OFF)");
            std::process::exit(0);
        }
    };

    // the store first (enable needs the live handle), then the bridge —
    // the same two steps the LIVE attach runs (open -> maybe_attach_live)
    let bytes_a = dir_bytes(std::path::Path::new(&dir));
    let cfg = Cfg { autoregen: true, ..Cfg::default() };
    let s = Store::open_cfg(&PathBuf::from(&dir), true, cfg).unwrap();
    let bridge = regen::enable(&s, &lib, seed, BLOCK_MIN_Y, WORLD_HEIGHT)
        .unwrap_or_else(|e| panic!("c-chunkky bridge enable failed: {e}"));
    println!(
        "c-chunkky bridge loaded: {lib} (abi v{}, ctx {})",
        bridge.abi, bridge.ctx
    );

    // 1. regeneration wall: N absent keys, each read = REAL gen + store + serve
    let side = (n as f64).sqrt().ceil() as i32;
    let t = Instant::now();
    let mut served = 0usize;
    for i in 0..n {
        let cx = (i as i32 % side) - side / 2;
        let cz = (i as i32 / side) - side / 2;
        if s.read_chunk(key_of(cx, cz)).is_some() {
            served += 1;
        }
    }
    let wall = t.elapsed().as_secs_f64();
    let attempts = ST_AUTOREGEN.0.load(Ordering::Relaxed);
    let stored = ST_AUTOREGEN.1.load(Ordering::Relaxed);
    println!(
        "regen wall (REAL native gen): {served}/{n} served in {wall:.2}s ({:.1} ms/chunk gen+payload+store)",
        wall * 1000.0 / n.max(1) as f64
    );
    println!("autoregen counters: attempts={attempts} stored={stored}");

    // 2. self-heal: every re-read is a plain store hit (fast path)
    let t2 = Instant::now();
    let mut hits = 0usize;
    for i in 0..n {
        let cx = (i as i32 % side) - side / 2;
        let cz = (i as i32 / side) - side / 2;
        if s.read_chunk(key_of(cx, cz)).is_some() {
            hits += 1;
        }
    }
    let warm = t2.elapsed().as_secs_f64();
    println!(
        "self-heal: {hits}/{n} store hits in {warm:.3}s ({:.2} ms/chunk)",
        warm * 1000.0 / n.max(1) as f64
    );

    // 3. durability + payload class: reopen (flag OFF) and audit one chunk
    s.sync();
    drop(s);
    let cfg2 = Cfg { autoregen: false, ..Cfg::default() };
    let s2 = Store::open_cfg(&PathBuf::from(&dir), true, cfg2).unwrap();
    let mut reopen_ok = 0usize;
    for i in 0..n {
        let cx = (i as i32 % side) - side / 2;
        let cz = (i as i32 / side) - side / 2;
        if s2.read_chunk(key_of(cx, cz)).is_some() {
            reopen_ok += 1;
        }
    }
    println!("reopen (flag OFF): {reopen_ok}/{n} served from the stored container");

    let audit = audit_payload(s2.read_chunk(key_of(0, 0)).as_deref(), bridge.registry.as_deref(), bridge.biomes.as_deref());
    drop(s2);

    // 4. the LIVE attach path (v0.9.137): exactly what the agent process
    //    runs — Store::open (Cfg::from_env) + regen::maybe_attach_live
    //    under CSAVES_AUTOREGEN=1 + CSAVES_REGEN_LIB. A fresh FAR window
    //    (+64,+64) keeps the counter delta honest (phases 2/3 were hits).
    //    The phase-4 context lives for the process lifetime — the attach
    //    contract arms the bridge for the store's lifetime, exit reclaims.
    std::env::set_var("CSAVES_AUTOREGEN", "1");
    std::env::set_var("CSAVES_REGEN_LIB", &lib);
    let s3 = Store::open(&PathBuf::from(&dir), true).unwrap();
    regen::maybe_attach_live(&s3, "region");
    let off = 64i32;
    let t4 = Instant::now();
    let mut served4 = 0usize;
    for i in 0..n {
        let cx = (i as i32 % side) - side / 2 + off;
        let cz = (i as i32 / side) - side / 2 + off;
        if s3.read_chunk(key_of(cx, cz)).is_some() {
            served4 += 1;
        }
    }
    let wall4 = t4.elapsed().as_secs_f64();
    let attempts4 = ST_AUTOREGEN.0.load(Ordering::Relaxed) - attempts;
    let stored4 = ST_AUTOREGEN.1.load(Ordering::Relaxed) - stored;
    println!(
        "live attach path: {served4}/{n} healed in {wall4:.2}s ({:.1} ms/chunk), attempts+{attempts4} stored+{stored4}",
        wall4 * 1000.0 / n.max(1) as f64
    );
    s3.sync();
    drop(s3);
    std::env::set_var("CSAVES_AUTOREGEN", "0");
    let s4 = Store::open(&PathBuf::from(&dir), true).unwrap();
    let mut reopen4 = 0usize;
    for i in 0..n {
        let cx = (i as i32 % side) - side / 2 + off;
        let cz = (i as i32 / side) - side / 2 + off;
        if s4.read_chunk(key_of(cx, cz)).is_some() {
            reopen4 += 1;
        }
    }
    println!("live reopen (flag OFF): {reopen4}/{n} served from the stored container");
    let audit4 = audit_payload(s4.read_chunk(key_of(off, off)).as_deref(), bridge.registry.as_deref(), bridge.biomes.as_deref());
    // the container's cost of the self-healed world — the compression
    // line's live number: 10-20 KiB bridge payloads land through the
    // canonical pipeline at ~1.5 KiB/chunk in the container
    let attempts_end = ST_AUTOREGEN.0.load(Ordering::Relaxed);
    let bytes_b = dir_bytes(std::path::Path::new(&dir));
    println!(
        "container cost: {} B/chunk across {} healed chunks ({} B total)",
        (bytes_b.saturating_sub(bytes_a)) / attempts_end.max(1),
        attempts_end,
        bytes_b.saturating_sub(bytes_a)
    );
    bridge.free_ctx();
    println!("payload class: {audit} / live {audit4}");
    println!(
        "v3 material tables: registry {} (base 22 frozen), biome table {} — the payload carries the REAL material truth",
        bridge.registry.as_ref().map(|r| r.len()).unwrap_or(22),
        bridge.biomes.as_ref().map(|b| b.len()).unwrap_or(0)
    );

    let ok = served == n
        && hits == n
        && reopen_ok == n
        && attempts == n as u64
        && stored == n as u64
        && served4 == n
        && attempts4 == n as u64
        && stored4 == n as u64
        && reopen4 == n
        && audit == "PASS"
        && audit4 == "PASS";
    println!(
        "=== chunkgen_regen: {} ===",
        if ok {
            "PASS — the c-chunkky bridge self-heals absent keys through the REAL generator, store probe AND live attach contract"
        } else {
            "FAIL"
        }
    );
    if !ok {
        std::process::exit(1);
    }
}

/// Payload-class audit on a re-read payload straight from the store: root
/// identity, 24 sections, every palette name inside the frozen registry,
/// the top section monochrome air, heightmaps elided (empty compound —
/// the Paper-observed on-disk shape),
/// Status full.
fn audit_payload(
    payload: Option<&[u8]>,
    registry: Option<&Vec<String>>,
    biome_names: Option<&Vec<String>>,
) -> &'static str {
    let bytes = match payload {
        Some(b) => b,
        None => return "FAIL (no payload to audit)",
    };
    let v: fastnbt::Value = match fastnbt::from_bytes(bytes) {
        Ok(v) => v,
        Err(_) => return "FAIL (unparseable)",
    };
    let root = match &v {
        fastnbt::Value::Compound(m) => m,
        _ => return "FAIL (root not compound)",
    };
    if root.get("DataVersion") != Some(&fastnbt::Value::Int(4189)) {
        return "FAIL (DataVersion)";
    }
    if root.get("yPos") != Some(&fastnbt::Value::Int(-4)) {
        return "FAIL (yPos)";
    }
    if root.get("Status") != Some(&fastnbt::Value::String("minecraft:full".into())) {
        return "FAIL (Status)";
    }
    let secs = match root.get("sections") {
        Some(fastnbt::Value::List(l)) if l.len() == 24 => l,
        _ => return "FAIL (sections != 24)",
    };
    // top section: Y=19, monochrome air, no data array
    let top = match &secs[23] {
        fastnbt::Value::Compound(m) => m,
        _ => return "FAIL (top section)",
    };
    if top.get("Y") != Some(&fastnbt::Value::Byte(19)) {
        return "FAIL (top Y)";
    }
    match top.get("block_states") {
        Some(fastnbt::Value::Compound(bs)) => {
            let mono = match bs.get("palette") {
                Some(fastnbt::Value::List(l)) => {
                    l.len() == 1
                        && l[0] == fastnbt::Value::String("minecraft:air".into())
                }
                _ => false,
            };
            if !mono || bs.get("data").is_some() {
                return "FAIL (top section not monochrome air)";
            }
        }
        _ => return "FAIL (top block_states)",
    }
    // v3 material phase: block palettes name themselves through the BRIDGE
    // REGISTRY (the frozen base 22 at ids 0..21 plus the extended surface
    // states; v2 modules keep the frozen contract), and every biome palette
    // must sit inside the native biome name table.
    let default_reg = wgen_registry_strings();
    let registry: &[String] = registry.map(|v| v.as_slice()).unwrap_or(&default_reg);
    let empty_bio: Vec<String> = Vec::new();
    let biotab: &[String] = biome_names.map(|v| v.as_slice()).unwrap_or(&empty_bio);
    let mut biome_names_seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for sec in secs.iter() {
        if let fastnbt::Value::Compound(sm) = sec {
            if let Some(fastnbt::Value::Compound(bs)) = sm.get("block_states") {
                if let Some(fastnbt::Value::List(pal)) = bs.get("palette") {
                    for p in pal {
                        // mat3: a palette entry may be a full state compound
                        // {"Name": ..., "Properties": {...}} — the deco phase's
                        // material truth. The FULL state string (name + props) must
                        // sit inside the bridge registry either way.
                        let state = match p {
                            fastnbt::Value::String(name) => name.clone(),
                            fastnbt::Value::Compound(cm) => {
                                let Some(fastnbt::Value::String(nm)) = cm.get("Name") else {
                                    return "FAIL (palette entry type)";
                                };
                                let mut s = nm.clone();
                                if let Some(fastnbt::Value::Compound(props)) = cm.get("Properties") {
                                    let mut kvs: Vec<(String, String)> = props
                                        .iter()
                                        .filter_map(|(k, v)| match v {
                                            fastnbt::Value::String(vs) => {
                                                Some((k.clone(), vs.clone()))
                                            }
                                            _ => None,
                                        })
                                        .collect();
                                    kvs.sort();
                                    s.push('[');
                                    s.push_str(
                                        &kvs.iter()
                                            .map(|(k, v)| format!("{k}={v}"))
                                            .collect::<Vec<_>>()
                                            .join(","),
                                    );
                                    s.push(']');
                                }
                                s
                            }
                            _ => return "FAIL (palette entry type)",
                        };
                        if !registry.iter().any(|r| *r == state) {
                            return "FAIL (palette outside registry)";
                        }
                    }
                } else {
                    return "FAIL (palette missing)";
                }
            } else {
                return "FAIL (block_states missing)";
            }
            // biome palette audit (v3 payloads carry the REAL native grid)
            if let Some(fastnbt::Value::Compound(bio)) = sm.get("biomes") {
                if let Some(fastnbt::Value::List(pal)) = bio.get("palette") {
                    for p in pal {
                        if let fastnbt::Value::String(name) = p {
                            if !biotab.is_empty() && !biotab.iter().any(|b| b == name) {
                                return "FAIL (biome outside the native table)";
                            }
                            biome_names_seen.insert(name.as_str());
                        } else {
                            return "FAIL (biome palette entry type)";
                        }
                    }
                    // strict-width rule: a multi-biome section MUST carry the
                    // data array, a single-biome section MUST NOT
                    let has_data = bio.get("data").is_some();
                    if has_data != (pal.len() > 1) {
                        return "FAIL (biome data/palette width shape)";
                    }
                } else {
                    return "FAIL (biome palette missing)";
                }
            } else {
                return "FAIL (biomes missing)";
            }
        } else {
            return "FAIL (section not compound)";
        }
    }
    let _ = &biome_names_seen;
    // heightmaps: ELIDED (v0.9.139) — the Paper-observed on-disk shape:
    // the compound key present and EMPTY, the server rebuilds on load
    match root.get("Heightmaps") {
        Some(fastnbt::Value::Compound(hm)) => {
            if !hm.is_empty() {
                return "FAIL (heightmap shape)";
            }
        }
        _ => return "FAIL (Heightmaps missing)",
    }
    "PASS"
}
