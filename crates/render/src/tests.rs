use super::*;
use litematic_core::{BlockState, Blocks, Region};
use std::collections::BTreeMap;
#[cfg(feature = "prepare-assets")]
use std::{
    fs::{self, File},
    io::Write,
};
#[cfg(feature = "prepare-assets")]
use zip::{write::SimpleFileOptions, ZipWriter};

fn state(name: &str) -> BlockState {
    BlockState {
        name: name.into(),
        properties: BTreeMap::new(),
    }
}
fn line(names: &[&str]) -> Scene {
    let mut palette = vec![state("minecraft:air")];
    palette.extend(names.iter().map(|n| state(n)));
    Scene {
        version: 6,
        data_version: 3700,
        palette,
        preview: None,
        regions: vec![Region {
            name: "line".into(),
            min: [0; 3],
            size: [names.len() as u32, 1, 1],
            raw_size: [names.len() as u32, 1, 1],
            scale: 1,
            raw_blocks: None,
            blocks: Blocks::U8((1..=names.len() as u8).collect()),
        }],
    }
}
fn cpu(assets: Assets) -> Renderer {
    Renderer {
        assets,
        gpu: None,
        pool: OnceLock::new(),
        adapter: "test CPU".into(),
        gpu_failed: AtomicBool::new(false),
    }
}
#[test]
fn cull_only_completely_opaque_neighbours() {
    let r = cpu(Assets::fallback());
    let count = |neighbour| {
        r.mesh(
            &line(&["minecraft:stone", neighbour]),
            Quality::Fast,
            &AtomicBool::new(false),
        )
        .unwrap()
        .vertices
        .len()
            / 4
    };
    assert_eq!(count("minecraft:stone"), 5);
    assert_eq!(count("minecraft:glass"), 6);
    assert_eq!(count("minecraft:oak_slab"), 6);
    assert_eq!(count("minecraft:oak_fence"), 6);
}

#[test]
fn projection_stays_stable_with_large_world_offsets_and_quality() {
    let r = cpu(Assets::fallback());
    let mut scene = line(&["minecraft:blue_wool", "minecraft:glass"]);
    let cancel = AtomicBool::new(false);
    let fast = r.mesh(&scene, Quality::Fast, &cancel).unwrap();
    scene.regions[0].min = [30_000_000, -30_000_000, 29_999_999];
    let detail = r.mesh(&scene, Quality::Detailed, &cancel).unwrap();
    assert_eq!(
        fast.vertices.iter().map(|v| v.p).collect::<Vec<_>>(),
        detail.vertices.iter().map(|v| v.p).collect::<Vec<_>>()
    );
    let near = r.render(&fast, 128, Quality::Fast, &cancel).unwrap();
    let far = r.render(&detail, 128, Quality::Detailed, &cancel).unwrap();
    assert_eq!(near.width, far.width);
    assert!(near
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[2] > 100 && p[0] < 80 && p[3] == 255));
    assert!(near
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[3] > 0 && p[3] < 255 && p[2] > p[0]));
    assert_ne!(near.rgba, far.rgba);
    assert!(r
        .mesh(&scene, Quality::Fast, &AtomicBool::new(true))
        .is_err());
}

#[test]
fn tapered_build_fills_and_centers_both_render_profiles() {
    let mut scene = line(&["minecraft:stone"]);
    // A broad foundation and a corner spire leave most upper corners empty.
    let base = &mut scene.regions[0];
    base.size = [19, 1, 19];
    base.raw_size = [19, 1, 19];
    base.blocks = Blocks::U8(vec![1; 19 * 19]);
    scene.regions.push(Region {
        name: "spire".into(),
        min: [18, 1, 18],
        size: [1, 31, 1],
        raw_size: [1, 31, 1],
        scale: 1,
        raw_blocks: None,
        blocks: Blocks::U8(vec![1; 31]),
    });
    let renderer = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    for quality in [Quality::Fast, Quality::Detailed] {
        let mesh = renderer.mesh(&scene, quality, &cancel).unwrap();
        for side in [64, 256] {
            let image = renderer.render(&mesh, side, quality, &cancel).unwrap();
            let (mut left, mut top, mut right, mut bottom) = (side, side, 0, 0);
            for (i, pixel) in image.rgba.as_chunks::<4>().0.iter().enumerate() {
                if pixel[3] != 0 {
                    let (x, y) = (i as u32 % side, i as u32 / side);
                    left = left.min(x);
                    right = right.max(x + 1);
                    top = top.min(y);
                    bottom = bottom.max(y + 1);
                }
            }
            assert!(left > 0 && top > 0 && right < side && bottom < side);
            assert!(left.abs_diff(side - right) <= 2 && top.abs_diff(side - bottom) <= 2);
            assert!((right - left).max(bottom - top) >= side * 95 / 100);
        }
    }
}

#[test]
fn far_regions_and_a_later_air_override_do_not_fill_the_world_between_them() {
    let mut s = line(&["minecraft:stone"]);
    s.regions.push(Region {
        name: "far".into(),
        min: [29_999_999; 3],
        size: [1; 3],
        raw_size: [1; 3],
        scale: 1,
        raw_blocks: None,
        blocks: Blocks::U8(vec![1]),
    });
    s.regions.push(Region {
        name: "replace".into(),
        min: [0; 3],
        size: [1; 3],
        raw_size: [1; 3],
        scale: 1,
        raw_blocks: None,
        blocks: Blocks::U8(vec![0]),
    });
    let r = cpu(Assets::fallback());
    let m = r.mesh(&s, Quality::Fast, &AtomicBool::new(false)).unwrap();
    assert_eq!(m.vertices.len(), 12);
    assert!(
        m.vertices.iter().any(|v| v.p[0] > 0.6),
        "overwritten distant cube must not affect framing"
    );
}

