//! Admission control before Serde visits a user-supplied NBT document. In
//! particular, skipped entity tags must obey the same depth/size limits.
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

const MAX_NODES: usize = 1_000_000;
const MAX_DEPTH: usize = 48;

#[derive(Clone, Copy)]
enum Location {
    Root,
    Regions,
    Region,
    Palette,
    Words,
    Metadata,
    Preview,
    Other,
}

pub(super) struct Validated<'a> {
    pub preview: Option<&'a [u8]>,
    pub region_words: BTreeMap<&'a [u8], &'a [u8]>,
}

struct Cursor<'a, 'c> {
    rest: &'a [u8],
    nodes: usize,
    regions: usize,
    has_regions: bool,
    has_version: bool,
    has_data_version: bool,
    palette_entries: usize,
    palette_bytes: usize,
    preview: Option<&'a [u8]>,
    current_region: Option<&'a [u8]>,
    region_words: BTreeMap<&'a [u8], &'a [u8]>,
    cancel: &'c AtomicBool,
}

impl<'a> Cursor<'a, '_> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len).context("truncated NBT")?;
        self.rest = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn string(&mut self) -> Result<&'a [u8]> {
        let len = u16::from_be_bytes(self.take(2)?.try_into()?) as usize;
        self.take(len)
    }

    fn count(&mut self) -> Result<usize> {
        let len = i32::from_be_bytes(self.take(4)?.try_into()?);
        usize::try_from(len).context("negative NBT length")
    }

    fn value(&mut self, tag: u8, depth: usize, here: Location) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
        self.nodes += 1;
        ensure!(self.nodes <= MAX_NODES, "NBT tag count exceeds limit");
        if self.nodes.is_multiple_of(1024) {
            super::check_cancel(self.cancel)?;
        }
        // Enforce the expected representation before Serde could allocate
        // maps or lists from unrelated tags accepted by a generic visitor.
        match here {
            Location::Regions | Location::Region => ensure!(tag == 10, "expected region compound"),
            Location::Palette => ensure!(tag == 9, "expected palette list"),
            Location::Words => ensure!(tag == 12, "expected BlockStates long array"),
            _ => {}
        }
        match tag {
            1..=6 => {
                self.take([1, 2, 4, 8, 4, 8][tag as usize - 1])?;
            }
            7 | 11 | 12 => {
                let bytes = self.array(tag)?;
                if tag == 11 && matches!(here, Location::Preview) {
                    self.preview = Some(bytes);
                } else if tag == 12 && matches!(here, Location::Words) {
                    if let Some(name) = self.current_region {
                        self.region_words.insert(name, bytes);
                    }
                }
            }
            8 => {
                self.string()?;
            }
            9 => {
                let child = self.byte()?;
                let count = self.count()?;
                ensure!(
                    child <= 12 && (child != 0 || count == 0),
                    "invalid NBT list"
                );
                ensure!(count <= MAX_NODES - self.nodes, "NBT list exceeds limit");
                let start = self.rest.len();
                if matches!(here, Location::Palette) {
                    ensure!(
                        child == 10 && (1..=super::MAX_STATES).contains(&count),
                        "invalid block-state palette"
                    );
                    self.palette_entries += count;
                    ensure!(
                        self.palette_entries <= 131_072,
                        "aggregate palette entry limit exceeded"
                    );
                }
                for _ in 0..count {
                    self.value(child, depth + 1, Location::Other)?;
                }
                if matches!(here, Location::Palette) {
                    self.palette_bytes += start - self.rest.len();
                    ensure!(
                        self.palette_bytes <= 8 * 1024 * 1024,
                        "aggregate palette data exceeds 8 MiB"
                    );
                }
            }
            10 => loop {
                let child = self.byte()?;
                if child == 0 {
                    break;
                }
                let key = self.string()?;
                let location = match (here, key) {
                    (Location::Root, b"Regions") => {
                        ensure!(!self.has_regions, "duplicate Regions field");
                        self.has_regions = true;
                        Location::Regions
                    }
                    (Location::Root, b"Version" | b"MinecraftDataVersion") => {
                        ensure!(child == 3, "expected integer version field");
                        let version = i32::from_be_bytes(self.take(4)?.try_into()?);
                        if key == b"Version" {
                            ensure!(!self.has_version, "duplicate Version field");
                            ensure!(
                                (5..=7).contains(&version),
                                "unsupported litematic version {version}"
                            );
                            self.has_version = true;
                        } else {
                            ensure!(
                                !self.has_data_version,
                                "duplicate MinecraftDataVersion field"
                            );
                            ensure!(
                                version >= 1519,
                                "pre-flattening Minecraft block states are unsupported"
                            );
                            self.has_data_version = true;
                        }
                        continue;
                    }
                    (Location::Regions, _) => {
                        self.regions += 1;
                        ensure!(self.regions <= super::MAX_REGIONS, "too many regions");
                        ensure!(key.len() <= 1024, "region name exceeds limit");
                        self.current_region = Some(key);
                        Location::Region
                    }
                    (Location::Region, b"BlockStatePalette") => Location::Palette,
                    (Location::Region, b"BlockStates") => Location::Words,
                    (Location::Root, b"Metadata") => Location::Metadata,
                    (Location::Metadata, b"PreviewImageData") => Location::Preview,
                    _ => Location::Other,
                };
                self.value(child, depth + 1, location)?;
            },
            _ => bail!("unknown NBT tag {tag}"),
        }
        Ok(())
    }

    fn array(&mut self, tag: u8) -> Result<&'a [u8]> {
        let stride = match tag {
            7 => 1,
            11 => 4,
            _ => 8,
        };
        let count = self.count()?;
        self.take(count.checked_mul(stride).context("oversized NBT array")?)
    }
}

pub(super) fn validate<'a>(nbt: &'a [u8], cancel: &AtomicBool) -> Result<Validated<'a>> {
    let mut cursor = Cursor {
        rest: nbt,
        nodes: 0,
        regions: 0,
        has_regions: false,
        has_version: false,
        has_data_version: false,
        palette_entries: 0,
        palette_bytes: 0,
        preview: None,
        current_region: None,
        region_words: BTreeMap::new(),
        cancel,
    };
    ensure!(cursor.byte()? == 10, "expected NBT root compound");
    cursor.string()?;
    cursor.value(10, 0, Location::Root)?;
    ensure!(cursor.rest.is_empty(), "trailing NBT data");
    ensure!(
        cursor.has_regions && cursor.has_version && cursor.has_data_version,
        "missing required schematic header fields"
    );
    Ok(Validated {
        preview: cursor.preview,
        region_words: cursor.region_words,
    })
}
