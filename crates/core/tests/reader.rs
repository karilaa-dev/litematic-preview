use fastnbt::{nbt, IntArray, LongArray, Value};
use flate2::{write::GzEncoder, Compression};
use litematic_core::{embedded, parse, MAX_COMPRESSED_BYTES};
use std::{collections::HashMap, io::Write, sync::atomic::AtomicBool};

fn gzip(raw: &[u8]) -> Vec<u8> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(raw).unwrap();
    gz.finish().unwrap()
}

fn region(x: i32, width: i32, indices: Vec<i64>) -> Value {
    nbt!({
        "Position": {"x": x, "y": -2, "z": 4},
        "Size": {"x": width, "y": 1, "z": 1},
        "BlockStatePalette": [{"Name":"minecraft:air"},{"Name":"minecraft:stone"},{"Name":"mod:sapphire","Properties":{"facing":"west"}},{"Name":"minecraft:void_air"}],
        "BlockStates": LongArray::new(indices)
    })
}

fn file(regions: Value) -> Value {
    nbt!({"Version": 6, "MinecraftDataVersion": 3700, "Regions":regions})
}

fn fields(v: &mut Value) -> &mut HashMap<String, Value> {
    match v {
        Value::Compound(map) => map,
        _ => panic!("expected compound"),
    }
}

fn emit(v: &Value) -> Vec<u8> {
    gzip(&fastnbt::to_bytes(v).unwrap())
}

static RUN: AtomicBool = AtomicBool::new(false);

#[test]
fn negative_region_starts_at_min_and_overlap_order_is_stable() {
    // 00 10 01 read LSB first gives stone, sapphire, air at 8, 9, 10.
    let raw = file(nbt!({"Back":region(10, -3, vec![9]), "Front":region(7,1,vec![2])}));
    let scene = parse(&emit(&raw), &RUN).unwrap();
    assert_eq!(scene.bounds(), Some(([7, -2, 4], [10, -2, 4])));
    assert_eq!(
        scene.palette[scene.block_at([8, -2, 4]) as usize].name,
        "minecraft:stone"
    );
    let sapphire = &scene.palette[scene.block_at([9, -2, 4]) as usize];
    assert_eq!(sapphire.properties["facing"], "west");
    assert_eq!(sapphire.name, "mod:sapphire");
    assert_eq!(scene.block_at([7, -2, 4]), scene.block_at([9, -2, 4]));
    assert_eq!(scene.block_at([10, -2, 4]), 0);
    assert_eq!(scene.block_at([9, -3, 4]), 0);
    assert!(scene.preview.is_none());
    let overlap = file(nbt!({"A":region(10,-3,vec![9]), "Z":region(9,1,vec![3])}));
    assert_eq!(
        parse(&emit(&overlap), &RUN).unwrap().block_at([9, -2, 4]),
        0
    );
}

#[test]
fn cross_word_entry_reads_low_and_high_bits_and_z_before_y() {
    // With 5 palette entries each index is three bits. Entry 21 (0b011)
    // straddles the sign bit of word 0 and bit 0 of word 1. Entry 22 is 4.
    let mut r = region(0, 4, vec![i64::MIN, 17]);
    let f = fields(&mut r);
    f.insert("Size".into(), nbt!({"x":4, "y":3, "z":2}));
    f.insert(
        "BlockStatePalette".into(),
        nbt!([{"Name":"air"},{"Name":"one"},{"Name":"two"},{"Name":"three"},{"Name":"four"}]),
    );
    let s = parse(&emit(&file(nbt!({"R":r}))), &RUN).unwrap();
    assert_eq!(
        s.palette[s.block_at([1, 0, 5]) as usize].name,
        "minecraft:three"
    );
    assert_eq!(
        s.palette[s.block_at([2, 0, 5]) as usize].name,
        "minecraft:four"
    );
    assert_eq!(s.block_at([1, -1, 5]), 0);
}