#[cfg(feature = "prepare-assets")]
#[test]
fn prepared_multipart_rotated_parent_with_translucent_texture() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("resources.zip");
    let destination = dir.path().join("assets.pack");
    let mut z = ZipWriter::new(File::create(&source).unwrap());
    for (path, json) in [
        (
            "blockstates/demo.json",
            r#"{"multipart":[{"when":{"OR":[{"active":"true"},{"charge":"1|2"}]},"apply":{"model":"demo:special/child","y":90}},{"when":{"active":"false"},"apply":{"model":"demo:block/missing"}}]}"#,
        ),
        (
            "models/special/child.json",
            r#"{"parent":"demo:parent/base","textures":{"all":{"sprite":"demo:paint/blue","force_translucent":true}}}"#,
        ),
        (
            "models/parent/base.json",
            r##"{"textures":{"layer":"#all"},"elements":[{"from":[0,0,0],"to":[16,8,16],"faces":{"north":{"texture":"#layer","cullface":"north"}}}]}"##,
        ),
    ] {
        z.start_file(format!("assets/demo/{path}"), SimpleFileOptions::default())
            .unwrap();
        z.write_all(json.as_bytes()).unwrap();
    }
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 16, 16);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let pixels = [30u8, 160, 230, 127].repeat(16 * 16);
        writer.write_image_data(&pixels).unwrap();
    }
    z.start_file(
        "assets/demo/textures/paint/blue.png",
        SimpleFileOptions::default(),
    )
    .unwrap();
    z.write_all(&png_bytes).unwrap();
    z.finish().unwrap();
    prepare_assets(&source, &destination).unwrap();
    let assets = Assets::read(&destination).unwrap();
    assert_eq!(assets.revision, asset_revision(&destination).unwrap());
    let mut scene = line(&["demo:demo"]);
    scene.palette[1]
        .properties
        .insert("active".into(), "true".into());
    let model = assets.model(&scene.palette[1]);
    assert_eq!(model.faces.len(), 1);
    assert_eq!(model.faces[0].cull, Some([1, 0, 0]));
    assert!(model.faces[0].force_translucent);
    assert!(!model.opaque_cube);
    let r = cpu(assets);
    let cancel = AtomicBool::new(false);
    let mesh = r.mesh(&scene, Quality::Detailed, &cancel).unwrap();
    assert_eq!(mesh.opaque_indices, 0);
    let image = r.render(&mesh, 128, Quality::Detailed, &cancel).unwrap();
    assert!(image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[3] == 127 && p[2] > 145 && p[0] < 32));
    // Adding half a million empty cells must preserve individual stair faces,
    // transparent glass, and this transferred texture in both profiles.
    let mut compact = line(&["demo:demo", "minecraft:oak_stairs", "minecraft:glass"]);
    compact.palette[1].properties = scene.palette[1].properties.clone();
    let mut padded = line(&["demo:demo", "minecraft:oak_stairs", "minecraft:glass"]);
    padded.palette = compact.palette.clone();
    padded.regions[0].size = [100, 50, 100];
    padded.regions[0].raw_size = [100, 50, 100];
    let mut padded_blocks = vec![0u8; 500_000];
    padded_blocks[251_037..251_040].copy_from_slice(&[1, 2, 3]);
    padded.regions[0].blocks = Blocks::U8(padded_blocks);
    for q in [Quality::Fast, Quality::Detailed] {
        let expected = r.mesh(&compact, q, &cancel).unwrap();
        let actual = r.mesh(&padded, q, &cancel).unwrap();
        assert_eq!(actual.indices, expected.indices);
        assert_eq!(actual.opaque_indices, expected.opaque_indices);
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&actual.vertices),
            bytemuck::cast_slice::<_, u8>(&expected.vertices)
        );
    }
    let mut data = fs::read(&destination).unwrap();
    *data.last_mut().unwrap() ^= 1;
    fs::write(&destination, data).unwrap();
    assert!(Assets::read(&destination).is_err());
}

#[cfg(feature = "prepare-assets")]
#[test]
fn blockstate_z_rotation_flips_upward_variants() {
    // Minecraft 26.4 icicles point up through a variant-level "z": 180.
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("resources.zip");
    let destination = dir.path().join("assets.pack");
    let mut z = ZipWriter::new(File::create(&source).unwrap());
    for (path, json) in [
        (
            "blockstates/spike.json",
            r#"{"variants":{"dir=down":{"model":"demo:block/spike"},"dir=up":{"model":"demo:block/spike","z":180}}}"#,
        ),
        (
            "models/block/spike.json",
            r##"{"textures":{"all":"demo:paint/blue"},"elements":[{"from":[6,8,6],"to":[10,16,10],"faces":{"up":{"texture":"#all","cullface":"up"}}}]}"##,
        ),
    ] {
        z.start_file(format!("assets/demo/{path}"), SimpleFileOptions::default())
            .unwrap();
        z.write_all(json.as_bytes()).unwrap();
    }
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 16, 16);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer
            .write_image_data(&[30u8, 160, 230, 255].repeat(16 * 16))
            .unwrap();
    }
    z.start_file(
        "assets/demo/textures/paint/blue.png",
        SimpleFileOptions::default(),
    )
    .unwrap();
    z.write_all(&png_bytes).unwrap();
    z.finish().unwrap();
    prepare_assets(&source, &destination).unwrap();
    let assets = Assets::read(&destination).unwrap();
    let mut spike = state("demo:spike");
    for (dir, normal_y, cull, y_range) in [
        ("down", 1., [0, 1, 0], 0.5..=1.),
        ("up", -1., [0, -1, 0], 0.0..=0.5),
    ] {
        spike.properties.insert("dir".into(), dir.into());
        let model = assets.model(&spike);
        assert_eq!(model.faces.len(), 1, "{dir}");
        let face = &model.faces[0];
        assert!((face.normal.y - normal_y).abs() < 1e-5, "{dir}");
        assert_eq!(face.cull, Some(cull), "{dir}");
        assert!(
            face.points
                .iter()
                .all(|p| y_range.contains(&((p.y * 1e4).round() / 1e4))),
            "{dir}"
        );
    }
}

#[test]
fn fallback_distinguishes_building_materials_without_textures() {
    use crate::model::base_color;
    let brick = base_color("minecraft:bricks");
    let stone = base_color("minecraft:cracked_stone_bricks");
    let moss = base_color("minecraft:mossy_stone_bricks");
    assert!(brick[0] > brick[1] + 30 && stone[0].abs_diff(stone[1]) < 8 && moss[1] > moss[0]);
    let fresh = base_color("minecraft:cut_copper_stairs");
    let weather = base_color("minecraft:weathered_cut_copper");
    let patina = base_color("minecraft:waxed_oxidized_cut_copper_slab");
    assert!(fresh[0] > weather[0] && weather[0] > patina[0] && patina[1] > patina[0] + 40);
    let assets = Assets::fallback();
    let log = assets.model(&state("minecraft:oak_log"));
    let stripped = assets.model(&state("minecraft:stripped_oak_log"));
    assert!(log.faces[0].color[0] < stripped.faces[0].color[0]);
    // Minecraft 26.4 calcite and packed ice families read as their material, not a brick.
    let calcite = base_color("minecraft:polished_calcite_brick_stairs");
    let ice = base_color("minecraft:packed_ice_brick_wall");
    assert!(calcite[0].abs_diff(calcite[2]) < 8 && calcite[0] > 200);
    assert!(ice[2] > ice[0] + 80 && ice[3] == 255);
    assert!(base_color("minecraft:brittle_ice")[3] < 255);
}

#[test]
fn both_triangles_of_a_translucent_quad_cover_each_pixel_once() {
    let assets = Assets::fallback();
    let vertices = [
        [-1., -1., 0.5],
        [-1., 1., 0.5],
        [1., 1., 0.5],
        [1., -1., 0.5],
    ]
    .map(|p| mesh::Vertex {
        p,
        uv: [0.; 2],
        color: [255, 0, 0, 128],
    })
    .to_vec();
    let mesh = Mesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        solid_indices: 0,
        opaque_indices: 0,
        solid_buckets: mesh::empty_buckets(),
        cutout_buckets: mesh::empty_buckets(),
        has_orbit_buckets: false,
        origin: glam::DVec3::ZERO,
    };
    let pixels = raster::draw(&mesh, &assets, 16, &AtomicBool::new(false)).unwrap();
    assert!(pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|p| *p == [128, 0, 0, 128]));
}

