use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;

use axum::body::Bytes;

const CHUNK: usize = 1024 * 1024;
const VERSION: u16 = 45;
/// Sizes follow the data, and names are UTF-8.
const FLAGS: u16 = 0x0808;

pub struct ZipEntry {
    pub name: String,
    pub path: PathBuf,
    pub modified: jiff::civil::DateTime,
}

struct Written {
    crc: u32,
    size: u64,
    offset: u64,
}

fn dos_time(dt: jiff::civil::DateTime) -> [u8; 4] {
    if dt.year() < 1980 {
        return [0, 0, 0x21, 0];
    }
    let time = ((dt.hour() as u16) << 11) | ((dt.minute() as u16) << 5) | (dt.second() as u16 / 2);
    let date = ((dt.year() as u16 - 1980) << 9) | ((dt.month() as u16) << 5) | dt.day() as u16;
    let ([a, b], [c, d]) = (time.to_le_bytes(), date.to_le_bytes());
    [a, b, c, d]
}

/// Writes an uncompressed ZIP64 archive without knowing its length up front.
pub fn write_zip(
    entries: &[ZipEntry],
    send: &mut dyn FnMut(Bytes) -> io::Result<()>,
) -> io::Result<()> {
    let mut offset = 0u64;
    let mut emit = |data: Vec<u8>| -> io::Result<()> {
        offset += data.len() as u64;
        send(Bytes::from(data))
    };
    let mut central = Vec::new();
    let mut position = 0u64;
    for entry in entries {
        let name = entry.name.as_bytes();
        let mut file = File::open(&entry.path)?;

        let mut header = Vec::new();
        header.extend(0x0403_4b50u32.to_le_bytes());
        for v in [VERSION, FLAGS, 0] {
            header.extend(v.to_le_bytes());
        }
        header.extend(dos_time(entry.modified));
        header.extend(0u32.to_le_bytes());
        header.extend([0xff; 8]);
        header.extend((name.len() as u16).to_le_bytes());
        header.extend(20u16.to_le_bytes());
        header.extend(name);
        header.extend(1u16.to_le_bytes());
        header.extend(16u16.to_le_bytes());
        header.extend([0; 16]);

        let mut written = Written {
            crc: 0,
            size: 0,
            offset: position,
        };
        position += header.len() as u64;
        emit(header)?;

        let mut crc = crc32fast::Hasher::new();
        loop {
            let mut chunk = Vec::with_capacity(CHUNK);
            if file.by_ref().take(CHUNK as u64).read_to_end(&mut chunk)? == 0 {
                break;
            }
            crc.update(&chunk);
            written.size += chunk.len() as u64;
            emit(chunk)?;
        }
        written.crc = crc.finalize();

        let mut descriptor = Vec::new();
        descriptor.extend(0x0807_4b50u32.to_le_bytes());
        descriptor.extend(written.crc.to_le_bytes());
        descriptor.extend(written.size.to_le_bytes());
        descriptor.extend(written.size.to_le_bytes());
        position += written.size + descriptor.len() as u64;
        emit(descriptor)?;

        central.extend(0x0201_4b50u32.to_le_bytes());
        for v in [VERSION, VERSION, FLAGS, 0] {
            central.extend(v.to_le_bytes());
        }
        central.extend(dos_time(entry.modified));
        central.extend(written.crc.to_le_bytes());
        central.extend([0xff; 8]);
        central.extend((name.len() as u16).to_le_bytes());
        central.extend(28u16.to_le_bytes());
        central.extend([0; 10]);
        central.extend([0xff; 4]);
        central.extend(name);
        central.extend(1u16.to_le_bytes());
        central.extend(24u16.to_le_bytes());
        for v in [written.size, written.size, written.offset] {
            central.extend(v.to_le_bytes());
        }
    }

    let central_size = central.len() as u64;
    let count = entries.len() as u64;
    central.extend(0x0606_4b50u32.to_le_bytes());
    central.extend(44u64.to_le_bytes());
    central.extend(VERSION.to_le_bytes());
    central.extend(VERSION.to_le_bytes());
    central.extend([0; 8]);
    for v in [count, count, central_size, position] {
        central.extend(v.to_le_bytes());
    }
    central.extend(0x0706_4b50u32.to_le_bytes());
    central.extend(0u32.to_le_bytes());
    central.extend((position + central_size).to_le_bytes());
    central.extend(1u32.to_le_bytes());
    central.extend(0x0605_4b50u32.to_le_bytes());
    central.extend([0; 4]);
    central.extend([0xff; 12]);
    central.extend(0u16.to_le_bytes());
    emit(central)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_name_every_entry_and_fail_on_missing_files() {
        let dir =
            std::env::temp_dir().join(format!("frigate-zip-{}", crate::api::auth::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp4");
        std::fs::write(&path, b"hello").unwrap();
        let entry = |path: PathBuf| ZipEntry {
            name: "a.mp4".to_string(),
            path,
            modified: jiff::civil::date(2026, 12, 24).at(10, 30, 0, 0),
        };
        let mut out = Vec::new();
        write_zip(&[entry(path)], &mut |c| {
            out.extend_from_slice(&c);
            Ok(())
        })
        .unwrap();
        assert!(out.starts_with(b"PK\x03\x04"));
        let data = 30 + 5 + 20;
        assert_eq!(&out[data..data + 5], b"hello");
        assert_eq!(
            &out[data + 9..data + 13],
            crc32fast::hash(b"hello").to_le_bytes()
        );
        let central = data + 5 + 24;
        assert!(out[central..].starts_with(b"PK\x01\x02"));
        assert!(write_zip(&[entry(dir.join("gone.mp4"))], &mut |_| Ok(())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
