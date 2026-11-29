//! regen (v0.9.137): the LIVE attach half of the c-chunkky bridge.
//!
//! The bridge has two halves. The payload half — `chunk_payload_from_blocks`
//! (+ the frozen registry and the vanilla-format bit packers) — moved here
//! from examples/wgen so the store probes AND the live agent process share
//! ONE source of truth. The dlopen half — `Bridge`/`enable`/`maybe_attach_live`
//! — resolves the four c-chunkky C-ABI symbols (`crussty_chunkgen_abi_version`
//! = 2, `crussty_chunkgen_ctx_new/free`, `crussty_chunkgen_fill`), creates the
//! generator context and registers it as the store's autoregen serve source
//! (the v0.9.133 fallback, DEFAULT OFF).
//!
//! The LIVE contract (engine::Registry::attach, kind == "region"):
//!   CSAVES_AUTOREGEN=1            the opt-in flag (Cfg::from_env, default off)
//!   CSAVES_REGEN_LIB=<path>       the c-chunkky libcrussty_chunkgen.so
//!   CSAVES_REGEN_SEED=<i64>       world seed (default 0xC0FFEE)
//! Flag without a lib: the fallback stays a no-op — the generator module is
//! optional by design, absence is logged once, never a failure. An EXPLICIT
//! lib that fails to resolve or breaks the frozen ABI is a panic: opt-in
//! must never degrade silently.

use crate::store::Store;
use fastnbt::{IntArray, LongArray, Value};
use std::collections::HashMap as Map;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex};

const BLOCK_MIN_Y: i32 = -64;
const OUT_LEN: usize = 16 * 16 * 384; // 98304 u16 — the c-chunkky ABI buffer
pub const SEA: i32 = 63;
pub const MIN_SEC: i32 = -4; // Y=-4..19 => blocks -64..319
pub const MAX_SEC: i32 = 19;
pub const NSEC: usize = (MAX_SEC - MIN_SEC + 1) as usize;

/// The frozen c-chunkky block registry (c-chunkky/block_registry.txt, order
/// is fixed by the module: index = the u16 id `crussty_chunkgen_fill`
/// writes). 22 blocks cover the generator's terrain surface (noise/surface/
/// carvers phase); features/decoration and the biome grid stay on the Java
/// side of the module, so a bridge payload is a plains-stub chunk of these
/// ids — the ABI documents that openly, nothing is hidden.
pub const CGREGISTRY: [&str; 22] = [
    "minecraft:air",
    "minecraft:stone",
    "minecraft:bedrock",
    "minecraft:water",
    "minecraft:grass_block",
    "minecraft:dirt",
    "minecraft:deepslate",
    "minecraft:sand",
    "minecraft:gravel",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
    "minecraft:tuff",
    "minecraft:sandstone",
    "minecraft:clay",
    "minecraft:powder_snow",
    "minecraft:ice",
    "minecraft:lava",
    "minecraft:copper_ore",
    "minecraft:raw_copper_block",
    "minecraft:deepslate_iron_ore",
    "minecraft:raw_iron_block",
];

// ------------------------------------------------------------- packing -----

pub fn bits_for(n: usize) -> u32 {
    let mut b = 1u32;
    while (1usize << b) < n {
        b += 1;
    }
    b
}

/// 1.16+ no-straddle packing: entries never cross long boundaries.
pub fn pack(entries: &[u8], bits: u32) -> Vec<i64> {
    let per = (64 / bits) as usize;
    entries
        .chunks(per)
        .map(|c| {
            let mut v: u64 = 0;
            for (i, e) in c.iter().enumerate() {
                v |= (*e as u64) << (i * bits as usize);
            }
            v as i64
        })
        .collect()
}

/// Pack 9-bit heightmap entries (7 per long, no-straddle) -> 37 longs.
pub fn pack_hmap(entries: &[u32]) -> Vec<i64> {
    let bits = 9u32;
    let per = (64 / bits) as usize;
    entries
        .chunks(per)
        .map(|c| {
            let mut v: u64 = 0;
            for (i, e) in c.iter().enumerate() {
                v |= (*e as u64) << (i * bits as usize);
            }
            v as i64
        })
        .collect()
}

// ------------------------------------------------------ payload half -------