#[test]
fn rotated_locked_top_face_uses_world_uvs_and_state_tints_are_specific() {
    use serde_json::json;
    let mut assets = Assets::fallback();
    assets.dynamic_index_mut().models.insert("minecraft:block/wire".into(),json!({
        "elements":[{"from":[0,0,0],"to":[16,2,16],"faces":{"up":{"texture":"minecraft:block/grey","tintindex":0}}}]
    }).to_string());
    assets
        .dynamic_index_mut()
        .tiles
        .insert("minecraft:block/grey".into(), 1);
    let doc =
        json!({"variants":{"":{"model":"minecraft:block/wire","y":90,"uvlock":true}}}).to_string();
    for name in ["minecraft:redstone_wire", "somepack:thing"] {
        assets
            .dynamic_index_mut()
            .states
            .insert(name.into(), doc.clone());
    }
    for power in [0, 15] {
        let mut wire = state("minecraft:redstone_wire");
        wire.properties.insert("power".into(), power.to_string());
        let model = assets.model(&wire);
        let face = &model.faces[0];
        for (p, uv) in face.points.iter().zip(face.uv) {
            assert!((p.x * 16. - uv[0]).abs() < 0.001 && (p.z * 16. - uv[1]).abs() < 0.001);
        }
        assert_eq!(face.color[0], if power == 0 { 77 } else { 255 });
    }
    assert_eq!(
        assets.model(&state("somepack:thing")).faces[0].color,
        [255; 4]
    );
}

#[test]
fn native_offscreen_readback_agrees_with_reference_rasterizer_when_available() {
    let assets = Assets::fallback();
    let Ok(gpu) = pollster::block_on(crate::gpu::Gpu::new(&assets)) else {
        eprintln!("No offscreen graphics adapter; CPU path covered separately");
        return;
    };
    // Non-square triangles and odd row pitch catch a vertical flip or incorrect
    // 256-byte copy alignment. Blue and glass distinguish channel/alpha errors.
    let mut scene = line(&[
        "minecraft:glass",
        "minecraft:blue_wool",
        "minecraft:oak_stairs",
    ]);
    scene.palette[3]
        .properties
        .insert("facing".into(), "east".into());
    let cancel = AtomicBool::new(false);
    let mesh = mesh::build(&scene, &assets, Quality::Fast, &cancel).unwrap();
    let actual = gpu.draw(&mesh, 89).unwrap();
    let expected = raster::draw(&mesh, &assets, 89, &cancel).unwrap();
    let mismatches = actual
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected.as_chunks::<4>().0)
        .filter(|(a, b)| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > 3))
        .count();
    assert!(
        mismatches < 89 * 89 / 100,
        "{} pixels differ on {}",
        mismatches,
        gpu.name
    );
}

#[test]
fn default_asset_revision_matches_the_loaded_atlas() {
    let assets = Assets::default_pack().unwrap();
    assert_eq!(assets.revision, DEFAULT_ASSET_REVISION);
    #[cfg(litematic_embedded_assets)]
    assert!(assets.has_entries());
}

#[test]
fn orbit_exposes_occluded_blocks_and_preserves_rectangular_viewport() {
    let renderer = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    // The front block covers the centre of the thumbnail view. Look from exactly
    // the opposite direction to see the formerly hidden block and its back faces.
    let mut scene = line(&["minecraft:blue_wool", "minecraft:red_wool"]);
    let region = &mut scene.regions[0];
    region.size = [2; 3];
    region.raw_size = [2; 3];
    region.blocks = Blocks::U8(vec![1, 0, 0, 0, 0, 0, 0, 2]);
    let mesh = renderer.orbit_mesh(&scene, &cancel).unwrap();
    assert_eq!(mesh.mesh.indices.len(), 12 * 6);
    let size = [135, 91];
    let render = |camera| {
        renderer
            .render_view(&mesh, camera, size, Quality::Detailed, &cancel)
            .unwrap()
    };
    let home = render(Camera::default());
    assert_eq!([home.width, home.height], size);
    let center = |img: &Image| -> [u8; 4] {
        img.rgba.as_chunks::<4>().0[(img.height / 2 * img.width + img.width / 2) as usize]
    };
    let red = center(&home);
    assert!(red[0] > red[2] && red[3] == 255);
    let mut camera = Camera::default();
    camera.orbit(
        std::f32::consts::PI / 0.008,
        -2. * camera::DEFAULT_PITCH / 0.008,
    );
    let blue = center(&render(camera));
    assert!(blue[2] > blue[0] && blue[3] == 255);
    camera.pan(1., 1.);
    assert!(render(camera).rgba.iter().all(|&b| b == 0));
    let mut camera = Camera::default();
    camera.zoom(-3.);
    let coverage = |img: &Image| {
        img.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] != 0)
            .count()
    };
    assert!(coverage(&render(camera)) < coverage(&home) / 2);
    assert_eq!(home.rgba, render(Camera::default()).rgba);
}

#[test]
fn sliced_orbit_mesh_exposes_cut_faces_inside_the_whole_builds_frame() {
    let renderer = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    let mut scene = line(&["minecraft:red_wool"]);
    let region = &mut scene.regions[0];
    region.min = [-1, 4, 7];
    region.size = [2; 3];
    region.raw_size = [2; 3];
    region.blocks = Blocks::U8(vec![1; 8]);
    let whole = renderer.orbit_mesh(&scene, &cancel).unwrap();
    assert_eq!(whole.mesh.indices.len(), 24 * 6);
    // Keep the bottom layer: its top faces, hidden inside the cube, now show.
    let bottom = scene.clipped([-1, 4, 7], [0, 4, 8], &cancel).unwrap();
    let sliced = renderer
        .orbit_mesh_framed(&bottom, &whole, &cancel)
        .unwrap();
    assert_eq!(sliced.mesh.indices.len(), 16 * 6);
    assert_eq!(sliced.target, whole.target);
    assert_eq!(sliced.fit_span, whole.fit_span);
    // The slab keeps the cube's bottom face instead of recentring on itself.
    let extent = |m: &OrbitMesh, axis: usize| {
        let values = m.mesh.vertices.iter().map(|v| v.p[axis]);
        (
            values.clone().fold(f32::INFINITY, f32::min),
            values.fold(f32::NEG_INFINITY, f32::max),
        )
    };
    let (bottom, top) = extent(&whole, 1);
    assert_eq!(extent(&sliced, 1), (bottom, bottom + 1.));
    assert!(top > bottom + 1.5);
    // A single column on the low-X side stays on that side.
    let column = scene.clipped([-1, 4, 7], [-1, 5, 8], &cancel).unwrap();
    let column = renderer
        .orbit_mesh_framed(&column, &whole, &cancel)
        .unwrap();
    let (left, _) = extent(&whole, 0);
    assert_eq!(extent(&column, 0), (left, left + 1.));
    let size = [96, 80];
    let render = |mesh| {
        renderer
            .render_view(mesh, Camera::default(), size, Quality::Detailed, &cancel)
            .unwrap()
    };
    let (full, part) = (render(&whole), render(&sliced));
    let covered = |img: &Image| -> Vec<bool> {
        img.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3] != 0)
            .collect()
    };
    let (full, part) = (covered(&full), covered(&part));
    let shown = part.iter().filter(|&&c| c).count();
    assert!(shown > 0 && shown < full.iter().filter(|&&c| c).count());
    // The slab stays where it sits in the whole cube instead of being refit.
    assert!(part.iter().zip(&full).all(|(&p, &f)| !p || f));
}

