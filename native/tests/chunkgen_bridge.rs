//! v0.9.134: the c-chunkky bridge CONTRACT, pinned at store level.
//!
//! The bridge has two halves: the dlopen half (examples/chunkgen_regen.rs,
//! priced against the REAL .so when CGREGEN_LIB points at one) and the
//! payload half (wgen::chunk_payload_from_blocks). This test pins the
//! payload half against the store's auto-regen serve fallback: absent key
//! -> regenerated payload served byte-exact, stored through the LIVE
//! pipeline, re-read self-heals at BLOCK level.
//!
//! THE PALETTE TRAP (documented, do not "fix"): the store write path
//! normalizes palettes by frequency (dedup + zstd), so a re-read payload
//! is semantically-equal but NBT-INEQUAL to what was served — entries are
//! reordered (bedrock/deepslate swap) and `data` is remapped. Palette
//! ORDER is not part of the contract; the DECODED BLOCKS are. Everything
//! here compares block-level (section_names decode + bridge_equal), never
//! raw NBT equality on re-read. Only the FIRST serve is byte-exact (the
//! serve step returns the source's own bytes; the store inside keeps the
//! normalized form).
//!
//! wgen lives in examples/, so the payload half is reached via #[path]
//! against the REAL directory — integration tests are the only place a
//! cross-directory #[path] is honest (src/ aliases have tried and failed).

#[path = "../examples/wgen/mod.rs"]
mod wgen;

use c_saves::store::{Cfg, Store, ST_AUTOREGEN};
use fastnbt::Value;
use std::collections::HashMap as Map;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const OUT_LEN: usize = 16 * 16 * 384; // the c-chunkky fill buffer
const MIN_Y: i32 = -64;
const SEA: i32 = 63;

// frozen c-chunkky registry ids used by the synthetic fill
const ID_AIR: u16 = 0;
const ID_STONE: u16 = 1;
const ID_BEDROCK: u16 = 2;
const ID_WATER: u16 = 3;
const ID_GRASS: u16 = 4;
const ID_DIRT: u16 = 5;
const ID_DEEPSLATE: u16 = 6;
const ID_COPPER_ORE: u16 = 18;

fn idx(y: i32, z: usize, x: usize) -> usize {
    ((y - MIN_Y) as usize) * 256 + z * 16 + x
}

/// A vanilla-shaped synthetic stand-in for `crussty_chunkgen_fill`: bedrock
/// floor, deepslate band below y=0, stone with copper speckles, dirt/grass
/// skin, sea-level water. Same buffer layout the real .so writes.
fn blocks(cx: i32, cz: i32) -> Box<[u16; OUT_LEN]> {
    let v = vec![0u16; OUT_LEN];
    let mut b: Box<[u16; OUT_LEN]> = v.into_boxed_slice().try_into().unwrap();
    for z in 0..16usize {
        for x in 0..16usize {
            let col = wgen::splitmix(
                (cx as u64).wrapping_mul(0x9E37) ^ ((cz as u64) << 32) ^ ((z * 16 + x) as u64),
            );
            let h = 70 + (col % 30) as i32; // 70..99 — dry land above sea
            for y in MIN_Y..=319 {
                let id = if y <= -60 {
                    ID_BEDROCK // y=-64..-60
                } else if y < 0 {
                    ID_DEEPSLATE // y=-59..-1
                } else if y < h - 4 {
                    if wgen::splitmix((y as u64) ^ col ^ 0xC0) & 0x3F == 7 {
                        ID_COPPER_ORE
                    } else {
                        ID_STONE
                    }
                } else if y < h {
                    ID_DIRT
                } else if y == h {
                    ID_GRASS
                } else if y <= SEA {
                    ID_WATER
                } else {
                    ID_AIR
                };
                b[idx(y, z, x)] = id;
            }
        }
    }
    b
}