/// Half of the c-chunkky bridge: a native u16[98304] block array — the
/// `crussty_chunkgen_fill` ABI buffer, layout `(y-BLOCK_MIN_Y)*256 + z*16
/// + x` with BLOCK_MIN_Y=-64 — becomes a vanilla-shaped chunk payload of
/// the same root class the worldgen probes emit: DataVersion 4189, yPos=-4,
/// 24 sections, per-section first-seen palettes over the YZX voxel order
/// (vanilla iteration), 4-bit minimum linear palettes, no-straddle packing,
/// monochrome sections omitting the data array, the four standard
/// heightmaps (water counts in the column scan, absolute-y+1 convention),
/// empty PostProcessing, empty block_entities and the blending_data block
/// on the (cx^cz)%5 pattern. SkyLight is omitted everywhere — vanilla
/// relights on load, the same shape a genuine worldgen autosave produces.
/// A fill id outside the frozen registry is a hard contract breach: panic,
/// never silently remap.
pub fn chunk_payload_from_blocks(blocks: &[u16], cx: i32, cz: i32) -> Vec<u8> {
    assert_eq!(blocks.len(), OUT_LEN, "c-chunkky fill buffer must be 98304 u16");
    let idx = |y: i32, z: usize, x: usize| -> usize {
        ((y - BLOCK_MIN_Y) as usize) * 256 + z * 16 + x
    };

    // column scan: highest non-air y + 1 per column; water counts in
    let mut heights = [0i32; 256];
    for z in 0..16usize {
        for x in 0..16usize {
            let mut h = BLOCK_MIN_Y;
            for y in (BLOCK_MIN_Y..=319).rev() {
                if blocks[idx(y, z, x)] != 0 {
                    h = y + 1;
                    break;
                }
            }
            heights[z * 16 + x] = h;
        }
    }

    let mut sections: Vec<Value> = Vec::with_capacity(NSEC);
    for sy in MIN_SEC..=MAX_SEC {
        let base = sy * 16;
        // first-seen palette over the section's 4096 voxels, YZX order
        // (vanilla iteration: dy outer, then z, then x)
        let mut slot_of = [0xFFu8; 22];
        let mut next_slot = 0u8;
        let mut entries: Vec<u8> = Vec::with_capacity(4096);
        for dy in 0..16 {
            let y = base + dy;
            for z in 0..16usize {
                for x in 0..16usize {
                    let id = blocks[idx(y, z, x)] as usize;
                    let slot = if id >= 22 {
                        panic!(
                            "c-chunkky fill produced block id {id} outside the frozen 22-block registry"
                        );
                    } else if slot_of[id] == 0xFF {
                        slot_of[id] = next_slot;
                        next_slot += 1;
                        slot_of[id]
                    } else {
                        slot_of[id]
                    };
                    entries.push(slot);
                }
            }
        }
        let mut by_slot = vec![""; next_slot as usize];
        for (id, &sl) in slot_of.iter().enumerate() {
            if sl != 0xFF {
                by_slot[sl as usize] = CGREGISTRY[id];
            }
        }

        let mut sec: Map<String, Value> = Map::new();
        sec.insert("Y".to_string(), Value::Byte(sy as i8));
        let mut biomes: Map<String, Value> = Map::new();
        biomes.insert(
            "palette".to_string(),
            Value::List(vec![Value::String("minecraft:plains".into())]),
        );
        sec.insert("biomes".to_string(), Value::Compound(biomes));

        let mut bs: Map<String, Value> = Map::new();
        let palette: Vec<Value> =
            by_slot.iter().map(|k| Value::String(k.to_string())).collect();
        bs.insert("palette".to_string(), Value::List(palette));
        if by_slot.len() > 1 {
            let bits = bits_for(by_slot.len()).max(4);
            bs.insert(
                "data".to_string(),
                Value::LongArray(LongArray::new(pack(&entries, bits))),
            );
        }
        sec.insert("block_states".to_string(), Value::Compound(bs));
        sections.push(Value::Compound(sec));
    }

    // heightmaps: entries are absolute y + 1, water counts as the column's top
    let mut hm_mb = [0u32; 256];
    let mut hm_ws = [0u32; 256];
    for i in 0..256 {
        let h = heights[i];
        let top = h.max(SEA);
        hm_mb[i] = (top + 1).max(1) as u32;
        hm_ws[i] = (h + 1).max(1) as u32;
    }
    let mut hms: Map<String, Value> = Map::new();
    hms.insert(
        "MOTION_BLOCKING".to_string(),
        Value::LongArray(LongArray::new(pack_hmap(&hm_mb))),
    );
    hms.insert(
        "WORLD_SURFACE".to_string(),
        Value::LongArray(LongArray::new(pack_hmap(&hm_ws))),
    );
    hms.insert(
        "OCEAN_FLOOR".to_string(),
        Value::LongArray(LongArray::new(pack_hmap(&hm_ws))),
    );
    hms.insert(
        "MOTION_BLOCKING_NO_LEAVES".to_string(),
        Value::LongArray(LongArray::new(pack_hmap(&hm_mb))),
    );

    let mut root: Map<String, Value> = Map::new();
    root.insert("DataVersion".to_string(), Value::Int(4189));
    root.insert("yPos".to_string(), Value::Int(MIN_SEC));
    root.insert("Status".to_string(), Value::String("minecraft:full".into()));
    root.insert("lastUpdate".to_string(), Value::Long(0));
    root.insert(
        "InhabitedTime".to_string(),
        Value::Long(((cx as i64 * 31 + cz as i64 * 17) % 937) as i64),
    );
    root.insert("sections".to_string(), Value::List(sections));
    root.insert("Heightmaps".to_string(), Value::Compound(hms));
    root.insert(
        "PostProcessing".to_string(),
        Value::List((0..NSEC).map(|_| Value::List(Vec::new())).collect()),
    );
    // the native generator emits no block entities (its terrain phase owns
    // no containers) — the key is present with an empty list so the payload
    // shares the root class of every worldgen payload variant
    root.insert("block_entities".to_string(), Value::List(Vec::new()));

    if (cx ^ cz) % 5 == 0 {
        let mut bl: Map<String, Value> = Map::new();
        bl.insert("min_section_height".to_string(), Value::Int(MIN_SEC));
        bl.insert("sections_count".to_string(), Value::Int(NSEC as i32));
        bl.insert("old_noise".to_string(), Value::Byte(0));
        bl.insert(
            "section_pos_heights".to_string(),
            Value::IntArray(IntArray::new(
                (0..NSEC)
                    .map(|i| (MIN_SEC + i as i32) * 16 + heights[(i * 5) % 256] / 2)
                    .collect(),
            )),
        );
        root.insert("blending_data".to_string(), Value::Compound(bl));
    }

    fastnbt::to_bytes(&Value::Compound(root)).unwrap()
}

