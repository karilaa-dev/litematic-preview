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
    // Valid NBT stream exceeding FAST_INFLATE_BYTES (32 MiB) that then declares
    // a TAG_Byte_Array exceeding MAX_EXPANDED_BYTES must be rejected cleanly.
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    // Root compound "", first field: TAG_Byte_Array "Pad" of 33 MiB zeros,
    // second field: TAG_Byte_Array "Bomb" declaring MAX_EXPANDED_BYTES bytes.
    let pad_len: usize = 33 * 1024 * 1024;
    gz.write_all(&[10, 0, 0, 7, 0, 3]).unwrap();
    gz.write_all(b"Pad").unwrap();
    gz.write_all(&(pad_len as i32).to_be_bytes()).unwrap();
    let chunk = [0u8; 64 * 1024];
    for _ in 0..(pad_len / chunk.len()) {
        gz.write_all(&chunk).unwrap();
    }
    gz.write_all(&[7, 0, 4]).unwrap();
    gz.write_all(b"Bomb").unwrap();
    gz.write_all(&(MAX_EXPANDED_BYTES as i32).to_be_bytes())
        .unwrap();
    let payload = gz.finish().unwrap();
    let err = parse(&payload, &RUN).unwrap_err().to_string();
    assert!(err.contains("expanded schematic"), "{err}");
}

#[test]
fn large_litematic_downsamples_on_the_fly_and_preserves_stats() {
    // 256 x 256 x 260 = 17,039,360 cells (> MAX_CELLS = 16,777,216) at 2 bits/block
    // (~4.26 MiB expanded -> fast path + on-the-fly downsampling).
    let (sx, sy, sz) = (256usize, 256usize, 260usize);
    let volume = sx * sy * sz;
    let mut words = vec![0i64; (volume * 2).div_ceil(64)];
    // Place stone (local index 1) at (0,0,0), (1,1,1), and (255,255,259).
    let set = |words: &mut [i64], x: usize, y: usize, z: usize, val: u64| {
        let idx = (y * sz + z) * sx + x;
        let bit = idx * 2;
        words[bit / 64] |= (val << (bit % 64)) as i64;
    };
    set(&mut words, 0, 0, 0, 1);
    set(&mut words, 1, 1, 1, 2); // higher (x+y+z) inside same 2x2x2 cell wins!
    set(&mut words, sx - 1, sy - 1, sz - 1, 1);

    let r = nbt!({
        "Position": {"x": 10, "y": -5, "z": 20},
        "Size": {"x": sx as i32, "y": sy as i32, "z": sz as i32},
        "BlockStatePalette": [
            {"Name": "minecraft:air"},
            {"Name": "minecraft:stone"},
            {"Name": "minecraft:gold_block"}
        ],
        "BlockStates": LongArray::new(words)
    });
    let scene = parse(&emit(&file(nbt!({"Big": r}))), &RUN).unwrap();
    assert_eq!(scene.regions.len(), 1);
    let reg = &scene.regions[0];
    assert_eq!(reg.scale, 2);
    assert_eq!(reg.raw_size, [256, 256, 260]);
    assert_eq!(reg.size, [128, 128, 130]);
    assert_eq!(reg.raw_blocks, Some(3));
    assert_eq!(scene.stats().blocks, 3);
    assert_eq!(scene.stats().size, [256, 256, 260]);
    assert_eq!(
        scene.palette[scene.block_at([10, -5, 20]) as usize].name,
        "minecraft:gold_block"
    );
    assert_eq!(
        scene.palette[scene.block_at([10 + 255, -5 + 255, 20 + 259]) as usize].name,
        "minecraft:stone"
    );
}

