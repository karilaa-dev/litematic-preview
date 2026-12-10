use fastnbt::{nbt, ByteArray, IntArray, SerOpts, Value};
use flate2::{write::GzEncoder, Compression};
use litematic_core::{embedded, parse, parse_quick, Quick};
use std::{io::Write, sync::atomic::AtomicBool};

static RUN: AtomicBool = AtomicBool::new(false);

fn emit(v: &Value, root: &str) -> Vec<u8> {
    let raw = fastnbt::to_bytes_with_opts(v, SerOpts::new().root_name(root)).unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&raw).unwrap();
    gz.finish().unwrap()
}

fn varints(values: &[u32]) -> ByteArray {
    let mut out = Vec::new();
    for &v in values {
        let mut v = v;
        loop {
            let b = (v & 0x7F) as i8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | -128);
        }
    }
    ByteArray::new(out)
}

// 2 × 2 × 2: X first, then Z, then Y. Index 200 needs a two-byte varint.
const DATA: [u32; 8] = [1, 0, 200, 0, 0, 0, 0, 1];

fn v2() -> Value {
    nbt!({
        "Version": 2,
        "DataVersion": 3955,
        "Width": 2i16, "Height": 2i16, "Length": 2i16,
        "Offset": IntArray::new(vec![5, -3, 7]),
        "PaletteMax": 3,
        "Palette": {
            "minecraft:air": 0,
            "minecraft:oak_stairs[facing=east,half=bottom]": 1,
            "stone": 200,
        },
        "BlockData": varints(&DATA),
        "BlockEntities": [],
    })
}

fn check(scene: &litematic_core::Scene) {
    assert_eq!(scene.bounds(), Some(([5, -3, 7], [6, -2, 8])));
    let at = |x, y, z| &scene.palette[scene.block_at([5 + x, -3 + y, 7 + z]) as usize];
    let stairs = at(0, 0, 0);
    assert_eq!(stairs.name, "minecraft:oak_stairs");
    assert_eq!(stairs.properties["facing"], "east");
    assert_eq!(at(0, 0, 1).name, "minecraft:stone");
    assert_eq!(at(1, 0, 0).name, "minecraft:air");
    assert_eq!(at(1, 1, 1).name, "minecraft:oak_stairs");
}

#[test]
fn reads_v2_with_named_root() {
    let bytes = emit(&v2(), "Schematic");
    check(&parse(&bytes, &RUN).unwrap());
    assert!(embedded(&bytes, &RUN).unwrap().is_none());
    assert!(matches!(
        parse_quick(&bytes, &RUN).unwrap(),
        Quick::Scene(_)
    ));
    // Some writers leave the root unnamed.
    check(&parse(&emit(&v2(), ""), &RUN).unwrap());
}

#[test]
fn reads_v3_nested_blocks_container() {
    let doc = nbt!({
        "Schematic": {
            "Version": 3,
            "DataVersion": 4189,
            "Width": 2i16, "Height": 2i16, "Length": 2i16,
            "Offset": IntArray::new(vec![5, -3, 7]),
            "Metadata": {"Name": "test", "Date": 0i64},
            "Blocks": {
                "Palette": {
                    "minecraft:air": 0,
                    "minecraft:oak_stairs[facing=east,half=bottom]": 1,
                    "minecraft:stone": 200,
                },
                "Data": varints(&DATA),
                "BlockEntities": [{"Id": "minecraft:chest", "Pos": IntArray::new(vec![0, 0, 0])}],
            },
            "Biomes": {
                "Palette": {"minecraft:plains": 0},
                "Data": varints(&[0; 4]),
            },
        }
    });
    check(&parse(&emit(&doc, ""), &RUN).unwrap());
}