// -------------------------------------------------------- dlopen half ------

const RTLD_LOCAL: c_int = 0;
const RTLD_NOW: c_int = 2;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// A resolved c-chunkky generator: the dlopen handle stays loaded for the
/// process lifetime (intentionally never unloaded — the context the live
/// closure calls into must outlive every store clone), `free_ctx` releases
/// the generator context when the caller knows the store is gone.
pub struct Bridge {
    /// The frozen ABI the bridge was resolved against (2).
    pub abi: u32,
    /// The generator context handle (i64 per the C ABI; > 0 on success).
    pub ctx: i64,
    /// The library path the bridge was loaded from.
    pub lib: String,
    handle: *mut c_void,
    ctx_free: unsafe extern "C" fn(i64),
    ctx_new: unsafe extern "C" fn(i64, i32, i32) -> i64,
    fill: unsafe extern "C" fn(i64, i32, i32, *mut u16, usize) -> i32,
}

// The handle is a dlopen token (no thread-bound state); the generator
// context is documented thread-safe (fill takes an explicit out buffer).
unsafe impl Send for Bridge {}
unsafe impl Sync for Bridge {}

impl Bridge {
    /// Release the generator context. The dlopen handle intentionally stays
    /// for the process lifetime.
    pub fn free_ctx(&self) {
        unsafe { (self.ctx_free)(self.ctx) }
    }
}