#[test]
fn gpu_orbit_matches_software_after_camera_resize_and_mesh_changes() {
    let assets = Assets::fallback();
    let Ok(gpu) = pollster::block_on(gpu::Gpu::new(&assets)) else {
        return;
    };
    let renderer = cpu(assets);
    let cancel = AtomicBool::new(false);
    let a = renderer
        .orbit_mesh(
            &line(&[
                "minecraft:red_wool",
                "minecraft:glass",
                "minecraft:oak_stairs",
            ]),
            &cancel,
        )
        .unwrap();
    let b = renderer
        .orbit_mesh(&line(&["minecraft:blue_wool"]), &cancel)
        .unwrap();
    let mut camera = Camera::default();
    for (scene, size, scale) in [
        (&a, [123, 81], 1),
        (&a, [79, 155], 2),
        (&b, [85, 75], 2),
        (&a, [143, 95], 1),
    ] {
        camera.orbit(97., -14.);
        camera.pan(0.04, -0.02);
        camera.zoom(0.5);
        let view = scene.project(camera, size);
        let actual = gpu
            .draw_resolved(&scene.mesh, Some(&view), size, scale)
            .unwrap();
        let projected = view.software_mesh(&scene.mesh, &cancel).unwrap();
        let expected = raster::draw_resolved(
            &projected,
            &renderer.assets,
            &renderer.pool,
            size,
            scale,
            &cancel,
        )
        .unwrap();
        assert_eq!(actual.len(), (size[0] * size[1] * 4) as usize);
        let mismatches = actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<4>().0)
            .filter(|(a, b)| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > 4))
            .count();
        assert!(
            mismatches < actual.len() / 400,
            "{mismatches} mismatches on {}",
            gpu.name
        );
    }
}

#[test]
fn thumbnail_basis_matches_the_default_camera() {
    let (right, up, eye) = Camera::default().basis();
    for (actual, expected) in [(right, mesh::RIGHT), (up, mesh::UP), (eye, mesh::EYE_D)] {
        assert!((actual.as_dvec3() - expected).abs().max_element() < 1e-6);
    }
    // The two-cell occlusion needs equal x/z eye components no smaller than y.
    assert!((mesh::EYE_D.x - mesh::EYE_D.z).abs() < 1e-12 && mesh::EYE_D.y <= mesh::EYE_D.x);
}

/// A hollow stone shell with an optional gold block sealed inside, offset so
/// its interior is not on any single grid diagonal from the shell.
fn sealed_shell(n: u32, inner: bool) -> Scene {
    let mut scene = line(&["minecraft:stone", "minecraft:gold_block"]);
    let mut blocks = vec![0u8; (n * n * n) as usize];
    for y in 0..n {
        for z in 0..n {
            for x in 0..n {
                let edge = |v| v == 0 || v == n - 1;
                let i = ((y * n + z) * n + x) as usize;
                if edge(x) || edge(y) || edge(z) {
                    blocks[i] = 1;
                } else if inner && (x, y, z) == (2, n / 2, n - 3) {
                    blocks[i] = 2;
                }
            }
        }
    }
    scene.regions[0].size = [n; 3];
    scene.regions[0].raw_size = [n; 3];
    scene.regions[0].blocks = Blocks::U8(blocks);
    scene
}

#[test]
fn thumbnail_occlusion_drops_sealed_interiors_and_matches_the_unculled_view() {
    let r = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    for q in [Quality::Fast, Quality::Detailed] {
        let quads = |inner| {
            r.mesh(&sealed_shell(9, inner), q, &cancel)
                .unwrap()
                .vertices
                .len()
                / 4
        };
        assert_eq!(quads(true), quads(false), "{q:?}");
    }

    // A deterministic jumble with overhangs, gaps, glass and partial blocks.
    let names = [
        "minecraft:stone",
        "minecraft:glass",
        "minecraft:oak_slab",
        "minecraft:red_wool",
    ];
    let mut scene = line(&names);
    let n = 14u32;
    let mut seed = 0x2545_f491_u32;
    let blocks = (0..n * n * n)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            if seed % 7 < 3 {
                0
            } else {
                (seed % 4 + 1) as u8
            }
        })
        .collect();
    scene.regions[0].size = [n; 3];
    scene.regions[0].raw_size = [n; 3];
    scene.regions[0].blocks = Blocks::U8(blocks);
    let size = 160;
    let fixed = r
        .render(
            &r.mesh(&scene, Quality::Detailed, &cancel).unwrap(),
            size,
            Quality::Detailed,
            &cancel,
        )
        .unwrap();
    let orbit = r.orbit_mesh(&scene, &cancel).unwrap();
    let free = r
        .render_view(
            &orbit,
            Camera::default(),
            [size; 2],
            Quality::Detailed,
            &cancel,
        )
        .unwrap();
    let differing = fixed
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(free.rgba.as_chunks::<4>().0)
        .filter(|(a, b)| {
            a.iter()
                .zip(*b)
                .map(|(x, y)| x.abs_diff(*y) as u32)
                .sum::<u32>()
                > 48
        })
        .count();
    assert!(
        differing * 200 < (size * size) as usize,
        "{differing} pixels differ"
    );
}

#[test]
fn pre_downsampled_region_renders_isometric_and_orbit_views() {
    let r = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    let mut scene = line(&["minecraft:stone", "minecraft:gold_block"]);
    let reg = &mut scene.regions[0];
    reg.min = [-10, 0, 5];
    reg.raw_size = [17, 9, 13];
    reg.scale = 4;
    reg.size = [5, 3, 4]; // ceil([17, 9, 13] / 4)
    reg.raw_blocks = Some(500);
    let mut blocks = vec![0u8; 5 * 3 * 4];
    blocks[0] = 1;
    blocks[5 * 3 * 4 - 1] = 2;
    reg.blocks = Blocks::U8(blocks);

    let iso_mesh = r.mesh(&scene, Quality::Detailed, &cancel).unwrap();
    assert!(!iso_mesh.vertices.is_empty());
    let iso_img = r
        .render(&iso_mesh, 128, Quality::Detailed, &cancel)
        .unwrap();
    assert!(iso_img.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255));

    let orbit = r.orbit_mesh(&scene, &cancel).unwrap();
    let view = r
        .render_view(
            &orbit,
            Camera::default(),
            [128, 128],
            Quality::Detailed,
            &cancel,
        )
        .unwrap();
    assert!(view.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
}