#[test]
fn rejects_malformed_sponge_data() {
    let bad = |f: &dyn Fn(&mut std::collections::HashMap<String, Value>)| {
        let mut doc = v2();
        let Value::Compound(map) = &mut doc else {
            unreachable!()
        };
        f(map);
        parse(&emit(&doc, "Schematic"), &RUN).is_err()
    };
    assert!(bad(&|m| {
        m.insert("BlockData".into(), Value::ByteArray(varints(&DATA[..7])));
    }));
    assert!(bad(&|m| {
        m.insert(
            "BlockData".into(),
            Value::ByteArray(varints(&[1, 0, 5, 0, 0, 0, 0, 1])),
        );
    }));
    assert!(bad(&|m| {
        m.insert("BlockData".into(), Value::ByteArray(varints(&[0; 9])));
    }));
    assert!(bad(&|m| {
        m.insert("Version".into(), Value::Int(4));
    }));
    assert!(bad(&|m| {
        m.insert("DataVersion".into(), Value::Int(1343));
    }));
    assert!(bad(&|m| {
        m.remove("Width");
    }));
    assert!(bad(&|m| {
        m.insert("Width".into(), Value::Short(0));
    }));
    assert!(bad(&|m| {
        m.insert("Width".into(), Value::Short(-1));
        m.insert("Height".into(), Value::Short(-1));
        m.insert("Length".into(), Value::Short(-1));
    }));
    // Offset overflow / outside supported world bounds.
    assert!(bad(&|m| {
        m.insert(
            "Offset".into(),
            Value::IntArray(IntArray::new(vec![i32::MAX, 0, 0])),
        );
    }));
    assert!(bad(&|m| {
        m.insert(
            "Offset".into(),
            Value::IntArray(IntArray::new(vec![40_000_000, 0, 0])),
        );
    }));
    // Duplicate palette index.
    assert!(bad(&|m| {
        m.insert(
            "Palette".into(),
            nbt!({"minecraft:air": 0, "minecraft:stone": 1, "minecraft:dirt": 1}),
        );
    }));
    // Empty property key or value.
    assert!(bad(&|m| {
        m.insert(
            "Palette".into(),
            nbt!({"minecraft:air": 0, "minecraft:stone[=foo]": 1}),
        );
    }));
    // 5-byte varint with high bits set in the 5th byte (overflows u32).
    assert!(bad(&|m| {
        let mut raw = vec![-128i8, -128, -128, -128, 0x10];
        raw.extend(std::iter::repeat_n(0i8, 7));
        m.insert("BlockData".into(), Value::ByteArray(ByteArray::new(raw)));
    }));
}

#[test]
fn reads_v1_without_optional_fields_and_normalizes_air_variants() {
    let doc = nbt!({
        "Version": 1,
        "Width": 2i16, "Height": 1i16, "Length": 2i16,
        "Palette": {
            "minecraft:cave_air": 0,
            "minecraft:void_air": 1,
            "minecraft:structure_void": 2,
            "minecraft:stone": 3,
        },
        "BlockData": varints(&[0, 1, 2, 3]),
    });
    let scene = parse(&emit(&doc, "Schematic"), &RUN).unwrap();
    assert_eq!(scene.version, 1);
    assert_eq!(scene.data_version, 1519);
    assert_eq!(scene.bounds(), Some(([0, 0, 0], [1, 0, 1])));
    assert_eq!(scene.block_at([0, 0, 0]), 0);
    assert_eq!(scene.block_at([1, 0, 0]), 0);
    assert_eq!(scene.block_at([0, 0, 1]), 0);
    assert_eq!(
        scene.palette[scene.block_at([1, 0, 1]) as usize].name,
        "minecraft:stone"
    );
    assert_eq!(
        scene.stats(),
        litematic_core::SceneStats {
            blocks: 1,
            size: [2, 1, 2],
        }
    );
}

#[test]
fn large_sponge_downsamples_on_the_fly() {
    // 256 x 256 x 260 = 17,039,360 cells (> MAX_CELLS) -> downsampled at scale = 2.
    let (w, h, l) = (256usize, 256usize, 260usize);
    let volume = w * h * l;
    let mut data = vec![0i8; volume];
    data[0] = 1;
    data[volume - 1] = 1;
    let doc = nbt!({
        "Version": 2,
        "DataVersion": 3955,
        "Width": w as i16, "Height": h as i16, "Length": l as i16,
        "Palette": {
            "minecraft:air": 0,
            "minecraft:stone": 1,
        },
        "BlockData": ByteArray::new(data),
    });
    let scene = parse(&emit(&doc, "Schematic"), &RUN).unwrap();
    let reg = &scene.regions[0];
    assert_eq!(reg.scale, 2);
    assert_eq!(reg.raw_size, [256, 256, 260]);
    assert_eq!(reg.size, [128, 128, 130]);
    assert_eq!(scene.stats().blocks, 2);
    assert_eq!(scene.stats().size, [256, 256, 260]);
}