/// Decode a section's 4096 block names (no-straddle linear palette, 4-bit
/// minimum) — the block-level truth the contract actually protects.
fn section_names(sec: &Value) -> Vec<String> {
    let sm = match sec {
        Value::Compound(m) => m,
        _ => panic!("section not a compound"),
    };
    let bs = match sm.get("block_states") {
        Some(Value::Compound(b)) => b,
        _ => panic!("section without block_states"),
    };
    let palette: Vec<String> = match bs.get("palette") {
        Some(Value::List(l)) => l
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                // mat3: {"Name": ..., "Properties": {...}} full-state entries —
                // canonicalized back to name[k=v,...] (props sorted) so any
                // state drift is caught by the list comparison
                Value::Compound(cm) => {
                    let name = match cm.get("Name") {
                        Some(Value::String(s)) => s.clone(),
                        _ => panic!("palette compound without Name"),
                    };
                    match cm.get("Properties") {
                        Some(Value::Compound(props)) if !props.is_empty() => {
                            let mut kvs: Vec<(String, String)> = props
                                .iter()
                                .filter_map(|(k, v)| match v {
                                    Value::String(vs) => Some((k.clone(), vs.clone())),
                                    _ => None,
                                })
                                .collect();
                            kvs.sort();
                            format!(
                                "{}[{}]",
                                name,
                                kvs.iter()
                                    .map(|(k, v)| format!("{k}={v}"))
                                    .collect::<Vec<_>>()
                                    .join(",")
                            )
                        }
                        _ => name,
                    }
                }
                _ => panic!("palette entry not a string"),
            })
            .collect(),
        _ => panic!("section without palette"),
    };
    if palette.len() == 1 {
        return vec![palette[0].clone(); 4096];
    }
    let data: &[i64] = match bs.get("data") {
        Some(Value::LongArray(la)) => la.as_ref(),
        _ => panic!("linear palette without a data array"),
    };
    let bits = wgen::bits_for(palette.len()).max(4);
    let per = (64 / bits) as usize;
    let mask = (1u64 << bits) - 1;
    let mut names = Vec::with_capacity(4096);
    'outer: for l in data {
        let v = *l as u64;
        for i in 0..per {
            if names.len() == 4096 {
                break 'outer;
            }
            names.push(palette[((v >> (i * bits as usize)) & mask) as usize].clone());
        }
    }
    assert_eq!(names.len(), 4096, "section decode must fill 4096 voxels");
    names
}

fn as_compound(v: &Value) -> Option<&Map<String, Value>> {
    if let Value::Compound(m) = v {
        Some(m)
    } else {
        None
    }
}

/// Block-level semantic equality of two bridge payloads: identity fields,
/// Heightmaps (elided — empty compounds, still equal-checked), PostProcessing
/// and the DECODED BLOCKS of all 24 sections. Palette order deliberately
/// ignored — the write path normalizes it (see the module doc).
fn bridge_equal(a: &[u8], b: &[u8]) -> bool {
    let va: Value = match fastnbt::from_bytes(a) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let vb: Value = match fastnbt::from_bytes(b) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let (ma, mb) = match (&va, &vb) {
        (Value::Compound(x), Value::Compound(y)) => (x, y),
        _ => return false,
    };
    for k in ["DataVersion", "yPos", "Status", "lastUpdate", "InhabitedTime", "block_entities"] {
        if ma.get(k) != mb.get(k) {
            return false;
        }
    }
    let (ha, hb) = match (ma.get("Heightmaps"), mb.get("Heightmaps")) {
        (Some(h1), Some(h2)) => (h1, h2),
        _ => return false,
    };
    if ha != hb {
        return false;
    }
    let (pa, pb) = match (ma.get("PostProcessing"), mb.get("PostProcessing")) {
        (Some(p1), Some(p2)) => (p1, p2),
        _ => return false,
    };
    if pa != pb {
        return false;
    }
    let (sa, sb) = match (ma.get("sections"), mb.get("sections")) {
        (Some(Value::List(s1)), Some(Value::List(s2))) if s1.len() == s2.len() => (s1, s2),
        _ => return false,
    };
    for (s1, s2) in sa.iter().zip(sb.iter()) {
        if section_names(s1) != section_names(s2) {
            return false;
        }
    }
    true
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()))
}