#[test]
fn adjacent_water_and_glass_cull_internal_faces_and_fused_orbit_matches_software_mesh() {
    let r = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    // Two adjacent water blocks share an internal face that should be culled.
    let water2 = line(&["minecraft:water", "minecraft:water"]);
    let water1 = line(&["minecraft:water"]);
    let q1 = r.orbit_mesh(&water1, &cancel).unwrap().mesh.indices.len() / 6;
    let q2 = r.orbit_mesh(&water2, &cancel).unwrap().mesh.indices.len() / 6;
    assert_eq!(q1, 6);
    assert_eq!(q2, 10, "internal water-water face should be culled");

    // Ice culls against ice of any age (Minecraft 26.4 brittle ice), but not other blocks.
    let aged = |age: &str| BlockState {
        name: "minecraft:brittle_ice".into(),
        properties: BTreeMap::from([("age".into(), age.into())]),
    };
    let mut ice = line(&[
        "minecraft:brittle_ice",
        "minecraft:brittle_ice",
        "minecraft:ice",
    ]);
    ice.palette[1] = aged("0");
    ice.palette[2] = aged("3");
    let q = r.orbit_mesh(&ice, &cancel).unwrap().mesh.indices.len() / 6;
    assert_eq!(
        q, 16,
        "only the brittle ice ages should share a culled face"
    );

    // Fused parallel projection + axis-bucket culling must match software_mesh bit-for-bit.
    let scene = line(&[
        "minecraft:red_wool",
        "minecraft:glass",
        "minecraft:oak_stairs",
        "minecraft:water",
    ]);
    let orbit = r.orbit_mesh(&scene, &cancel).unwrap();
    let mut camera = Camera::default();
    for step in 0..4 {
        camera.orbit(83. * step as f32, -27. * step as f32);
        let size = [127, 93];
        let proj = orbit.project(camera, size);
        let fused = raster::draw_resolved_view(
            &orbit.mesh,
            Some(&proj),
            &r.assets,
            &r.pool,
            size,
            2,
            &cancel,
        )
        .unwrap();
        let sw = proj.software_mesh(&orbit.mesh, &cancel).unwrap();
        let reference = raster::draw_resolved(&sw, &r.assets, &r.pool, size, 2, &cancel).unwrap();
        assert_eq!(fused, reference, "mismatch on orbit step {step}");
    }
}

#[cfg(feature = "prepare-assets")]
#[test]
fn fast_thumbnails_flatten_dense_cutout_cubes_but_keep_sprite_silhouettes() {
    // Like 26.4 icicle bases: a mostly opaque cutout sprite must not turn into a
    // solid rectangle in flat-color thumbnails, while leaf-like cubes still flatten.
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("resources.zip");
    let destination = dir.path().join("assets.pack");
    let mut z = ZipWriter::new(File::create(&source).unwrap());
    for (path, json) in [
        (
            "blockstates/hedge.json",
            r#"{"variants":{"":{"model":"demo:block/hedge"}}}"#,
        ),
        (
            "blockstates/spike.json",
            r#"{"variants":{"":{"model":"demo:block/spike"}}}"#,
        ),
        (
            "models/block/hedge.json",
            r##"{"textures":{"all":"demo:paint/dense"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"#all"},"south":{"texture":"#all"},"east":{"texture":"#all"},"west":{"texture":"#all"},"up":{"texture":"#all"},"down":{"texture":"#all"}}}]}"##,
        ),
        (
            "models/block/spike.json",
            r##"{"textures":{"all":"demo:paint/dense"},"elements":[{"from":[0.8,0,8],"to":[15.2,16,8],"rotation":{"origin":[8,8,8],"axis":"y","angle":45},"faces":{"north":{"texture":"#all"},"south":{"texture":"#all"}}},{"from":[8,0,0.8],"to":[8,16,15.2],"rotation":{"origin":[8,8,8],"axis":"y","angle":45},"faces":{"east":{"texture":"#all"},"west":{"texture":"#all"}}}]}"##,
        ),
    ] {
        z.start_file(format!("assets/demo/{path}"), SimpleFileOptions::default())
            .unwrap();
        z.write_all(json.as_bytes()).unwrap();
    }
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 16, 16);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        // 12 of 16 columns opaque: dense enough to flatten a leaf-like cube.
        let row: Vec<u8> = (0..16)
            .flat_map(|x| {
                if x % 4 == 0 {
                    [0, 0, 0, 0]
                } else {
                    [120, 190, 240, 255]
                }
            })
            .collect();
        writer.write_image_data(&row.repeat(16)).unwrap();
    }
    z.start_file(
        "assets/demo/textures/paint/dense.png",
        SimpleFileOptions::default(),
    )
    .unwrap();
    z.write_all(&png_bytes).unwrap();
    z.finish().unwrap();
    prepare_assets(&source, &destination).unwrap();
    let r = cpu(Assets::read(&destination).unwrap());
    let cancel = AtomicBool::new(false);
    let flat_uv = r.assets.uv(0, [8.0, 8.0]);
    let is_flat = |v: &crate::mesh::Vertex| {
        (v.uv[0] - flat_uv[0]).abs() < 1e-6 && (v.uv[1] - flat_uv[1]).abs() < 1e-6
    };
    let span_17 = |name: &str| {
        let mut scene = line(&[name]);
        let r = &mut scene.regions[0];
        r.size = [17, 1, 1];
        r.raw_size = [17, 1, 1];
        let mut blocks = vec![0u8; 17];
        blocks[0] = 1;
        blocks[16] = 1;
        r.blocks = Blocks::U8(blocks);
        scene
    };
    // Builds <= 16x16x16 keep full Minecraft textures even in Fast thumbnails.
    let small_hedge = r
        .mesh(&line(&["demo:hedge"]), Quality::Fast, &cancel)
        .unwrap();
    assert!(!small_hedge.vertices.is_empty() && !small_hedge.vertices.iter().any(is_flat));

    // Larger builds (> 16 on any axis) switch to flat-color thumbnails, flattening
    // dense cutout cubes while preserving sprite silhouettes.
    let hedge = r
        .mesh(&span_17("demo:hedge"), Quality::Fast, &cancel)
        .unwrap();
    assert!(!hedge.vertices.is_empty() && hedge.vertices.iter().all(is_flat));
    let spike = r
        .mesh(&span_17("demo:spike"), Quality::Fast, &cancel)
        .unwrap();
    assert!(!spike.vertices.is_empty() && !spike.vertices.iter().any(is_flat));
}