/// Resolve the four c-chunkky C-ABI symbols. Any missing symbol or a failing
/// dlopen is a hard `Err` — the caller decides loudness (the LIVE attach
/// panics: an explicitly pointed library must not fail quietly).
fn resolve(path: &str) -> Result<Bridge, String> {
    let cpath = std::ffi::CString::new(path).map_err(|_| "lib path has no NUL form".to_string())?;
    let h = unsafe { dlopen(cpath.as_ptr(), RTLD_LOCAL | RTLD_NOW) };
    if h.is_null() {
        return Err(format!("dlopen({path}) failed — is this the c-chunkky chunkgen .so?"));
    }
    let sym = |name: &str| -> Result<*mut c_void, String> {
        let c = std::ffi::CString::new(name).unwrap();
        let p = unsafe { dlsym(h, c.as_ptr()) };
        if p.is_null() {
            return Err(format!(
                "symbol {name} missing in {path} — ABI drift against c-chunkky"
            ));
        }
        Ok(p)
    };
    let abi_version = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> u32>(
            sym("crussty_chunkgen_abi_version")?,
        )
    };
    let ctx_new = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(i64, i32, i32) -> i64>(
            sym("crussty_chunkgen_ctx_new")?,
        )
    };
    let ctx_free = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(i64)>(
            sym("crussty_chunkgen_ctx_free")?,
        )
    };
    let fill = unsafe {
        std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(i64, i32, i32, *mut u16, usize) -> i32,
        >(sym("crussty_chunkgen_fill")?)
    };
    let abi = unsafe { abi_version() };
    if abi != 2 {
        return Err(format!(
            "c-chunkky chunkgen ABI v{abi}, the bridge pins the frozen v2 contract"
        ));
    }
    Ok(Bridge {
        abi,
        ctx: 0, // assigned by enable() after ctx_new
        lib: path.to_string(),
        handle: h,
        ctx_free,
        ctx_new,
        fill,
    })
}

/// Register the c-chunkky generator as `store`'s autoregen serve source:
/// resolve the .so (frozen ABI v2), create the context, and from now on
/// every absent-key read goes `fill -> chunk_payload_from_blocks -> store
/// -> serve`. The fill buffer is shared across closure callers (one
/// generator context, Mutex-guarded scratch).
pub fn enable(
    store: &Arc<Store>,
    lib: &str,
    seed: i64,
    min_y: i32,
    height: i32,
) -> Result<Bridge, String> {
    let mut b = resolve(lib)?;
    let ctx = unsafe { (b.ctx_new)(seed, min_y, height) };
    if ctx <= 0 {
        return Err(format!(
            "crussty_chunkgen_ctx_new({seed}, {min_y}, {height}) = {ctx}"
        ));
    }
    b.ctx = ctx;

    let fill = b.fill;
    let buf: Arc<Mutex<Box<[u16; OUT_LEN]>>> =
        Arc::new(Mutex::new(vec![0u16; OUT_LEN].into_boxed_slice().try_into().unwrap()));
    let ctx_handle = ctx;
    store.set_autoregen_source(Some(Arc::new(move |key| {
        let cx = (key >> 32) as i32;
        let cz = key as u32 as i32;
        let mut scratch = buf.lock().unwrap();
        let rc = unsafe { fill(ctx_handle, cx, cz, scratch.as_mut_ptr(), OUT_LEN) };
        if rc != 0 {
            panic!("crussty_chunkgen_fill({cx},{cz}) = {rc}");
        }
        // the bridge's payload half: u16 blocks -> vanilla-shaped NBT
        Some(chunk_payload_from_blocks(scratch.as_slice(), cx, cz))
    })));
    Ok(b)
}

/// The LIVE attach contract, called by `engine::Registry::attach` for
/// kind == "region" (and by the probes to prove the exact same path).
///
/// * `CSAVES_AUTOREGEN` off  -> nothing (DEFAULT OFF).
/// * flag on, no lib        -> one honest log line, the fallback stays a
///   no-op (the generator module is optional by design).
/// * flag on, lib resolves   -> the bridge arms; one log line with abi/ctx.
/// * flag on, lib broken     -> panic (opt-in must never degrade silently).
pub fn maybe_attach_live(store: &Arc<Store>, kind: &str) {
    if kind != "region" {
        return; // autoregen is a region-store concept: entities/POI stores
                // have no regenerable world content
    }
    let on = std::env::var("CSAVES_AUTOREGEN")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    if !on {
        return;
    }
    let lib = std::env::var("CSAVES_REGEN_LIB").unwrap_or_default();
    if lib.is_empty() {
        eprintln!(
            "[c-saves] autoregen: flag ON but CSAVES_REGEN_LIB absent — the serve fallback stays a no-op (the generator module is optional by design)"
        );
        return;
    }
    let seed: i64 = std::env::var("CSAVES_REGEN_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0xC0FFEE);
    match enable(store, &lib, seed, BLOCK_MIN_Y, 384) {
        Ok(b) => eprintln!(
            "[c-saves] autoregen bridge: {} abi v{} ctx {} seed {seed} — absent region keys self-heal through the REAL generator",
            b.lib, b.abi, b.ctx
        ),
        Err(e) => panic!("[c-saves] autoregen bridge enable FAILED: {e}"),
    }
}