#[test]
fn optional_argb_square_or_generated_fallback() {
    let mut doc = file(nbt!({"r":region(0,1,vec![1])}));
    let root = fields(&mut doc);
    root.insert(
        "Metadata".into(),
        nbt!({"PreviewImageData":IntArray::new(vec![0xffff0000u32 as i32, 0xff00ff00u32 as i32, 0xff0000ffu32 as i32, 0x0056789a])}),
    );
    let bytes = emit(&doc);
    let p = embedded(&bytes, &RUN).unwrap().unwrap();
    assert_eq!((p.width, p.height), (2, 2));
    assert_eq!(
        p.rgba,
        [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0x56, 0x78, 0x9a, 0]
    );
    assert_eq!(parse(&bytes, &RUN).unwrap().preview.unwrap().rgba, p.rgba);
    for invalid in [
        nbt!({"PreviewImageData":"old"}),
        nbt!({"PreviewImageData":IntArray::new(vec![1,2,3])}),
    ] {
        fields(&mut doc).insert("Metadata".into(), invalid);
        let s = parse(&emit(&doc), &RUN).unwrap();
        assert!(s.preview.is_none());
        assert_eq!(s.regions[0].blocks.get(0), 1);
    }
}

#[test]
fn rejects_malformed_dimensions_storage_indices_and_versions() {
    for region in [
        region(0, 0, vec![]),
        region(i32::MAX, 2, vec![0]),
        region(0, i32::MIN, vec![0]),
        region(0, 1, vec![]),
        region(0, 1, vec![0, 0]),
        region(0, 20_000_000, vec![0]),
    ] {
        assert!(parse(&emit(&file(nbt!({"r":region}))), &RUN).is_err());
    }
    let mut r = region(0, 1, vec![3]);
    fields(&mut r).insert("BlockStatePalette".into(), nbt!([{"Name":"stone"}]));
    assert!(parse(&emit(&file(nbt!({"r":r}))), &RUN).is_err());
    let mut raw = file(nbt!({}));
    fields(&mut raw).insert("Version".into(), nbt!(99));
    assert!(parse(&emit(&raw), &RUN).is_err());
    fields(&mut raw).insert("Version".into(), nbt!(5));
    fields(&mut raw).insert("MinecraftDataVersion".into(), nbt!(100));
    assert!(parse(&emit(&raw), &RUN).is_err());
}

#[test]
fn rejects_bad_gzip_lengths_depth_and_cancellation() {
    let good = emit(&file(nbt!({})));
    assert!(parse(&good[..good.len() - 1], &RUN).is_err());
    let mut trailing = good.clone();
    trailing.push(0);
    assert!(parse(&trailing, &RUN).is_err());
    assert!(parse(&vec![0; MAX_COMPRESSED_BYTES + 1], &RUN).is_err());
    assert!(parse(&gzip(&[10, 0, 0, 12, 0, 0, 127, 255, 255, 255, 0]), &RUN).is_err());
    let mut deep = [10, 0, 0].repeat(100);
    deep.extend([0u8; 100]);
    assert!(parse(&gzip(&deep), &RUN).is_err());
    assert!(parse(&good, &AtomicBool::new(true)).is_err());
}

#[test]
fn far_apart_regions_with_a_nonair_first_palette_entry() {
    let mut west = region(-24_000_000, 1, vec![0]);
    fields(&mut west).insert(
        "BlockStatePalette".into(),
        nbt!([{"Name":"minecraft:stone"}]),
    );
    let scene = parse(
        &emit(&file(
            nbt!({"West":west, "East":region(24_000_000,1,vec![2])}),
        )),
        &RUN,
    )
    .unwrap();
    assert_eq!(
        scene.palette[scene.block_at([-24_000_000, -2, 4]) as usize].name,
        "minecraft:stone"
    );
    assert_eq!(scene.block_at([0, -2, 4]), 0);
    assert!(scene.size_bytes() < 65536);
}

#[test]
fn repeated_gzip_members_and_structurally_oversized_input_are_rejected() {
    let good = emit(&file(nbt!({})));
    let mut concat = good.clone();
    concat.extend(good);
    assert!(parse(&concat, &RUN).is_err());

    // Admission must reject a declared palette length before asking Serde
    // to reserve storage or consuming the missing element payloads.
    let mut palette = vec![10, 0, 0, 10, 0, 7];
    palette.extend_from_slice(b"Regions");
    palette.extend_from_slice(&[10, 0, 1, b'R', 9, 0, 17]);
    palette.extend_from_slice(b"BlockStatePalette");
    palette.extend_from_slice(&[10, 0, 1, 0, 1]);
    let err = parse(&gzip(&palette), &RUN).unwrap_err();
    assert!(err.to_string().contains("palette"), "{err}");
}

