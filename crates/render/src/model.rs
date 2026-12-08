use crate::assets::{Alpha, Assets};
use glam::{Mat3, Vec3};
use litematic_core::BlockState;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub(crate) struct Face {
    pub points: [Vec3; 4],
    pub normal: Vec3,
    pub cull: Option<[i32; 3]>,
    pub uv: [[f32; 2]; 4],
    pub tile: u16,
    pub color: [u8; 4],
}
#[derive(Clone)]
pub(crate) struct Model {
    pub faces: Vec<Face>,
    pub opaque_cube: bool,
}
const DIRS: [(&str, [i32; 3]); 6] = [
    ("south", [0, 0, 1]),
    ("north", [0, 0, -1]),
    ("east", [1, 0, 0]),
    ("west", [-1, 0, 0]),
    ("up", [0, 1, 0]),
    ("down", [0, -1, 0]),
];
fn v(p: [i32; 3]) -> Vec3 {
    Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
}
fn corners(min: Vec3, max: Vec3, dir: usize) -> [Vec3; 4] {
    let [x, y, z] = min.to_array();
    let [a, b, c] = max.to_array();
    let p = match dir {
        0 => [[x, b, c], [x, y, c], [a, y, c], [a, b, c]],
        1 => [[a, b, z], [a, y, z], [x, y, z], [x, b, z]],
        2 => [[a, b, c], [a, y, c], [a, y, z], [a, b, z]],
        3 => [[x, b, z], [x, y, z], [x, y, c], [x, b, c]],
        4 => [[x, b, z], [x, b, c], [a, b, c], [a, b, z]],
        _ => [[x, y, c], [x, y, z], [a, y, z], [a, y, c]],
    };
    p.map(Vec3::from_array)
}
fn implicit_uv(lo: Vec3, hi: Vec3, dir: usize) -> [f32; 4] {
    let [x, y, z] = lo.to_array();
    let [a, b, c] = hi.to_array();
    match dir {
        0 => [x, 16. - b, a, 16. - y],
        1 => [16. - a, 16. - b, 16. - x, 16. - y],
        2 => [16. - c, 16. - b, 16. - z, 16. - y],
        3 => [z, 16. - b, c, 16. - y],
        4 => [x, z, a, c],
        _ => [x, 16. - c, a, 16. - z],
    }
}
fn uv_rect([x, y, a, b]: [f32; 4]) -> [[f32; 2]; 4] {
    [[x, y], [x, b], [a, b], [a, y]]
}
pub(crate) fn namespace(s: &str) -> String {
    if s.contains(':') {
        s.to_owned()
    } else {
        format!("minecraft:{s}")
    }
}
fn matches_condition(v: &Value, state: &BlockState, level: u8) -> bool {
    if level > 16 {
        return false;
    }
    v.as_object().is_some_and(|obj| {
        obj.iter().all(|(prop, val)| match prop.as_str() {
            "OR" => val
                .as_array()
                .is_some_and(|ops| ops.iter().any(|o| matches_condition(o, state, level + 1))),
            "AND" => val
                .as_array()
                .is_some_and(|ops| ops.iter().all(|o| matches_condition(o, state, level + 1))),
            _ => val
                .as_str()
                .zip(state.properties.get(prop))
                .is_some_and(|(s, actual)| {
                    let (invert, s) = s.strip_prefix('!').map_or((false, s), |x| (true, x));
                    s.split('|').any(|x| x == actual) ^ invert
                }),
        })
    })
}
fn vector(v: &Value) -> Option<Vec3> {
    let a = v.as_array()?;
    if a.len() != 3 {
        return None;
    }
    let p = Vec3::new(
        a[0].as_f64()? as f32,
        a[1].as_f64()? as f32,
        a[2].as_f64()? as f32,
    );
    (p.is_finite() && p.abs().max_element() <= 1024.).then_some(p)
}
fn cube(lo: Vec3, hi: Vec3, color: [u8; 4], tile: u16, faces: &mut Vec<Face>) {
    for (i, (_, d)) in DIRS.iter().enumerate() {
        let points = corners(lo, hi, i);
        let normal = v(*d);
        let boundary = points
            .iter()
            .all(|p| (p.dot(normal) - normal.max(Vec3::ZERO).element_sum()).abs() < 0.001);
        faces.push(Face {
            points,
            normal,
            cull: boundary.then_some(*d),
            uv: uv_rect(implicit_uv(lo * 16., hi * 16., i)),
            tile,
            color,
        });
    }
}
fn tint(state: &BlockState) -> [u8; 4] {
    match state.name.as_str() {
        "minecraft:redstone_wire" => {
            let power = state
                .properties
                .get("power")
                .and_then(|v| v.parse::<u8>().ok())
                .unwrap_or(0)
                .min(15);
            let f = f32::from(power) / 15.;
            [
                if power == 0 {
                    77
                } else {
                    ((f * 0.6 + 0.4) * 255.) as u8
                },
                ((f * f * 0.7 - 0.5).max(0.) * 255.) as u8,
                0,
                255,
            ]
        }
        "minecraft:water" | "minecraft:bubble_column" | "minecraft:water_cauldron" => {
            [75, 119, 206, 255]
        }
        "minecraft:spruce_leaves" => [97, 153, 97, 255],
        "minecraft:birch_leaves" => [128, 167, 85, 255],
        "minecraft:grass_block"
        | "minecraft:short_grass"
        | "minecraft:tall_grass"
        | "minecraft:fern"
        | "minecraft:large_fern"
        | "minecraft:potted_fern"
        | "minecraft:sugar_cane" => [130, 179, 91, 255],
        "minecraft:vine" | "minecraft:lily_pad" => [111, 159, 72, 255],
        n if n.starts_with("minecraft:") && n.ends_with("_leaves") => [113, 168, 76, 255],
        _ => [255; 4],
    }
}
fn locked_uv(face: usize, turn: Mat3, uv: [f32; 2]) -> [f32; 2] {
    let basis = |i| {
        let p = corners(Vec3::ZERO, Vec3::ONE, i);
        (p[3] - p[0], p[1] - p[0])
    };
    let normal = (turn * v(DIRS[face].1)).round().as_ivec3().to_array();
    let target = DIRS.iter().position(|(_, n)| *n == normal).unwrap_or(face);
    let (s, t) = basis(face);
    let (world_s, world_t) = basis(target);
    let offset = turn * (s * (uv[0] - 8.) + t * (uv[1] - 8.));
    [8. + offset.dot(world_s), 8. + offset.dot(world_t)]
}
impl Assets {
    fn resolve_resource(&self, state: &BlockState) -> Option<Model> {
        let doc: Value = serde_json::from_str(self.index.states.get(&state.name)?).ok()?;
        let mut instances = Vec::new();
        if let Some(variants) = doc.get("variants").and_then(Value::as_object) {
            let (_, val) = variants.iter().find(|(k, _)| {
                k.is_empty()
                    || k.split(',').all(|term| {
                        term.split_once('=').is_some_and(|(prop, val)| {
                            match state.properties.get(prop) {
                                Some(value) => value == val,
                                // Older or minimal palettes can omit the default unsnowed state.
                                None => prop == "snowy" && val == "false",
                            }
                        })
                    })
            })?;
            instances.push(val);
        }
        if let Some(parts) = doc.get("multipart").and_then(Value::as_array) {
            for p in parts {
                if p.get("when").is_none_or(|w| matches_condition(w, state, 0)) {
                    instances.push(p.get("apply")?);
                }
            }
        }
        let mut faces = Vec::new();
        let mut opaque_cube = false;
        for inst in instances.iter().take(64) {
            let item = inst.as_array().and_then(|a| a.first()).unwrap_or(inst);
            let mut id = namespace(item.get("model")?.as_str()?);
            if ["x", "y"]
                .iter()
                .any(|&axis| item[axis].as_i64().unwrap_or(0) % 90 != 0)
            {
                return None;
            }
            let angle = |k: &str| {
                -(item[k].as_i64().unwrap_or(0) % 360) as f32 * std::f32::consts::PI / 180.
            };
            let turn = Mat3::from_rotation_y(angle("y")) * Mat3::from_rotation_x(angle("x"));
            let mut textures = BTreeMap::new();
            let mut elements = None;
            let mut parents = BTreeSet::new();
            loop {
                if parents.len() >= 32 || !parents.insert(id.clone()) {
                    return None;
                }
                let mut model: Value = serde_json::from_str(self.index.models.get(&id)?).ok()?;
                if let Some(map) = model["textures"].as_object() {
                    for (k, val) in map {
                        textures
                            .entry(k.clone())
                            .or_insert(val.as_str()?.to_owned());
                    }
                }
                if elements.is_none() && model["elements"].is_array() {
                    elements = Some(model["elements"].take())
                }
                if let Some(p) = model["parent"].as_str() {
                    id = namespace(p)
                } else {
                    break;
                }
            }
            let elements = elements?;
            for el in elements.as_array()? {
                let lo = vector(&el["from"])?;
                let hi = vector(&el["to"])?;
                let mut origin = Vec3::ZERO;
                let mut rotation = Mat3::IDENTITY;
                let mut rescale = Vec3::ONE;
                if let Some(r) = el.get("rotation") {
                    origin = vector(&r["origin"])?;
                    let a = (r["angle"].as_f64()? as f32).to_radians();
                    if !a.is_finite() {
                        return None;
                    }
                    rotation = match r["axis"].as_str()? {
                        "x" => Mat3::from_rotation_x(a),
                        "y" => Mat3::from_rotation_y(a),
                        "z" => Mat3::from_rotation_z(a),
                        _ => return None,
                    };
                    if r["rescale"].as_bool() == Some(true) {
                        let k = a.cos().abs().recip();
                        if !k.is_finite() || k > 4. {
                            return None;
                        }
                        rescale = match r["axis"].as_str()? {
                            "x" => Vec3::new(1., k, k),
                            "y" => Vec3::new(k, 1., k),
                            _ => Vec3::new(k, k, 1.),
                        };
                    }
                }
                let mut all_opaque = true;
                for (i, (d, n)) in DIRS.iter().enumerate() {
                    let Some(f) = el["faces"].get(*d) else {
                        all_opaque = false;
                        continue;
                    };
                    if faces.len() >= 384 {
                        return None;
                    }
                    let mut tex = f["texture"].as_str()?;
                    for _ in 0..32 {
                        if let Some(key) = tex.strip_prefix('#') {
                            tex = textures.get(key)?
                        } else {
                            break;
                        }
                    }
                    let tile = self.index.tiles.get(&namespace(tex)).copied().unwrap_or(0);
                    let color = if tile == 0 {
                        base_color(&state.name)
                    } else if f
                        .get("tintindex")
                        .and_then(Value::as_i64)
                        .is_some_and(|x| x >= 0)
                    {
                        tint(state)
                    } else {
                        [255; 4]
                    };
                    all_opaque &= self.alpha[usize::from(tile)] == Alpha::Solid && color[3] == 255;
                    let rect = if let Some(a) = f["uv"].as_array() {
                        if a.len() != 4 {
                            return None;
                        }
                        let mut uv = [0.; 4];
                        for (dst, val) in uv.iter_mut().zip(a) {
                            *dst = val.as_f64()? as f32;
                            if !dst.is_finite() {
                                return None;
                            }
                        }
                        uv
                    } else {
                        implicit_uv(lo, hi, i)
                    };
                    let mut uv = uv_rect(rect);
                    uv.rotate_left(((f["rotation"].as_u64().unwrap_or(0) / 90) % 4) as usize);
                    if item["uvlock"].as_bool() == Some(true) {
                        uv = uv.map(|p| locked_uv(i, turn, p));
                    }
                    let points = corners(lo, hi, i).map(|p| {
                        (turn * ((rotation * (p - origin)) * rescale + origin - Vec3::splat(8.))
                            + Vec3::splat(8.))
                            / 16.
                    });
                    let cull = f["cullface"]
                        .as_str()
                        .and_then(|s| DIRS.iter().find(|d| d.0 == s))
                        .map(|(_, d)| (turn * v(*d)).round().as_ivec3().to_array());
                    faces.push(Face {
                        points,
                        normal: turn * rotation * v(*n),
                        cull,
                        uv,
                        tile,
                        color,
                    });
                }
                opaque_cube |= lo == Vec3::ZERO
                    && hi == Vec3::splat(16.)
                    && rotation == Mat3::IDENTITY
                    && all_opaque;
            }
        }
        (!faces.is_empty()).then_some(Model { faces, opaque_cube })
    }
    pub fn unit_cube(&self, state: &BlockState) -> Model {
        let mut faces = Vec::new();
        let color = base_color(&state.name);
        cube(Vec3::ZERO, Vec3::ONE, color, 0, &mut faces);
        Model {
            faces,
            opaque_cube: color[3] == 255,
        }
    }
    pub fn model(&self, state: &BlockState) -> std::sync::Arc<Model> {
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = models.get(state) {
            return m.clone();
        }
        let model = std::sync::Arc::new(
            self.resolve_resource(state)
                .unwrap_or_else(|| self.fallback_model(state)),
        );
        if state.name.len()
            + state
                .properties
                .iter()
                .map(|(k, v)| 96 + k.len() + v.len())
                .sum::<usize>()
            < 8192
        {
            models.put(state.clone(), model.clone());
        }
        model
    }
    pub fn fallback_model(&self, state: &BlockState) -> Model {
        let name = state.name.split(':').next_back().unwrap_or(&state.name);
        let tile = self
            .index
            .tiles
            .get(&format!(
                "{}:block/{name}",
                state.name.split(':').next().unwrap_or("minecraft")
            ))
            .copied()
            .unwrap_or(0);
        let color = if tile == 0 {
            base_color(name)
        } else {
            [255; 4]
        };
        let mut faces = Vec::new();
        let mut add = |a: [f32; 3], b: [f32; 3]| cube(a.into(), b.into(), color, tile, &mut faces);
        let mut opaque_cube = false;
        let prop = |k: &str| state.properties.get(k).map(String::as_str).unwrap_or("");
        if name.ends_with("_slab") && prop("type") != "double" {
            let y = if prop("type") == "top" { 0.5 } else { 0. };
            add([0., y, 0.], [1., y + 0.5, 1.]);
        } else if name.ends_with("_stairs") {
            let y = if prop("half") == "top" { 0.5 } else { 0. };
            add([0., y, 0.], [1., y + 0.5, 1.]);
            let (x, z, a, b) = match prop("facing") {
                "east" => (0.5, 0., 1., 1.),
                "west" => (0., 0., 0.5, 1.),
                "south" => (0., 0.5, 1., 1.),
                _ => (0., 0., 1., 0.5),
            };
            add([x, 0.5 - y, z], [a, 1. - y, b]);
        } else if name.ends_with("_fence") {
            add([0.375, 0., 0.375], [0.625, 1., 0.625]);
            for (key, x, z, a, b) in [
                ("west", 0., 0.4375, 0.5, 0.5625),
                ("east", 0.5, 0.4375, 1., 0.5625),
                ("north", 0.4375, 0., 0.5625, 0.5),
                ("south", 0.4375, 0.5, 0.5625, 1.),
            ] {
                if prop(key) == "true" {
                    for y in [0.375, 0.75] {
                        add([x, y, z], [a, y + 0.125, b])
                    }
                }
            }
        } else if name.ends_with("sapling")
            || name.contains("flower")
            || matches!(
                name,
                "fern" | "poppy" | "dandelion" | "short_grass" | "tall_grass"
            )
        {
            // Narrow crossed blades keep plants legible when the original cutout texture is absent.
            add([0.1, 0., 0.48], [0.9, 0.65, 0.52]);
            add([0.48, 0., 0.1], [0.52, 0.65, 0.9]);
        } else if name.contains("torch") {
            add([0.44, 0., 0.44], [0.56, 0.65, 0.56]);
        } else if name.ends_with("carpet") {
            add([0.; 3], [1., 0.0625, 1.]);
        } else {
            add([0.; 3], [1.; 3]);
            opaque_cube = color[3] == 255 && self.alpha[tile as usize] == Alpha::Solid;
        }
        if tile == 0 && name == "grass_block" {
            for f in &mut faces {
                if f.normal.y < 0.5 {
                    f.color = base_color("dirt");
                }
            }
        }
        // Unstripped logs have dark bark on the long sides. The selected axis
        // determines which pair of faces exposes the lighter end grain.
        if tile == 0 && name.ends_with("_log") && !name.starts_with("stripped_") {
            let axis = match prop("axis") {
                "x" => Vec3::X,
                "z" => Vec3::Z,
                _ => Vec3::Y,
            };
            for face in &mut faces {
                if face.normal.dot(axis).abs() < 0.5 {
                    for channel in &mut face.color[..3] {
                        *channel = (u16::from(*channel) * 68 / 100) as u8;
                    }
                }
            }
        }
        Model { faces, opaque_cube }
    }
}