#[cfg(feature = "prepare-assets")]
#[test]
fn fast_thumbnails_use_full_textures_up_to_16x16x16_and_flatten_larger_builds() {
    let tile = png_bytes(16, 16, [120, 120, 120, 255]);
    let json = |s: &str| s.as_bytes().to_vec();
    let (_dir, assets) = prepare_zip(&[
        (
            "minecraft/blockstates/cobblestone.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/cobblestone"}}}"#),
        ),
        (
            "minecraft/models/block/cobblestone.json",
            json(
                r##"{"textures":{"all":"minecraft:block/cobblestone"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"#all"},"south":{"texture":"#all"},"east":{"texture":"#all"},"west":{"texture":"#all"},"up":{"texture":"#all"},"down":{"texture":"#all"}}}]}"##,
            ),
        ),
        ("minecraft/textures/block/cobblestone.png", tile),
    ]);
    let r = cpu(assets.unwrap());
    let cancel = AtomicBool::new(false);
    let flat_uv = r.assets.uv(0, [8.0, 8.0]);
    let is_flat = |v: &crate::mesh::Vertex| {
        (v.uv[0] - flat_uv[0]).abs() < 1e-6 && (v.uv[1] - flat_uv[1]).abs() < 1e-6
    };
    let box_scene = |dims: [u32; 3]| {
        let mut scene = line(&["minecraft:cobblestone"]);
        let reg = &mut scene.regions[0];
        reg.size = dims;
        reg.raw_size = dims;
        let len = (dims[0] * dims[1] * dims[2]) as usize;
        let mut blocks = vec![0u8; len];
        blocks[0] = 1;
        blocks[len - 1] = 1;
        reg.blocks = Blocks::U8(blocks);
        scene
    };

    // Up to and including 16x16x16 keeps full textures in Fast thumbnails.
    for dims in [[1, 1, 1], [16, 16, 16]] {
        let fast = r.mesh(&box_scene(dims), Quality::Fast, &cancel).unwrap();
        assert!(
            fast.vertices.iter().any(|v| !is_flat(v)),
            "expected full textures for {dims:?}"
        );
    }

    // Any axis exceeding 16 switches Fast thumbnails to flat average color,
    // while Detailed and Orbit preserve full tile UVs.
    for dims in [[17, 1, 1], [1, 17, 1], [1, 1, 17]] {
        let scene = box_scene(dims);
        let fast = r.mesh(&scene, Quality::Fast, &cancel).unwrap();
        assert!(
            fast.vertices.iter().all(is_flat),
            "expected flat shading for {dims:?}"
        );
        let detailed = r.mesh(&scene, Quality::Detailed, &cancel).unwrap();
        assert!(detailed.vertices.iter().any(|v| !is_flat(v)));
        let orbit = r.orbit_mesh(&scene, &cancel).unwrap();
        assert!(orbit.mesh.vertices.iter().any(|v| !is_flat(v)));
    }
}

#[cfg(feature = "prepare-assets")]
#[test]
fn legacy_block_aliases_wall_properties_and_leaf_tints_resolve_modern_assets() {
    let tile = png_bytes(16, 16, [200, 200, 200, 255]);
    let json = |s: &str| s.as_bytes().to_vec();
    let (_dir, assets) = prepare_zip(&[
        (
            "minecraft/blockstates/short_grass.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/short_grass"}}}"#),
        ),
        (
            "minecraft/blockstates/dirt_path.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/dirt_path"}}}"#),
        ),
        (
            "minecraft/blockstates/iron_chain.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/iron_chain"}}}"#),
        ),
        (
            "minecraft/blockstates/diorite_wall.json",
            json(
                r#"{"multipart":[{"when":{"up":"true"},"apply":{"model":"minecraft:block/wall_post"}},{"when":{"east":"low"},"apply":{"model":"minecraft:block/wall_side","y":90}},{"when":{"south":"low"},"apply":{"model":"minecraft:block/wall_side","y":180}}]}"#,
            ),
        ),
        (
            "minecraft/blockstates/cherry_leaves.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/cherry_leaves"}}}"#),
        ),
        (
            "minecraft/models/block/short_grass.json",
            json(
                r##"{"textures":{"cross":"minecraft:block/short_grass"},"elements":[{"from":[0.8,0,8],"to":[15.2,16,8],"rotation":{"origin":[8,8,8],"axis":"y","angle":45,"rescale":true},"faces":{"north":{"texture":"#cross","tintindex":0},"south":{"texture":"#cross","tintindex":0}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/dirt_path.json",
            json(
                r##"{"textures":{"all":"minecraft:block/dirt_path_top"},"elements":[{"from":[0,0,0],"to":[16,15,16],"faces":{"up":{"texture":"#all"}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/iron_chain.json",
            json(
                r##"{"textures":{"all":"minecraft:block/iron_chain"},"elements":[{"from":[6,0,6],"to":[10,16,10],"faces":{"south":{"texture":"#all"}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/wall_post.json",
            json(
                r##"{"textures":{"all":"minecraft:block/diorite"},"elements":[{"from":[4,0,4],"to":[12,16,12],"faces":{"up":{"texture":"#all"}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/wall_side.json",
            json(
                r##"{"textures":{"all":"minecraft:block/diorite"},"elements":[{"from":[5,0,0],"to":[11,14,8],"faces":{"up":{"texture":"#all"}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/cherry_leaves.json",
            json(
                r##"{"textures":{"all":"minecraft:block/cherry_leaves"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"up":{"texture":"#all","tintindex":0}}}]}"##,
            ),
        ),
        ("minecraft/textures/block/short_grass.png", tile.clone()),
        ("minecraft/textures/block/dirt_path_top.png", tile.clone()),
        ("minecraft/textures/block/iron_chain.png", tile.clone()),
        ("minecraft/textures/block/diorite.png", tile.clone()),
        ("minecraft/textures/block/cherry_leaves.png", tile),
    ]);
    let assets = assets.unwrap();

    // Legacy `minecraft:grass` resolves to `short_grass` with grass tint and non-opaque cross shape.
    let grass = assets.model(&state("minecraft:grass"));
    assert!(!grass.opaque_cube && !grass.full_cube);
    assert_eq!(grass.faces.len(), 2);
    assert_eq!(
        Some(grass.faces[0].tile),
        assets.tile_id("minecraft:block/short_grass")
    );
    assert!(grass.faces[0].color[1] > grass.faces[0].color[0]);

    // Legacy `grass_path` -> `dirt_path`, `chain` -> `iron_chain`.
    let path = assets.model(&state("minecraft:grass_path"));
    assert_eq!(
        Some(path.faces[0].tile),
        assets.tile_id("minecraft:block/dirt_path_top")
    );
    let chain = assets.model(&state("minecraft:chain"));
    assert_eq!(
        Some(chain.faces[0].tile),
        assets.tile_id("minecraft:block/iron_chain")
    );

    // 1.13-1.15 boolean wall properties match modern `low`/`none` multipart rules.
    let mut old_wall = state("minecraft:diorite_wall");
    for (k, v) in [
        ("up", "true"),
        ("east", "true"),
        ("south", "true"),
        ("north", "false"),
        ("west", "false"),
    ] {
        old_wall.properties.insert(k.into(), v.into());
    }
    let wall = assets.model(&old_wall);
    assert_eq!(wall.faces.len(), 3, "post + east side + south side");

    // Cherry leaves are pre-colored pink and must not receive green biome tint.
    let cherry = assets.model(&state("minecraft:cherry_leaves"));
    assert_eq!(cherry.faces[0].color, [255; 4]);
}

#[cfg(feature = "prepare-assets")]
#[test]
fn elementless_chests_banners_and_water_use_real_textures_and_shapes() {
    let json = |s: &str| s.as_bytes().to_vec();
    let solid = |rgba| png_bytes(16, 16, rgba);
    let chest_sheet = png_bytes(64, 64, [180, 120, 40, 255]);
    let water_tex = png_bytes(16, 32, [200, 200, 200, 180]);
    let (_dir, assets) = prepare_zip(&[
        (
            "minecraft/blockstates/chest.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/chest"}}}"#),
        ),
        (
            "minecraft/blockstates/cyan_wall_banner.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/banner"}}}"#),
        ),
        (
            "minecraft/blockstates/water.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/water"}}}"#),
        ),
        (
            "minecraft/blockstates/kelp.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/kelp"}}}"#),
        ),
        (
            "minecraft/models/block/chest.json",
            json(r#"{"textures":{"particle":"minecraft:block/oak_planks"}}"#),
        ),
        (
            "minecraft/models/block/banner.json",
            json(r#"{"textures":{"particle":"minecraft:block/oak_planks"}}"#),
        ),
        (
            "minecraft/models/block/water.json",
            json(r#"{"textures":{"particle":"minecraft:block/water_still"}}"#),
        ),
        (
            "minecraft/models/block/kelp.json",
            json(
                r##"{"textures":{"cross":"minecraft:block/kelp"},"elements":[{"from":[0.8,0,8],"to":[15.2,16,8],"faces":{"south":{"texture":"#cross"}}}]}"##,
            ),
        ),
        ("minecraft/textures/entity/chest/normal.png", chest_sheet),
        (
            "minecraft/textures/block/cyan_wool.png",
            solid([50, 140, 150, 255]),
        ),
        (
            "minecraft/textures/block/oak_planks.png",
            solid([160, 130, 80, 255]),
        ),
        ("minecraft/textures/block/water_still.png", water_tex),
        (
            "minecraft/textures/block/kelp.png",
            solid([40, 120, 40, 255]),
        ),
    ]);
    let assets = assets.unwrap();

    let mut chest_state = state("minecraft:chest");
    chest_state
        .properties
        .insert("facing".into(), "west".into());
    chest_state
        .properties
        .insert("type".into(), "single".into());
    let chest = assets.model(&chest_state);
    assert!(!chest.full_cube && !chest.opaque_cube);
    assert!(chest.faces.iter().all(|f| f.tile != 0));
    assert!(assets
        .tile_id("minecraft:entity/chest/normal_front")
        .is_some());

    let mut banner_state = state("minecraft:cyan_wall_banner");
    banner_state
        .properties
        .insert("facing".into(), "east".into());
    let banner = assets.model(&banner_state);
    assert!(!banner.full_cube && !banner.within_unit_cube);
    assert!(banner
        .faces
        .iter()
        .any(|f| Some(f.tile) == assets.tile_id("minecraft:block/cyan_wool")));

    let water = assets.model(&state("minecraft:water"));
    assert!(water.full_cube && !water.opaque_cube);
    assert_eq!(
        Some(water.faces[0].tile),
        assets.tile_id("minecraft:block/water_still")
    );
    assert!(water.faces[0].force_translucent);

    // Adjacent water + kelp shares no internal water wall, while kelp still gets a seamless top surface.
    let r = cpu(assets);
    let cancel = AtomicBool::new(false);
    let scene = line(&["minecraft:water", "minecraft:kelp"]);
    let mesh = r.orbit_mesh(&scene, &cancel).unwrap();
    // Water has 5 exposed faces (culled against kelp); kelp has 1 cross face + 5 outer water-shell faces.
    assert_eq!(mesh.mesh.indices.len() / 6, 11);
}