#[test]
fn signed_y_and_z_keep_the_litematica_storage_axes() {
    let mut back = region(10, -3, vec![0]);
    fields(&mut back).insert("Position".into(), nbt!({"x":10,"y":3,"z":-8}));
    fields(&mut back).insert("Size".into(), nbt!({"x":-3,"y":-2,"z":-2}));
    // stone at (local x=1, y=0, z=0); sapphire at (x=0, y=1, z=1).
    fields(&mut back).insert(
        "BlockStates".into(),
        nbt!(LongArray::new(vec![4 | (2 << 18)])),
    );
    let doc = file(nbt!({"Back":back,"Side":region(-3,1,vec![1])}));
    let scene = parse(&emit(&doc), &RUN).unwrap();
    assert_eq!(scene.bounds(), Some(([-3, -2, -9], [10, 3, 4])));
    assert_eq!(
        scene.palette[scene.block_at([9, 2, -9]) as usize].name,
        "minecraft:stone"
    );
    assert_eq!(
        scene.palette[scene.block_at([8, 3, -8]) as usize].name,
        "mod:sapphire"
    );
    assert_eq!(scene.block_at([10, 3, -8]), 0);
}

#[test]
fn highly_compressible_input_cannot_expand_past_budget() {
    use litematic_core::MAX_EXPANDED_BYTES;
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    let chunk = [0; 64 * 1024];
    for _ in 0..(MAX_EXPANDED_BYTES / chunk.len()) {
        gz.write_all(&chunk).unwrap();
    }
    gz.write_all(&[1]).unwrap();
    let payload = gz.finish().unwrap();
    let err = parse(&payload, &RUN).unwrap_err().to_string();
    assert!(err.contains("expanded schematic"), "{err}");
}

#[test]
fn quick_returns_saved_image_before_voxel_decode_and_checks_versions() {
    use litematic_core::{parse_quick, Quick};
    // The container and pixels are valid. The claimed two-bit block grid
    // is truncated, so a full scene decode would fail.
    let mut doc = file(nbt!({"R":region(0, 40, vec![1])}));
    fields(&mut doc).insert(
        "Metadata".into(),
        nbt!({"PreviewImageData":IntArray::new(vec![0x70345678])}),
    );
    let bytes = emit(&doc);
    let Quick::Preview(p) = parse_quick(&bytes, &RUN).unwrap() else {
        panic!("expected saved preview")
    };
    assert_eq!(p.rgba, [0x34, 0x56, 0x78, 0x70]);
    assert!(parse(&bytes, &RUN).is_err());
    fields(&mut doc).insert("Version".into(), nbt!(99));
    assert!(parse_quick(&emit(&doc), &RUN).is_err());
}

#[test]
fn quick_decodes_scene_when_preview_missing_or_invalid() {
    use litematic_core::{parse_quick, Quick};
    let mut doc = file(nbt!({"R":region(-1,-3,vec![9])}));
    for metadata in [
        nbt!({}),
        nbt!({"PreviewImageData":IntArray::new(vec![1,2])}),
    ] {
        fields(&mut doc).insert("Metadata".into(), metadata);
        let Quick::Scene(scene) = parse_quick(&emit(&doc), &RUN).unwrap() else {
            panic!("expected generated fallback")
        };
        assert_eq!(
            scene.palette[scene.block_at([-2, -2, 4]) as usize].name,
            "mod:sapphire"
        );
        assert!(scene.preview.is_none());
    }
}

#[test]
fn stats_count_non_air_blocks_with_region_overrides() {
    use litematic_core::{BlockState, Blocks, Region, Scene, SceneStats};
    use std::collections::BTreeMap;
    let state = |name: &str| BlockState {
        name: name.into(),
        properties: BTreeMap::new(),
    };
    let scene = Scene {
        version: 7,
        data_version: 3955,
        palette: vec![state("minecraft:air"), state("minecraft:stone")],
        preview: None,
        regions: vec![
            // 2x2x2 solid (8 blocks) at [0..2, 0..2, 0..2]
            Region {
                name: "A".into(),
                min: [0, 0, 0],
                size: [2, 2, 2],
                blocks: Blocks::U8(vec![1; 8]),
            },
            // Later region overlaps [1, 0, 0] with air and adds [2, 0, 0] as stone.
            Region {
                name: "B".into(),
                min: [1, 0, 0],
                size: [2, 1, 1],
                blocks: Blocks::U8(vec![0, 1]),
            },
        ],
    };
    // 8 - 1 (overridden with air) + 1 (new stone) = 8 blocks; bounding size 3x2x2.
    assert_eq!(
        scene.stats(),
        SceneStats {
            blocks: 8,
            size: [3, 2, 2],
        }
    );
}