/// A 40 × 30 × 50 block grid using palette indices up to 300 (two-byte varints).
fn varied_blocks() -> (Value, ByteArray) {
    let mut palette = std::collections::HashMap::new();
    palette.insert("minecraft:air".to_string(), Value::Int(0));
    palette.insert(
        "minecraft:oak_stairs[facing=east,half=bottom]".to_string(),
        Value::Int(1),
    );
    for i in 2..=300 {
        palette.insert(format!("mod:block_{i}"), Value::Int(i));
    }
    let data: Vec<u32> = (0..40 * 30 * 50u32)
        .map(|i| match i % 7 {
            0 | 3 => 0,
            1 => 1,
            _ => 2 + (i / 7) % 299,
        })
        .collect();
    (Value::Compound(palette), varints(&data))
}

fn assert_same_scene(streamed: &litematic_core::Scene, buffered: &litematic_core::Scene) {
    assert_eq!(streamed.version, buffered.version);
    assert_eq!(streamed.data_version, buffered.data_version);
    // Palette ids follow each reader's discovery order; compare block states.
    let names = |scene: &litematic_core::Scene| {
        let mut v: Vec<_> = scene.palette.iter().map(|s| s.name.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(names(streamed), names(buffered));
    assert_eq!(streamed.regions.len(), buffered.regions.len());
    for (a, b) in streamed.regions.iter().zip(&buffered.regions) {
        assert_eq!(
            (a.min, a.size, a.raw_size, a.scale, a.raw_blocks),
            (b.min, b.size, b.raw_size, b.scale, b.raw_blocks)
        );
        assert_eq!(a.blocks.len(), b.blocks.len());
        let differs = (0..a.blocks.len()).find(|&i| {
            streamed.palette[a.blocks.get(i) as usize] != buffered.palette[b.blocks.get(i) as usize]
        });
        assert_eq!(differs, None, "first differing cell");
    }
    assert_eq!(streamed.stats(), buffered.stats());
    assert!(streamed.stats().blocks > 0);
}

/// Insert `pad` bytes (zeros) so the inflated document exceeds the 32 MiB
/// in-memory limit and takes the streaming reader.
fn padded(map: &mut std::collections::HashMap<String, Value>) {
    map.insert(
        "Padding".into(),
        Value::ByteArray(ByteArray::new(vec![0; 33 << 20])),
    );
}

#[test]
fn streamed_v2_matches_buffered_parse() {
    let (palette, data) = varied_blocks();
    let doc = || {
        nbt!({
            "Version": 2,
            "DataVersion": 3955,
            "Width": 40i16, "Height": 30i16, "Length": 50i16,
            "Offset": IntArray::new(vec![-7, 64, 12]),
            "PaletteMax": 301,
            "Palette": palette.clone(),
            "BlockData": data.clone(),
        })
    };
    let buffered = parse(&emit(&doc(), "Schematic"), &RUN).unwrap();
    let mut big = doc();
    let Value::Compound(map) = &mut big else {
        unreachable!()
    };
    padded(map);
    let bytes = emit(&big, "Schematic");
    assert!(bytes.len() <= litematic_core::MAX_COMPRESSED_BYTES);
    assert_same_scene(&parse(&bytes, &RUN).unwrap(), &buffered);
    let Quick::Scene(quick) = parse_quick(&bytes, &RUN).unwrap() else {
        panic!("a Sponge schematic has no saved preview");
    };
    assert_same_scene(&quick, &buffered);
}

#[test]
fn streamed_v3_matches_buffered_parse() {
    let (palette, data) = varied_blocks();
    let doc = || {
        nbt!({
            "Schematic": {
                "Version": 3,
                "DataVersion": 4189,
                "Width": 40i16, "Height": 30i16, "Length": 50i16,
                "Offset": IntArray::new(vec![3, -60, 0]),
                "Blocks": {
                    "Palette": palette.clone(),
                    "Data": data.clone(),
                },
            }
        })
    };
    let buffered = parse(&emit(&doc(), ""), &RUN).unwrap();
    let mut big = doc();
    let Value::Compound(root) = &mut big else {
        unreachable!()
    };
    let Some(Value::Compound(schematic)) = root.get_mut("Schematic") else {
        unreachable!()
    };
    padded(schematic);
    let bytes = emit(&big, "");
    assert_same_scene(&parse(&bytes, &RUN).unwrap(), &buffered);
}