#[test]
fn oversized_expanded_litematic_streams_without_buffering_full_nbt() {
    // 512 x 256 x 256 = 33,554,432 cells at 9 bits/block (~37.75 MiB expanded > 32 MiB)
    // exercises the 2-pass streaming reader.
    let (sx, sy, sz) = (512usize, 256usize, 256usize);
    let volume = sx * sy * sz;
    let width = 9usize;
    let word_count = (volume * width).div_ceil(64);
    let mut palette_entries = Vec::with_capacity(260);
    palette_entries.push(nbt!({"Name": "minecraft:air"}));
    for i in 1..260 {
        palette_entries.push(nbt!({"Name": format!("mod:block_{i}")}));
    }
    // Build raw NBT bytes directly (faster than fastnbt::to_bytes for 38 MiB).
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    let write_str = |w: &mut GzEncoder<Vec<u8>>, s: &str| {
        w.write_all(&(s.len() as u16).to_be_bytes()).unwrap();
        w.write_all(s.as_bytes()).unwrap();
    };
    gz.write_all(&[10, 0, 0]).unwrap();
    gz.write_all(&[3]).unwrap();
    write_str(&mut gz, "Version");
    gz.write_all(&7i32.to_be_bytes()).unwrap();
    gz.write_all(&[3]).unwrap();
    write_str(&mut gz, "MinecraftDataVersion");
    gz.write_all(&3955i32.to_be_bytes()).unwrap();
    gz.write_all(&[10]).unwrap();
    write_str(&mut gz, "Regions");
    // Java writes supplementary characters as CESU-8 surrogate pairs.
    gz.write_all(&[10]).unwrap();
    let region_name = cesu8::to_java_cesu8("Huge \u{1F3F0}");
    assert_ne!(region_name.as_ref(), "Huge \u{1F3F0}".as_bytes());
    gz.write_all(&(region_name.len() as u16).to_be_bytes())
        .unwrap();
    gz.write_all(&region_name).unwrap();
    // Put BlockStates FIRST (matching real Litematica files!)
    gz.write_all(&[12]).unwrap();
    write_str(&mut gz, "BlockStates");
    gz.write_all(&(word_count as i32).to_be_bytes()).unwrap();
    // Word 0 has palette index 1 at voxel 0 and structure_void (2) at voxel 1;
    // the rest are air (0).
    gz.write_all(&(1i64 | 2 << 9).to_be_bytes()).unwrap();
    let zero_chunk = [0u8; 64 * 1024];
    let mut remaining_bytes = (word_count - 1) * 8;
    while remaining_bytes > 0 {
        let n = remaining_bytes.min(zero_chunk.len());
        gz.write_all(&zero_chunk[..n]).unwrap();
        remaining_bytes -= n;
    }
    // Position & Size
    for (name, vals) in [
        ("Position", [0i32, 0, 0]),
        ("Size", [sx as i32, sy as i32, sz as i32]),
    ] {
        gz.write_all(&[10]).unwrap();
        write_str(&mut gz, name);
        for (axis, v) in [("x", vals[0]), ("y", vals[1]), ("z", vals[2])] {
            gz.write_all(&[3]).unwrap();
            write_str(&mut gz, axis);
            gz.write_all(&v.to_be_bytes()).unwrap();
        }
        gz.write_all(&[0]).unwrap();
    }
    // BlockStatePalette (260 entries -> U16)
    gz.write_all(&[9]).unwrap();
    write_str(&mut gz, "BlockStatePalette");
    gz.write_all(&[10]).unwrap();
    gz.write_all(&(260i32).to_be_bytes()).unwrap();
    for i in 0..260 {
        gz.write_all(&[8]).unwrap();
        write_str(&mut gz, "Name");
        if i == 0 {
            write_str(&mut gz, "minecraft:air");
        } else if i == 2 {
            write_str(&mut gz, "minecraft:structure_void");
        } else {
            write_str(&mut gz, &format!("mod:block_{i}"));
        }
        gz.write_all(&[0]).unwrap();
    }
    // Close Huge, Regions, Root
    gz.write_all(&[0, 0, 0]).unwrap();
    let payload = gz.finish().unwrap();

    let scene = parse(&payload, &RUN).unwrap();
    let reg = &scene.regions[0];
    assert_eq!(reg.name, "Huge \u{1F3F0}");
    assert!(reg.scale >= 2);
    assert_eq!(reg.raw_size, [512, 256, 256]);
    assert_eq!(scene.stats().blocks, 1);
    assert_eq!(scene.stats().size, [512, 256, 256]);
    assert_eq!(
        scene.palette[scene.block_at([0, 0, 0]) as usize].name,
        "mod:block_1"
    );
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
                raw_size: [2, 2, 2],
                scale: 1,
                raw_blocks: None,
                blocks: Blocks::U8(vec![1; 8]),
            },
            // Later region overlaps [1, 0, 0] with air and adds [2, 0, 0] as stone.
            Region {
                name: "B".into(),
                min: [1, 0, 0],
                size: [2, 1, 1],
                raw_size: [2, 1, 1],
                scale: 1,
                raw_blocks: None,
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

#[test]
fn streamed_palette_entry_with_oversized_properties_is_rejected() {
    // One palette entry carrying ~9 MiB of property strings, in a file large
    // enough (>32 MiB expanded) to take the streaming reader.
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    let write_str = |w: &mut GzEncoder<Vec<u8>>, s: &[u8]| {
        w.write_all(&(s.len() as u16).to_be_bytes()).unwrap();
        w.write_all(s).unwrap();
    };
    gz.write_all(&[10, 0, 0, 3]).unwrap();
    write_str(&mut gz, b"Version");
    gz.write_all(&7i32.to_be_bytes()).unwrap();
    gz.write_all(&[10]).unwrap();
    write_str(&mut gz, b"Regions");
    gz.write_all(&[10]).unwrap();
    write_str(&mut gz, b"Big");
    gz.write_all(&[9]).unwrap();
    write_str(&mut gz, b"BlockStatePalette");
    gz.write_all(&[10]).unwrap();
    gz.write_all(&1i32.to_be_bytes()).unwrap();
    gz.write_all(&[8]).unwrap();
    write_str(&mut gz, b"Name");
    write_str(&mut gz, b"minecraft:stone");
    gz.write_all(&[10]).unwrap();
    write_str(&mut gz, b"Properties");
    let value = vec![b'v'; 60_000];
    for i in 0..160 {
        gz.write_all(&[8]).unwrap();
        write_str(&mut gz, format!("p{i}").as_bytes());
        write_str(&mut gz, &value);
    }
    gz.write_all(&[0, 0]).unwrap();
    gz.write_all(&[12]).unwrap();
    write_str(&mut gz, b"BlockStates");
    let words = 3 * 1024 * 1024;
    gz.write_all(&(words as i32).to_be_bytes()).unwrap();
    let zeros = [0u8; 64 * 1024];
    for _ in 0..(words * 8 / zeros.len()) {
        gz.write_all(&zeros).unwrap();
    }
    gz.write_all(&[0, 0, 0]).unwrap();
    let payload = gz.finish().unwrap();
    let err = parse(&payload, &RUN).unwrap_err().to_string();
    assert!(err.contains("palette data exceeds 8 MiB"), "{err}");
}

fn coarse_stone_scene(raw: u32, later: litematic_core::Region) -> litematic_core::Scene {
    use litematic_core::{BlockState, Blocks, Region, Scene};
    let state = |name: &str| BlockState {
        name: name.into(),
        properties: Default::default(),
    };
    let size = raw.div_ceil(2);
    Scene {
        version: 7,
        data_version: 3955,
        palette: vec![state("minecraft:air"), state("minecraft:stone")],
        preview: None,
        regions: vec![
            Region {
                name: "A".into(),
                min: [0; 3],
                size: [size; 3],
                raw_size: [raw; 3],
                scale: 2,
                raw_blocks: Some(u64::from(raw).pow(3)),
                blocks: Blocks::U8(vec![1; (size * size * size) as usize]),
            },
            later,
        ],
    }
}

fn air_region(min: [i32; 3], raw: u32) -> litematic_core::Region {
    litematic_core::Region {
        name: "B".into(),
        min,
        size: [raw; 3],
        raw_size: [raw; 3],
        scale: 1,
        raw_blocks: None,
        blocks: litematic_core::Blocks::U8(vec![0; (raw * raw * raw) as usize]),
    }
}

#[test]
fn stats_clip_downsampled_cells_to_the_region_and_count_partial_overrides() {
    // 3 voxels at scale 2 leave a one-voxel trailing cell that air fully replaces.
    for raw in [1, 3] {
        let scene = coarse_stone_scene(raw, air_region([0; 3], raw));
        assert_eq!(scene.stats().blocks, 0, "raw size {raw}");
    }
    // Air over one voxel of a 2x2x2 cell, its minimum corner, leaves seven.
    let scene = coarse_stone_scene(2, air_region([0; 3], 1));
    assert_eq!(scene.stats().blocks, 7);
    let scene = coarse_stone_scene(4, air_region([1; 3], 1));
    assert_eq!(scene.stats().blocks, 63);
}

#[test]
fn stats_stop_when_cancelled() {
    let scene = coarse_stone_scene(4, air_region([1; 3], 1));
    let cancel = AtomicBool::new(true);
    assert!(scene.stats_cancellable(&cancel).is_err());
}

#[test]
fn structure_void_reads_as_air() {
    let mut r = region(0, 2, vec![1 | (3 << 2)]);
    fields(&mut r).insert(
        "BlockStatePalette".into(),
        nbt!([{"Name":"minecraft:air"},{"Name":"minecraft:stone"},{"Name":"minecraft:barrier"},{"Name":"minecraft:structure_void"}]),
    );
    let scene = parse(&emit(&file(nbt!({"R": r}))), &RUN).unwrap();
    assert_eq!(scene.block_at([0, -2, 4]), 1);
    assert_eq!(scene.block_at([1, -2, 4]), 0);
    assert_eq!(scene.stats().blocks, 1);
    assert!(scene
        .palette
        .iter()
        .all(|s| s.name != "minecraft:structure_void"));
}

#[test]
fn clipped_scene_keeps_only_cells_inside_the_box() {
    use litematic_core::{Blocks, Region, Scene};
    let cancel = AtomicBool::new(false);
    let region = |min: [i32; 3], scale: u32, cells: Vec<u16>| Region {
        name: String::new(),
        min,
        size: [2, 2, 2],
        raw_size: [2 * scale; 3],
        scale,
        raw_blocks: None,
        blocks: Blocks::U16(cells),
    };
    let scene = Scene {
        version: 6,
        data_version: 3700,
        palette: Vec::new(),
        regions: vec![
            region([0, 0, 0], 1, (1..=8).collect()),
            region([-4, -4, -4], 2, vec![9; 8]),
        ],
        preview: None,
    };
    let cut = scene.clipped([0, -4, 0], [1, 0, 0], &cancel).unwrap();
    assert_eq!(cut.regions[0].min, [0, 0, 0]);
    // X then Z then Y: only y = 0, z = 0 survives, both x.
    assert_eq!(
        cut.regions[0].blocks,
        Blocks::U16(vec![1, 2, 0, 0, 0, 0, 0, 0])
    );
    // Coarse cells start at -4 and -2 on each axis; none starts inside x = 0..=1.
    assert_eq!(cut.regions[1].blocks, Blocks::U16(vec![0; 8]));
    let cut = scene.clipped([-2, -4, -4], [5, -3, 5], &cancel).unwrap();
    assert_eq!(
        cut.regions[1].blocks,
        Blocks::U16(vec![0, 9, 0, 9, 0, 0, 0, 0])
    );
    assert_eq!(cut.regions[0].blocks, Blocks::U16(vec![0; 8]));
    // A coarse cell that only partly meets the box still shows.
    let cut = scene.clipped([-3, -4, -4], [-3, -3, -3], &cancel).unwrap();
    assert_eq!(
        cut.regions[1].blocks,
        Blocks::U16(vec![9, 0, 0, 0, 0, 0, 0, 0])
    );
}
