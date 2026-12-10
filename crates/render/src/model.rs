use crate::assets::{Alpha, Assets};
use glam::{Mat3, Vec3};
use litematic_core::BlockState;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Deserialize)]
pub(crate) struct RawModel {
    pub parent: Option<String>,
    #[serde(default)]
    pub textures: BTreeMap<String, TextureRef>,
    pub elements: Option<Vec<RawElement>>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum TextureRef {
    Name(String),
    Sprite {
        sprite: String,
        #[serde(default)]
        force_translucent: bool,
    },
}

#[derive(Deserialize)]
pub(crate) struct RawElement {
    pub from: [f64; 3],
    pub to: [f64; 3],
    pub rotation: Option<RawRotation>,
    #[serde(default)]
    pub faces: RawFaces,
}

#[derive(Deserialize)]
pub(crate) struct RawRotation {
    pub origin: [f64; 3],
    pub axis: Option<String>,
    pub angle: Option<f32>,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub z: f32,
    #[serde(default)]
    pub rescale: bool,
}

#[derive(Default, Deserialize)]
pub(crate) struct RawFaces {
    pub south: Option<RawFace>,
    pub north: Option<RawFace>,
    pub east: Option<RawFace>,
    pub west: Option<RawFace>,
    pub up: Option<RawFace>,
    pub down: Option<RawFace>,
}

#[derive(Deserialize)]
pub(crate) struct RawFace {
    pub texture: String,
    pub uv: Option<[f64; 4]>,
    #[serde(default)]
    pub rotation: u64,
    pub cullface: Option<String>,
    pub tintindex: Option<i64>,
}

#[derive(Deserialize)]
struct BlockStateDoc {
    variants: Option<BTreeMap<String, VariantApply>>,
    multipart: Option<Vec<MultipartPart>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum VariantApply {
    One(VariantItem),
    Many(Vec<VariantItem>),
}

impl VariantApply {
    fn first(&self) -> Option<&VariantItem> {
        match self {
            Self::One(item) => Some(item),
            Self::Many(items) => items.first(),
        }
    }
}

#[derive(Deserialize)]
struct VariantItem {
    model: String,
    #[serde(default)]
    x: i64,
    #[serde(default)]
    y: i64,
    #[serde(default)]
    z: i64,
    #[serde(default)]
    uvlock: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WhenValue {
    Str(String),
    List(Vec<BTreeMap<String, WhenValue>>),
    Ignore(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct MultipartPart {
    when: Option<BTreeMap<String, WhenValue>>,
    apply: VariantApply,
}

#[derive(Clone)]
pub(crate) struct Face {
    pub points: [Vec3; 4],
    pub normal: Vec3,
    pub cull: Option<[i32; 3]>,
    pub uv: [[f32; 2]; 4],
    pub tile: u16,
    pub force_translucent: bool,
    pub color: [u8; 4],
}

#[derive(Clone)]
pub(crate) struct Model {
    pub faces: Vec<Face>,
    pub opaque_cube: bool,
    pub full_cube: bool,
    pub within_unit_cube: bool,
}

/// Technical blocks the game never draws in the world.
const INVISIBLE_BLOCKS: [&str; 7] = [
    "minecraft:air",
    "minecraft:cave_air",
    "minecraft:void_air",
    "minecraft:structure_void",
    "minecraft:barrier",
    "minecraft:light",
    "minecraft:moving_piston",
];

pub(crate) fn is_invisible(name: &str) -> bool {
    INVISIBLE_BLOCKS.contains(&name)
}

impl Model {
    /// A model with nothing to draw that never hides its neighbours.
    fn empty() -> Self {
        Self {
            faces: Vec::new(),
            opaque_cube: false,
            full_cube: false,
            within_unit_cube: true,
        }
    }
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

fn matches_condition(obj: &BTreeMap<String, WhenValue>, state: &BlockState, level: u8) -> bool {
    if level > 16 {
        return false;
    }
    obj.iter().all(|(prop, val)| match (prop.as_str(), val) {
        ("OR", WhenValue::List(ops)) => ops.iter().any(|o| matches_condition(o, state, level + 1)),
        ("AND", WhenValue::List(ops)) => ops.iter().all(|o| matches_condition(o, state, level + 1)),
        ("OR" | "AND", _) => false,
        (_, WhenValue::Str(s)) => state.properties.get(prop).is_some_and(|actual| {
            let (invert, s) = s
                .strip_prefix('!')
                .map_or((false, s.as_str()), |x| (true, x));
            s.split('|').any(|x| x == actual) ^ invert
        }),
        (_, WhenValue::List(_) | WhenValue::Ignore(_)) => false,
    })
}

fn check_vec3(a: [f64; 3]) -> Option<Vec3> {
    let p = Vec3::new(a[0] as f32, a[1] as f32, a[2] as f32);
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
            force_translucent: false,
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
    fn raw_model(&self, id: &str) -> Option<Arc<RawModel>> {
        {
            let cache = self.raw_models.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(id) {
                return entry.clone();
            }
        }
        let parsed = self
            .model_json(id)
            .and_then(|json| serde_json::from_str::<RawModel>(json).ok())
            .map(Arc::new);
        let mut cache = self.raw_models.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() < 4096 {
            cache.insert(id.to_owned(), parsed.clone());
        }
        parsed
    }

    fn resolve_resource(&self, state: &BlockState) -> Option<Model> {
        if is_invisible(&state.name) {
            return Some(Model::empty());
        }
        let state_raw = self.state_json(&state.name)?;
        let doc: BlockStateDoc = serde_json::from_str(state_raw).ok()?;
        let mut instances: Vec<&VariantItem> = Vec::new();
        if let Some(variants) = &doc.variants {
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
            instances.push(val.first()?);
        }
        if let Some(parts) = &doc.multipart {
            for p in parts {
                if p.when
                    .as_ref()
                    .is_none_or(|w| matches_condition(w, state, 0))
                {
                    instances.push(p.apply.first()?);
                }
            }
        }
        let mut faces = Vec::new();
        let mut opaque_cube = false;
        let mut full_cube = false;
        let mut within_unit_cube = true;
        let mut explicitly_empty = false;
        for item in instances.into_iter().take(64) {
            if item.x % 90 != 0 || item.y % 90 != 0 || item.z % 90 != 0 {
                return None;
            }
            let angle = |deg: i64| -(deg % 360) as f32 * std::f32::consts::PI / 180.;
            let turn = Mat3::from_rotation_z(angle(item.z))
                * Mat3::from_rotation_y(angle(item.y))
                * Mat3::from_rotation_x(angle(item.x));
            let mut id = namespace(&item.model);
            let mut textures = BTreeMap::new();
            let mut elements_owner: Option<Arc<RawModel>> = None;
            let mut parents = BTreeSet::new();
            loop {
                if parents.len() >= 32 || !parents.insert(id.clone()) {
                    return None;
                }
                let model = self.raw_model(&id)?;
                for (k, val) in &model.textures {
                    textures.entry(k.clone()).or_insert_with(|| val.clone());
                }
                if elements_owner.is_none() && model.elements.is_some() {
                    elements_owner = Some(model.clone());
                }
                if let Some(p) = &model.parent {
                    id = namespace(p);
                } else {
                    break;
                }
            }
            let elements_owner = elements_owner?;
            let elements = elements_owner.elements.as_ref()?;
            explicitly_empty |= elements.is_empty();
            for el in elements {
                let lo = check_vec3(el.from)?;
                let hi = check_vec3(el.to)?;
                let mut origin = Vec3::ZERO;
                let mut rotation = Mat3::IDENTITY;
                let mut rescale = Vec3::ONE;
                if let Some(r) = &el.rotation {
                    origin = check_vec3(r.origin)?;
                    if let Some(axis) = &r.axis {
                        let a = r.angle?.to_radians();
                        if !a.is_finite() {
                            return None;
                        }
                        let axis = match axis.as_str() {
                            "x" => Vec3::X,
                            "y" => Vec3::Y,
                            "z" => Vec3::Z,
                            _ => return None,
                        };
                        rotation = Mat3::from_axis_angle(axis, a);
                        if r.rescale {
                            let k = a.cos().abs().recip();
                            if !k.is_finite() || k > 4. {
                                return None;
                            }
                            rescale = axis + (Vec3::ONE - axis) * k;
                        }
                    } else {
                        rotation = Mat3::from_rotation_z(r.z.to_radians())
                            * Mat3::from_rotation_y(r.y.to_radians())
                            * Mat3::from_rotation_x(r.x.to_radians());
                        if !rotation.is_finite() {
                            return None;
                        }
                    }
                }
                let face_opts = [
                    &el.faces.south,
                    &el.faces.north,
                    &el.faces.east,
                    &el.faces.west,
                    &el.faces.up,
                    &el.faces.down,
                ];
                let mut all_opaque = true;
                for (i, ((_, n), f_opt)) in DIRS.iter().zip(face_opts).enumerate() {
                    let Some(f) = f_opt else {
                        all_opaque = false;
                        continue;
                    };
                    if faces.len() >= 384 {
                        return None;
                    }
                    let mut tex = f.texture.as_str();
                    let mut force_translucent = false;
                    for _ in 0..32 {
                        // Vanilla heavy_core names its texture variable without '#'.
                        let key = tex.strip_prefix('#').or_else(|| {
                            (!tex.contains([':', '/']) && textures.contains_key(tex)).then_some(tex)
                        });
                        if let Some(key) = key {
                            tex = match textures.get(key)? {
                                TextureRef::Name(name) => name,
                                TextureRef::Sprite {
                                    sprite,
                                    force_translucent: flag,
                                } => {
                                    force_translucent |= flag;
                                    sprite
                                }
                            };
                        } else {
                            break;
                        }
                    }
                    let tile = self.tile_id(&namespace(tex)).unwrap_or(0);
                    let color = if tile == 0 {
                        base_color(&state.name)
                    } else if f.tintindex.is_some_and(|x| x >= 0) {
                        tint(state)
                    } else {
                        [255; 4]
                    };
                    all_opaque &= !force_translucent
                        && self.alpha_of(tile) == Alpha::Solid
                        && color[3] == 255;
                    let rect = if let Some(a) = f.uv {
                        let mut uv = [0.; 4];
                        for (dst, val) in uv.iter_mut().zip(a) {
                            *dst = val as f32;
                            if !dst.is_finite() {
                                return None;
                            }
                        }
                        uv
                    } else {
                        implicit_uv(lo, hi, i)
                    };
                    let mut uv = uv_rect(rect);
                    uv.rotate_left(((f.rotation / 90) % 4) as usize);
                    if item.uvlock {
                        uv = uv.map(|p| locked_uv(i, turn, p));
                    }
                    let points = corners(lo, hi, i).map(|p| {
                        (turn * ((rotation * (p - origin)) * rescale + origin - Vec3::splat(8.))
                            + Vec3::splat(8.))
                            / 16.
                    });
                    for p in &points {
                        if p.x < -1e-4
                            || p.x > 1.0001
                            || p.y < -1e-4
                            || p.y > 1.0001
                            || p.z < -1e-4
                            || p.z > 1.0001
                        {
                            within_unit_cube = false;
                        }
                    }
                    let cull = f
                        .cullface
                        .as_deref()
                        .and_then(|s| DIRS.iter().find(|d| d.0 == s))
                        .map(|(_, d)| (turn * v(*d)).round().as_ivec3().to_array());
                    faces.push(Face {
                        points,
                        normal: turn * rotation * v(*n),
                        cull,
                        uv,
                        tile,
                        force_translucent,
                        color,
                    });
                }
                let is_full =
                    lo == Vec3::ZERO && hi == Vec3::splat(16.) && rotation == Mat3::IDENTITY;
                full_cube |= is_full;
                opaque_cube |= is_full && all_opaque;
            }
        }
        if faces.is_empty() {
            // `"elements": []` deliberately draws nothing.
            return explicitly_empty.then(Model::empty);
        }
        Some(Model {
            faces,
            opaque_cube,
            full_cube,
            within_unit_cube,
        })
    }

    pub fn unit_cube(&self, state: &BlockState) -> Model {
        let mut faces = Vec::new();
        let color = base_color(&state.name);
        cube(Vec3::ZERO, Vec3::ONE, color, 0, &mut faces);
        Model {
            faces,
            opaque_cube: color[3] == 255,
            full_cube: true,
            within_unit_cube: true,
        }
    }

    pub fn model(&self, state: &BlockState) -> Arc<Model> {
        {
            let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(m) = models.get(state) {
                return m.clone();
            }
        }
        let model = Arc::new(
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
            let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
            models.put(state.clone(), model.clone());
        }
        model
    }

    pub fn fallback_model(&self, state: &BlockState) -> Model {
        if is_invisible(&state.name) {
            return Model::empty();
        }
        let name = state.name.split(':').next_back().unwrap_or(&state.name);
        let tile = self
            .tile_id(&format!(
                "{}:block/{name}",
                state.name.split(':').next().unwrap_or("minecraft")
            ))
            .unwrap_or(0);
        let color = if tile == 0 {
            base_color(name)
        } else {
            [255; 4]
        };
        let mut faces = Vec::new();
        let mut add = |a: [f32; 3], b: [f32; 3]| cube(a.into(), b.into(), color, tile, &mut faces);
        let mut opaque_cube = false;
        let mut full_cube = false;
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
            full_cube = true;
            opaque_cube = color[3] == 255 && self.alpha_of(tile) == Alpha::Solid;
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
        Model {
            faces,
            opaque_cube,
            full_cube,
            within_unit_cube: true,
        }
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
        ("calcite", [223, 224, 220]),
        ("ice", [146, 184, 252]),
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
            if n.contains("glass") || matches!(n, "water" | "ice" | "frosted_ice" | "brittle_ice") {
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