/// Stable colors independent of Mojang textures. Dye names precede material.
pub(crate) fn base_color(name: &str) -> [u8; 4] {
    let n = name.rsplit(':').next().unwrap_or(name);
    let dyes = [
        ("light_blue", [102, 174, 217]),
        ("light_gray", [160, 161, 155]),
        ("white", [228, 226, 219]),
        ("orange", [221, 123, 43]),
        ("magenta", [183, 78, 176]),
        ("yellow", [236, 198, 55]),
        ("lime", [119, 174, 56]),
        ("pink", [214, 149, 166]),
        ("gray", [71, 75, 76]),
        ("cyan", [57, 141, 144]),
        ("purple", [140, 75, 173]),
        ("blue", [62, 82, 160]),
        ("brown", [123, 87, 61]),
        ("green", [85, 111, 53]),
        ("red", [170, 61, 55]),
        ("black", [49, 46, 53]),
    ];
    if n.contains("copper") {
        return if n.contains("oxidized") {
            [78, 153, 130, 255]
        } else if n.contains("weathered") {
            [113, 147, 119, 255]
        } else if n.contains("exposed") {
            [169, 133, 108, 255]
        } else {
            [191, 119, 83, 255]
        };
    }
    if let Some((_, [r, g, b])) = dyes
        .iter()
        .find(|(s, _)| n.strip_prefix(s).is_some_and(|x| x.starts_with('_')))
    {
        return [*r, *g, *b, if n.contains("glass") { 128 } else { 255 }];
    }
    let materials = [
        ("grass", [110, 156, 74]),
        ("leaves", [75, 139, 66]),
        ("mossy", [114, 126, 100]),
        ("moss", [98, 139, 71]),
        ("sapling", [104, 158, 74]),
        ("water", [73, 139, 206]),
        ("sand", [215, 203, 155]),
        ("glass", [171, 222, 224]),
        ("pale_oak", [205, 201, 189]),
        ("cherry", [215, 164, 168]),
        ("birch", [211, 192, 142]),
        ("dark_oak", [90, 66, 44]),
        ("spruce", [122, 91, 58]),
        ("oak", [168, 135, 86]),
        ("jungle", [164, 123, 88]),
        ("acacia", [173, 99, 68]),
        ("mangrove", [139, 73, 68]),
        ("nether_brick", [74, 46, 54]),
        ("mud_brick", [146, 107, 83]),
        ("prismarine", [105, 164, 154]),
        ("iron", [192, 192, 188]),
        ("gold", [238, 195, 66]),
        ("quartz", [226, 220, 201]),
        ("snow", [230, 241, 242]),
        ("deepslate", [87, 87, 96]),
        ("blackstone", [65, 58, 68]),
        ("stone", [139, 140, 141]),
        ("brick", [161, 96, 81]),
        ("dirt", [137, 99, 67]),
        ("obsidian", [53, 44, 67]),
        ("lava", [238, 115, 41]),
        ("torch", [209, 169, 94]),
        ("terracotta", [176, 113, 87]),
        ("poppy", [195, 65, 51]),
        ("dandelion", [241, 212, 63]),
    ];
    if let Some((_, [r, g, b])) = materials.iter().find(|(s, _)| n.contains(s)) {
        return [
            *r,
            *g,
            *b,
            if n.contains("glass") || n == "water" {
                140
            } else {
                255
            },
        ];
    }
    let h = n.bytes().fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    });
    [
        96 + (h & 63) as u8,
        86 + ((h >> 8) & 63) as u8,
        103 + ((h >> 16) & 63) as u8,
        255,
    ]
}
