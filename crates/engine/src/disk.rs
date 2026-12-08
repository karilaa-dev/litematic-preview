//! Cache writes are best effort. Readers validate size and checksum even in a low-IL host.
use crate::Image;
use anyhow::{ensure, Result};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    time::SystemTime,
};

const LIMIT: u64 = 128 << 20;
const MAX_FILES: usize = 256;

pub fn read(dir: &Path, key: &str, side: u32) -> Option<Image> {
    let file = File::open(dir.join(format!("{key}.rgba"))).ok()?;
    let expected = side as usize * side as usize * 4;
    if file.metadata().ok()?.len() != expected as u64 + 32 {
        return None;
    }
    let mut data = Vec::with_capacity(expected + 32);
    file.take(expected as u64 + 33)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() != expected + 32
        || blake3::hash(&data[..expected]).as_bytes() != &data[expected..]
    {
        return None;
    }
    data.truncate(expected);
    Some(Image {
        width: side,
        height: side,
        rgba: data,
    })
}

pub fn write(dir: &Path, key: &str, image: &Image) -> Result<()> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("cache.lock"))?;
    lock.try_lock_exclusive()?;
    let destination = dir.join(format!("{key}.rgba"));
    let mut entries = Vec::new();
    let mut used = 0u64;
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if !item.file_type()?.is_file() {
            continue;
        }
        // A crashed writer may have left its temporary file. No other writer holds the lock.
        if name.starts_with(".image-") {
            fs::remove_file(item.path())?;
            continue;
        }
        if name.len() != 69
            || !name.ends_with(".rgba")
            || !name.as_bytes()[..64].iter().all(u8::is_ascii_hexdigit)
        {
            continue;
        }
        let meta = item.metadata()?;
        used = used.saturating_add(meta.len());
        entries.push((
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            item.path(),
            meta.len(),
        ));
        ensure!(entries.len() <= 4096, "unexpected cache directory size");
    }
    entries.sort_unstable_by_key(|v| v.0);
    let mut count = entries.len();
    let needed = image.rgba.len() as u64 + 32;
    for (_, path, bytes) in entries {
        if count < MAX_FILES && used.saturating_add(needed) <= LIMIT {
            break;
        }
        fs::remove_file(path)?;
        used -= bytes;
        count -= 1;
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".image-")
        .tempfile_in(dir)?;
    temp.write_all(&image.rgba)?;
    temp.write_all(blake3::hash(&image.rgba).as_bytes())?;
    temp.persist(destination)?;
    Ok(())
}