/// The full contract in one test: bridge payload class + store serve +
/// normalized re-read (block-level self-heal) + reopen durability.
#[test]
fn autoregen_chunkgen_bridge_payload_class() {
    let (cx, cz) = (9, 13);
    let buf = blocks(cx, cz);
    let pay = wgen::chunk_payload_from_blocks(buf.as_slice(), cx, cz);

    // --- structural class of the payload, straight from the bridge ---
    let root: Value = fastnbt::from_bytes(&pay).expect("bridge payload parses");
    let m = match &root {
        Value::Compound(m) => m,
        _ => panic!("root not compound"),
    };
    assert_eq!(m.get("DataVersion"), Some(&Value::Int(4189)));
    assert_eq!(m.get("yPos"), Some(&Value::Int(-4)));
    assert_eq!(m.get("Status"), Some(&Value::String("minecraft:full".into())));
    let secs = match m.get("sections") {
        Some(Value::List(l)) => l,
        _ => panic!("no sections list"),
    };
    assert_eq!(secs.len(), 24, "24 sections for the -64..319 world");
    // top section (Y=19): monochrome air, no data array
    let top = match &secs[23] {
        Value::Compound(t) => t,
        _ => panic!("top section"),
    };
    assert_eq!(top.get("Y"), Some(&Value::Byte(19)));
    let tbs = match top.get("block_states") {
        Some(Value::Compound(b)) => b,
        _ => panic!("top block_states"),
    };
    assert_eq!(
        tbs.get("palette"),
        Some(&Value::List(vec![Value::String("minecraft:air".into())]))
    );
    assert!(tbs.get("data").is_none(), "monochrome section omits data");
    // floor: bedrock y=-64..-60 (dy=0..4), deepslate band begins at y=-59
    let floor = section_names(&secs[0]);
    assert_eq!(floor[0], "minecraft:bedrock", "y=-64 bedrock");
    assert_eq!(floor[4 * 256], "minecraft:bedrock", "y=-60 bedrock");
    assert_eq!(floor[5 * 256], "minecraft:deepslate", "y=-59 deepslate");
    // registry discipline: every palette name sits inside the frozen 22
    for (i, s) in secs.iter().enumerate() {
        let sm = as_compound(s).unwrap();
        let bs = as_compound(sm.get("block_states").unwrap()).unwrap();
        let pal = match bs.get("palette") {
            Some(Value::List(l)) => l.clone(),
            _ => panic!("palette missing in section {i}"),
        };
        for p in &pal {
            match p {
                Value::String(name) => assert!(
                    wgen::CGREGISTRY.contains(&name.as_str()),
                    "{name} outside the frozen registry"
                ),
                _ => panic!("palette entry not a string"),
            }
        }
    }
    // heightmaps: elided — the Paper-observed on-disk shape, empty compound
    let hm = as_compound(m.get("Heightmaps").unwrap()).unwrap();
    assert!(
        hm.is_empty(),
        "bridge payloads must ship the elided (empty) Heightmaps compound"
    );

    // --- the store loop: serve, store, self-heal ---
    let dir = fresh_dir("cgregen-bridge");
    let cfg = Cfg { autoregen: true, ..Cfg::default() };
    let s = Store::open_cfg(&dir, true, cfg).unwrap();
    let key = wgen::key(cx, cz);
    let src = pay.clone();
    s.set_autoregen_source(Some(Arc::new(move |_k| Some(src.clone()))));

    // FIRST serve: byte-exact (the serve step returns the source's bytes)
    let served = s.read_chunk(key).expect("absent key regenerates and serves");
    assert_eq!(served, pay, "first serve must be byte-exact");
    assert!(ST_AUTOREGEN.0.load(Ordering::Relaxed) >= 1, "attempts counted");
    assert!(ST_AUTOREGEN.1.load(Ordering::Relaxed) >= 1, "stored counted");

    // RE-READ: normalized palette (NBT-inequal by design) — block-level equal
    let reread = s.read_chunk(key).expect("self-healed store hit");
    assert!(
        bridge_equal(&pay, &reread),
        "re-read must decode to identical blocks (palette order is not contract)"
    );

    // durability: reopen with the flag OFF — the chunk is stored content now
    s.sync();
    drop(s);
    let cfg2 = Cfg { autoregen: false, ..Cfg::default() };
    let s2 = Store::open_cfg(&dir, true, cfg2).unwrap();
    let reread2 = s2.read_chunk(key).expect("stored chunk survives reopen");
    assert!(bridge_equal(&pay, &reread2), "reopen serves the same blocks");
}

/// The bridge payload shares the ROOT CLASS of the wgen chunk family — the
/// same root key set (blending_data on the same (cx^cz)%5 pattern), same
/// DataVersion / yPos / Status, same section count.
#[test]
fn bridge_payload_shares_the_wgen_class() {
    let (cx, cz) = (2, 5); // (cx^cz)%5 = 7%5 = 2 — no blending_data, both sides
    let buf = blocks(cx, cz);
    let bridge = wgen::chunk_payload_from_blocks(buf.as_slice(), cx, cz);
    let world = wgen::World::new(0xC0FFEE);
    let wgenp = wgen::chunk_payload(&world, cx, cz, 0);

    let vb: Value = fastnbt::from_bytes(&bridge).unwrap();
    let vw: Value = fastnbt::from_bytes(&wgenp).unwrap();
    let (mb, mw) = match (&vb, &vw) {
        (Value::Compound(a), Value::Compound(b)) => (a, b),
        _ => panic!("both roots compound"),
    };
    let mut keys_b: Vec<&String> = mb.keys().collect();
    let mut keys_w: Vec<&String> = mw.keys().collect();
    keys_b.sort();
    keys_w.sort();
    assert_eq!(keys_b, keys_w, "bridge and wgen share the root key class");
    assert_eq!(mb.get("DataVersion"), mw.get("DataVersion"));
    assert_eq!(mb.get("yPos"), mw.get("yPos"));
    assert_eq!(mb.get("Status"), mw.get("Status"));
    match (mb.get("sections"), mw.get("sections")) {
        (Some(Value::List(a)), Some(Value::List(b))) => assert_eq!(a.len(), b.len()),
        _ => panic!("sections lists"),
    }
}
