//! chunkgen_regen (v0.9.134): the c-chunkky bridge priced end to end —
//! the auto-regen serve fallback (v0.9.133, DEFAULT OFF) driven by the
//! REAL native generator. `crussty_chunkgen_fill` (dlopen'd from
//! CGREGEN_LIB) fills the u16[98304] ABI buffer, `chunk_payload_from_blocks`
//! turns it into a vanilla-shaped chunk payload, the store's autoregen
//! serve step stores it through the LIVE pipeline and serves it; re-reads
//! are plain store hits. This is the first c-saves x c-chunkky co-run
//! proof: two modules, one store, no seed-regeneration anywhere — the
//! generator module is an OPTIONAL peer, absent .so means SKIP, never
//! failure.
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
//! heightmaps, Status full); nonzero otherwise.

use c_saves::store::{Cfg, Store, ST_AUTOREGEN};
use std::os::raw::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[path = "wgen/mod.rs"]
mod wgen;

const OUT_LEN: usize = 16 * 16 * 384; // 98304 u16 — the c-chunkky ABI buffer
const BLOCK_MIN_Y: i32 = -64;
const WORLD_HEIGHT: i32 = 384;

// ------------------------------------------------------------- dlopen ----

const RTLD_LOCAL: c_int = 0;
const RTLD_NOW: c_int = 2;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

struct Bridge {
    abi_version: unsafe extern "C" fn() -> u32,
    ctx_new: unsafe extern "C" fn(seed: i64, min_y: i32, height: i32) -> i64,
    ctx_free: unsafe extern "C" fn(ctx: i64),
    fill: unsafe extern "C" fn(ctx: i64, cx: i32, cz: i32, out: *mut u16, out_len: usize) -> i32,
    _handle: *mut c_void,
}

/// Resolve the four c-chunkky C-ABI symbols. Any missing symbol or a
/// failing dlopen is a HARD error here (panic) — this probe runs only when
/// CGREGEN_LIB is explicitly pointed at the built module, so a broken
/// library must be loud, not silently skipped.
unsafe fn resolve(path: &str) -> Bridge {
    let cpath = std::ffi::CString::new(path).expect("lib path");
    let h = dlopen(cpath.as_ptr(), RTLD_LOCAL | RTLD_NOW);
    if h.is_null() {
        panic!("dlopen({path}) failed — is this the c-chunkky relfast .so?");
    }
    unsafe fn sym(h: *mut c_void, name: &str, path: &str) -> *mut c_void {
        let c = std::ffi::CString::new(name).unwrap();
        let p = dlsym(h, c.as_ptr());
        if p.is_null() {
            panic!("symbol {name} missing in {path} — ABI drift against c-chunkky");
        }
        p
    }
    Bridge {
        abi_version: std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn() -> u32,
        >(sym(h, "crussty_chunkgen_abi_version", path)),
        ctx_new: std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(i64, i32, i32) -> i64,
        >(sym(h, "crussty_chunkgen_ctx_new", path)),
        ctx_free: std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(i64),
        >(sym(h, "crussty_chunkgen_ctx_free", path)),
        fill: std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(i64, i32, i32, *mut u16, usize) -> i32,
        >(sym(h, "crussty_chunkgen_fill", path)),
        _handle: h,
    }
}

fn env_parse<T: std::str::FromStr>(name: &str, dflt: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(dflt)
}

fn key_of(cx: i32, cz: i32) -> u64 {
    ((cx as u64) << 32) | (cz as u32 as u64)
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

    let bridge = unsafe { resolve(&lib) };
    let abi = unsafe { (bridge.abi_version)() };
    println!("c-chunkky bridge loaded: {lib} (abi v{abi})");

    let ctx = unsafe { (bridge.ctx_new)(seed, BLOCK_MIN_Y, WORLD_HEIGHT) };
    if ctx <= 0 {
        panic!("crussty_chunkgen_ctx_new({seed}, {BLOCK_MIN_Y}, {WORLD_HEIGHT}) = {ctx}");
    }
    println!("ctx_new: seed={seed} min_y={BLOCK_MIN_Y} height={WORLD_HEIGHT} -> ctx {ctx}");

    let cfg = Cfg { autoregen: true, ..Cfg::default() };
    let s = Store::open_cfg(&PathBuf::from(&dir), true, cfg).unwrap();

    let buf: Arc<Mutex<Box<[u16; OUT_LEN]>>> =
        Arc::new(Mutex::new(vec![0u16; OUT_LEN].into_boxed_slice().try_into().unwrap()));
    let fill = bridge.fill;
    s.set_autoregen_source(Some(Arc::new(move |key| {
        let cx = (key >> 32) as i32;
        let cz = key as u32 as i32;
        let mut b = buf.lock().unwrap();
        let rc = unsafe { fill(ctx, cx, cz, b.as_mut_ptr(), OUT_LEN) };
        if rc != 0 {
            panic!("crussty_chunkgen_fill({cx},{cz}) = {rc}");
        }
        // the bridge's payload half: u16 blocks -> vanilla-shaped NBT
        Some(wgen::chunk_payload_from_blocks(b.as_slice(), cx, cz))
    })));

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

    let audit = audit_payload(s2.read_chunk(key_of(0, 0)).as_deref());
    unsafe { (bridge.ctx_free)(ctx) };
    println!("payload class: {audit}");

    let ok = served == n
        && hits == n
        && reopen_ok == n
        && attempts == n as u64
        && stored == n as u64
        && audit == "PASS";
    println!(
        "=== chunkgen_regen: {} ===",
        if ok {
            "PASS — the c-chunkky bridge self-heals absent keys through the REAL generator"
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
/// the top section monochrome air, heightmaps present (37 longs each),
/// Status full.
fn audit_payload(payload: Option<&[u8]>) -> &'static str {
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
    // every section's palette must sit inside the frozen 22-block registry
    for sec in secs.iter() {
        if let fastnbt::Value::Compound(sm) = sec {
            if let Some(fastnbt::Value::Compound(bs)) = sm.get("block_states") {
                if let Some(fastnbt::Value::List(pal)) = bs.get("palette") {
                    for p in pal {
                        if let fastnbt::Value::String(name) = p {
                            if !wgen::CGREGISTRY.contains(&name.as_str()) {
                                return "FAIL (palette outside registry)";
                            }
                        } else {
                            return "FAIL (palette entry type)";
                        }
                    }
                } else {
                    return "FAIL (palette missing)";
                }
            } else {
                return "FAIL (block_states missing)";
            }
        } else {
            return "FAIL (section not compound)";
        }
    }
    // heightmaps: four standard maps, 37 longs each
    match root.get("Heightmaps") {
        Some(fastnbt::Value::Compound(hm)) => {
            for k in ["MOTION_BLOCKING", "WORLD_SURFACE", "OCEAN_FLOOR", "MOTION_BLOCKING_NO_LEAVES"] {
                match hm.get(k) {
                    Some(fastnbt::Value::LongArray(la)) if la.as_ref().len() == 37 => {}
                    _ => return "FAIL (heightmap shape)",
                }
            }
        }
        _ => return "FAIL (Heightmaps missing)",
    }
    "PASS"
}