#[cfg(feature = "prepare-assets")]
fn png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer
        .write_image_data(&rgba.repeat((width * height) as usize))
        .unwrap();
    drop(writer);
    out
}

/// Write `files` (paths below `assets/`) into a ZIP and prepare it.
#[cfg(feature = "prepare-assets")]
fn prepare_zip(files: &[(&str, Vec<u8>)]) -> (tempfile::TempDir, Result<Assets>) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("resources.zip");
    let destination = dir.path().join("assets.pack");
    let mut z = ZipWriter::new(File::create(&source).unwrap());
    for (path, bytes) in files {
        z.start_file(format!("assets/{path}"), SimpleFileOptions::default())
            .unwrap();
        z.write_all(bytes).unwrap();
    }
    z.finish().unwrap();
    let assets = prepare_assets(&source, &destination).and_then(|()| Assets::read(&destination));
    (dir, assets)
}

#[cfg(feature = "prepare-assets")]
#[test]
fn prepared_packs_keep_only_textures_placed_blocks_draw() {
    let tile = png_bytes(16, 16, [90, 90, 90, 255]);
    let json = |s: &str| s.as_bytes().to_vec();
    let mut files = vec![
        (
            "minecraft/blockstates/stone.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/stone"}}}"#),
        ),
        (
            "minecraft/blockstates/barrier.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/barrier"}}}"#),
        ),
        (
            "minecraft/blockstates/light.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/light"}}}"#),
        ),
        (
            "minecraft/blockstates/structure_void.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/structure_void"}}}"#),
        ),
        (
            "minecraft/blockstates/white_shulker_box.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/white_shulker_box"}}}"#),
        ),
        (
            "minecraft/blockstates/heavy_core.json",
            json(r#"{"variants":{"":{"model":"minecraft:block/heavy_core"}}}"#),
        ),
        (
            "minecraft/models/block/cube_all.json",
            json(
                r##"{"textures":{"particle":"#all"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"up":{"texture":"#all"},"down":{"texture":"#all"},"north":{"texture":"#all"},"south":{"texture":"#all"},"east":{"texture":"#all"},"west":{"texture":"#all"}}}]}"##,
            ),
        ),
        (
            "minecraft/models/block/stone.json",
            json(
                r#"{"parent":"minecraft:block/cube_all","textures":{"all":"minecraft:block/stone","unused":"minecraft:block/unused_extra","particle":"minecraft:block/stone_particle"}}"#,
            ),
        ),
        (
            "minecraft/models/block/stone_inventory.json",
            json(
                r#"{"parent":"minecraft:block/cube_all","textures":{"all":"minecraft:block/stone_inventory_tex"}}"#,
            ),
        ),
        (
            "minecraft/models/block/barrier.json",
            json(r#"{"textures":{"particle":"minecraft:item/barrier"}}"#),
        ),
        (
            "minecraft/models/block/light.json",
            json(r#"{"textures":{"particle":"minecraft:item/light_00"}}"#),
        ),
        (
            "minecraft/models/block/structure_void.json",
            json(r#"{"textures":{"particle":"minecraft:item/structure_void"}}"#),
        ),
        (
            "minecraft/models/block/white_shulker_box.json",
            json(r#"{"textures":{"particle":"minecraft:block/white_shulker_box_particle"}}"#),
        ),
        (
            "minecraft/models/block/heavy_core.json",
            json(
                r#"{"textures":{"all":"minecraft:block/heavy_core"},"elements":[{"from":[4,0,4],"to":[12,8,12],"faces":{"up":{"texture":"all"}}}]}"#,
            ),
        ),
    ];
    for name in [
        "block/stone",
        "block/stone_particle",
        "block/unused_extra",
        "block/stone_inventory_tex",
        "block/white_shulker_box",
        "block/white_shulker_box_particle",
        "block/heavy_core",
        "item/barrier",
        "item/light_00",
        "item/structure_void",
    ] {
        files.push((
            Box::leak(format!("minecraft/textures/{name}.png").into_boxed_str()),
            tile.clone(),
        ));
    }
    // Unreferenced, far beyond the decoder's pixel limit: must never be opened.
    files.push((
        "minecraft/textures/block/unused.png",
        png_bytes(4096, 16, [1, 2, 3, 255]),
    ));
    let (_dir, assets) = prepare_zip(&files);
    let assets = assets.unwrap();
    for kept in [
        "minecraft:block/stone",
        "minecraft:block/white_shulker_box",
        "minecraft:block/heavy_core",
    ] {
        assert!(assets.tile_id(kept).is_some(), "{kept} should be packed");
    }
    for dropped in [
        "minecraft:block/stone_particle",
        "minecraft:block/unused_extra",
        "minecraft:block/stone_inventory_tex",
        "minecraft:block/white_shulker_box_particle",
        "minecraft:block/unused",
        "minecraft:item/barrier",
        "minecraft:item/light_00",
        "minecraft:item/structure_void",
    ] {
        assert!(
            assets.tile_id(dropped).is_none(),
            "{dropped} should be skipped"
        );
    }
    assert!(assets.model_json("minecraft:block/stone").is_some());
    assert!(assets
        .model_json("minecraft:block/stone_inventory")
        .is_none());
    assert!(assets.model_json("minecraft:block/barrier").is_none());
    assert!(assets.state_json("minecraft:barrier").is_none());
    let core = assets.model(&state("minecraft:heavy_core"));
    assert_eq!(core.faces.len(), 1);
    assert_eq!(
        Some(core.faces[0].tile),
        assets.tile_id("minecraft:block/heavy_core")
    );
}

#[cfg(feature = "prepare-assets")]
#[test]
fn texture_only_packs_keep_block_tiles_but_not_overlays_or_items() {
    let tile = png_bytes(16, 16, [200, 10, 10, 255]);
    let files: Vec<(&str, Vec<u8>)> = [
        "block/stone",
        "block/oak_planks",
        "block/destroy_stage_0",
        "block/debug",
        "block/debug2",
        "block/torch_particle",
        "block/chest_inventory",
        "item/diamond",
    ]
    .into_iter()
    .map(|name| {
        let path: &str = Box::leak(format!("minecraft/textures/{name}.png").into_boxed_str());
        (path, tile.clone())
    })
    .collect();
    let (_dir, assets) = prepare_zip(&files);
    let assets = assets.unwrap();
    assert!(assets.tile_id("minecraft:block/stone").is_some());
    assert!(assets.tile_id("minecraft:block/oak_planks").is_some());
    for dropped in [
        "minecraft:block/destroy_stage_0",
        "minecraft:block/debug",
        "minecraft:block/debug2",
        "minecraft:block/torch_particle",
        "minecraft:block/chest_inventory",
        "minecraft:item/diamond",
    ] {
        assert!(
            assets.tile_id(dropped).is_none(),
            "{dropped} should be skipped"
        );
    }
}

#[cfg(feature = "prepare-assets")]
#[test]
fn preparing_assets_onto_their_own_source_fails_without_touching_it() {
    let tile = png_bytes(16, 16, [1, 1, 1, 255]);
    let (dir, assets) = prepare_zip(&[("minecraft/textures/block/stone.png", tile)]);
    assets.unwrap();
    let source = dir.path().join("resources.zip");
    let before = fs::read(&source).unwrap();
    assert!(prepare_assets(&source, &source).is_err());
    let alias = dir.path().join("sub/../resources.zip");
    fs::create_dir(dir.path().join("sub")).unwrap();
    assert!(prepare_assets(&source, &alias).is_err());
    #[cfg(unix)]
    {
        let link = dir.path().join("link.zip");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(prepare_assets(&source, &link).is_err());
        let hard = dir.path().join("hard.zip");
        fs::hard_link(&source, &hard).unwrap();
        assert!(prepare_assets(&source, &hard).is_err());
    }
    assert_eq!(fs::read(&source).unwrap(), before);
}

#[test]
fn technical_blocks_are_invisible_and_never_cull_neighbours() {
    let r = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    let alone = r
        .mesh(&line(&["minecraft:stone"]), Quality::Fast, &cancel)
        .unwrap()
        .vertices
        .len();
    for name in [
        "minecraft:barrier",
        "minecraft:light",
        "minecraft:structure_void",
        "minecraft:moving_piston",
    ] {
        let model = r.assets.model(&state(name));
        assert!(model.faces.is_empty() && !model.opaque_cube, "{name}");
        let mesh = r
            .mesh(&line(&["minecraft:stone", name]), Quality::Fast, &cancel)
            .unwrap();
        assert_eq!(mesh.vertices.len(), alone, "{name} must not hide stone");
    }
    for name in [
        "minecraft:chest",
        "minecraft:white_shulker_box",
        "minecraft:water",
    ] {
        assert!(!r.assets.model(&state(name)).faces.is_empty(), "{name}");
    }
}

#[test]
fn explicitly_empty_elements_draw_nothing() {
    let mut assets = Assets::fallback();
    let index = assets.dynamic_index_mut();
    index.states.insert(
        "demo:ghost".into(),
        r#"{"variants":{"":{"model":"demo:block/ghost"}}}"#.into(),
    );
    index
        .models
        .insert("demo:block/ghost".into(), r#"{"elements":[]}"#.into());
    let model = assets.model(&state("demo:ghost"));
    assert!(model.faces.is_empty() && !model.opaque_cube && !model.full_cube);
}

#[test]
fn later_air_regions_clear_clipped_trailing_cells_of_downsampled_regions() {
    let air = |x: i32, width: u32| Region {
        name: "air".into(),
        min: [x, 0, 0],
        size: [width, 1, 1],
        raw_size: [width, 1, 1],
        scale: 1,
        raw_blocks: None,
        blocks: Blocks::U8(vec![0; width as usize]),
    };
    let mut scene = line(&["minecraft:stone"]);
    // Three stone voxels at scale 2: a full cell and a clipped one-voxel cell.
    let reg = &mut scene.regions[0];
    reg.raw_size = [3, 1, 1];
    reg.size = [2, 1, 1];
    reg.scale = 2;
    reg.raw_blocks = Some(3);
    reg.blocks = Blocks::U8(vec![1, 1]);
    // Neither air region covers the stone alone, so both must be applied per cell.
    scene.regions.extend([air(0, 2), air(2, 1)]);
    assert_eq!(scene.stats().blocks, 0);
    let r = cpu(Assets::fallback());
    let cancel = AtomicBool::new(false);
    for q in [Quality::Fast, Quality::Detailed] {
        assert!(r.mesh(&scene, q, &cancel).unwrap().vertices.is_empty());
    }
    assert!(r
        .orbit_mesh(&scene, &cancel)
        .unwrap()
        .mesh
        .vertices
        .is_empty());
}

#[test]
fn concurrent_cpu_renders_share_one_worker_pool() {
    let r = std::sync::Arc::new(cpu(Assets::fallback()));
    let cancel = AtomicBool::new(false);
    let mesh = std::sync::Arc::new(
        r.mesh(
            &line(&["minecraft:stone", "minecraft:glass", "minecraft:gold_block"]),
            Quality::Detailed,
            &cancel,
        )
        .unwrap(),
    );
    let expected = r.render(&mesh, 256, Quality::Detailed, &cancel).unwrap();
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let (r, mesh) = (r.clone(), mesh.clone());
            std::thread::spawn(move || {
                let cancel = AtomicBool::new(false);
                (0..8)
                    .map(|_| r.render(&mesh, 256, Quality::Detailed, &cancel).unwrap())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for t in threads {
        for image in t.join().unwrap() {
            assert_eq!(image.rgba, expected.rgba);
        }
    }
}
