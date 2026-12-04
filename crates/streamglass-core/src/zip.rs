//! Minimal ZIP archive writer for export bundles (deflate via `flate2`, no ZIP64).
//!
//! Only what "Export all" needs: write named files into an in-memory archive that standard
//! unzip tools, Finder and Windows Explorer open. Entries larger than 4 GiB, or more than 65,535
//! entries, are rejected because the classic format cannot describe them.

use std::io::Write as _;

use flate2::Compression;
use flate2::write::DeflateEncoder;

use crate::models::CoreError;

/// Local file header signature `PK\x03\x04`.
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// Central directory header signature `PK\x01\x02`.
const CENTRAL_HEADER: u32 = 0x0201_4b50;
/// End of central directory signature `PK\x05\x06`.
const END_OF_CENTRAL: u32 = 0x0605_4b50;
/// Version needed to extract: 2.0 (deflate).
const VERSION: u16 = 20;
/// General purpose flag bit 11: file names are UTF-8.
const UTF8_NAMES: u16 = 1 << 11;
/// Compression method 8: deflate.
const DEFLATE: u16 = 8;
/// MS-DOS date 1980-01-01 00:00 (the earliest the format allows); entries carry no real time.
const DOS_DATE: u16 = (1 << 5) | 1;

struct Entry {
    name: Vec<u8>,
    crc: u32,
    compressed: u32,
    size: u32,
    offset: u32,
}

/// In-memory ZIP archive builder.
#[derive(Default)]
pub struct ZipWriter {
    out: Vec<u8>,
    entries: Vec<Entry>,
}

fn too_large() -> CoreError {
    CoreError::Validation("Export is too large for a ZIP archive".to_string())
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

impl ZipWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a file. `name` uses `/` separators and must be relative.
    pub fn add_file(&mut self, name: &str, data: &[u8]) -> Result<(), CoreError> {
        let name = name.trim_start_matches('/').as_bytes().to_vec();
        if name.is_empty() || name.len() > usize::from(u16::MAX) {
            return Err(CoreError::Validation(
                "Invalid file name in export".to_string(),
            ));
        }
        if self.entries.len() >= usize::from(u16::MAX) {
            return Err(too_large());
        }
        let size = u32::try_from(data.len()).map_err(|_| too_large())?;
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        let compressed = encoder.finish()?;
        let compressed_len = u32::try_from(compressed.len()).map_err(|_| too_large())?;
        let offset = u32::try_from(self.out.len()).map_err(|_| too_large())?;

        let out = &mut self.out;
        put_u32(out, LOCAL_HEADER);
        put_u16(out, VERSION);
        put_u16(out, UTF8_NAMES);
        put_u16(out, DEFLATE);
        put_u16(out, 0); // time
        put_u16(out, DOS_DATE);
        put_u32(out, crc.sum());
        put_u32(out, compressed_len);
        put_u32(out, size);
        put_u16(out, name.len() as u16);
        put_u16(out, 0); // extra field length
        out.extend_from_slice(&name);
        out.extend_from_slice(&compressed);
        u32::try_from(out.len()).map_err(|_| too_large())?;

        self.entries.push(Entry {
            name,
            crc: crc.sum(),
            compressed: compressed_len,
            size,
            offset,
        });
        Ok(())
    }

    /// Write the central directory and return the archive bytes.
    pub fn finish(mut self) -> Result<Vec<u8>, CoreError> {
        let directory_start = u32::try_from(self.out.len()).map_err(|_| too_large())?;
        for entry in &self.entries {
            let out = &mut self.out;
            put_u32(out, CENTRAL_HEADER);
            put_u16(out, VERSION); // made by
            put_u16(out, VERSION); // needed to extract
            put_u16(out, UTF8_NAMES);
            put_u16(out, DEFLATE);
            put_u16(out, 0); // time
            put_u16(out, DOS_DATE);
            put_u32(out, entry.crc);
            put_u32(out, entry.compressed);
            put_u32(out, entry.size);
            put_u16(out, entry.name.len() as u16);
            put_u16(out, 0); // extra field length
            put_u16(out, 0); // comment length
            put_u16(out, 0); // disk number start
            put_u16(out, 0); // internal attributes
            put_u32(out, 0); // external attributes
            put_u32(out, entry.offset);
            out.extend_from_slice(&entry.name);
        }
        let directory_size = u32::try_from(self.out.len())
            .map_err(|_| too_large())?
            .checked_sub(directory_start)
            .ok_or_else(too_large)?;
        let count = self.entries.len() as u16;
        let out = &mut self.out;
        put_u32(out, END_OF_CENTRAL);
        put_u16(out, 0); // this disk
        put_u16(out, 0); // disk with the central directory
        put_u16(out, count);
        put_u16(out, count);
        put_u32(out, directory_size);
        put_u32(out, directory_start);
        put_u16(out, 0); // comment length
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::DeflateDecoder;

    use super::*;

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    #[test]
    fn writes_a_readable_archive() {
        let mut zip = ZipWriter::new();
        zip.add_file("a/request.json", br#"{"ok":true}"#).unwrap();
        zip.add_file("b.txt", b"").unwrap();
        let bytes = zip.finish().unwrap();

        // End of central directory: two entries.
        let eocd = bytes.len() - 22;
        assert_eq!(u32_at(&bytes, eocd), END_OF_CENTRAL);
        assert_eq!(u16_at(&bytes, eocd + 10), 2);
        let directory = u32_at(&bytes, eocd + 16) as usize;
        assert_eq!(u32_at(&bytes, directory), CENTRAL_HEADER);

        // First local entry round-trips through deflate with the stored CRC.
        assert_eq!(u32_at(&bytes, 0), LOCAL_HEADER);
        let name_len = u16_at(&bytes, 26) as usize;
        assert_eq!(&bytes[30..30 + name_len], b"a/request.json");
        let compressed = u32_at(&bytes, 18) as usize;
        let data_start = 30 + name_len;
        let mut text = String::new();
        DeflateDecoder::new(&bytes[data_start..data_start + compressed])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, r#"{"ok":true}"#);
        let mut crc = flate2::Crc::new();
        crc.update(text.as_bytes());
        assert_eq!(u32_at(&bytes, 14), crc.sum());
    }

    #[test]
    fn rejects_empty_names() {
        assert!(ZipWriter::new().add_file("/", b"x").is_err());
    }
}
