//! Range ZIP reader shared by manga scrape and the FFI `wdmm_zip_*` edge.
//!
//! Ported from `wdmm-ffi/src/ext/zip.rs`: a `Read + Seek` adapter over local
//! files or remote byte ranges, with a small block cache, so the `zip` crate
//! can walk the central directory without pulling the whole archive.
//!
//! Jobs use [`VfsByteSource`] (async VFS via the ingest-style mpsc bridge).
//! FFI wraps the same types with its own account driver source.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use zip::{CompressionMethod, ZipArchive};

use crate::cbz::{self, ComicInfo, IMAGE_EXTENSIONS};

/// Block size used for the remote/local range cache.
pub const BLOCK_SIZE: u64 = 64 * 1024;
/// How many blocks stay cached per open archive (≈4 MiB).
pub const MAX_CACHED_BLOCKS: usize = 64;
/// Refuse to materialise absurdly large entries into memory.
pub const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// Byte provider behind [`RangeReader`]: a local file or a remote account file.
pub trait ByteSource: Send {
    /// Total length of the underlying file.
    fn size(&self) -> u64;
    /// Read `[start, end)` — callers never ask beyond [`ByteSource::size`].
    fn read_at(&mut self, start: u64, end: u64) -> Result<Vec<u8>, String>;
}

/// Local cached archive.
pub struct LocalSource {
    file: File,
    size: u64,
}

impl LocalSource {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("open local: {e}"))?;
        let size = file
            .metadata()
            .map_err(|e| format!("local stat: {e}"))?
            .len();
        Ok(Self { file, size })
    }
}

impl ByteSource for LocalSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        self.file
            .seek(SeekFrom::Start(start))
            .map_err(|e| format!("local seek: {e}"))?;
        let want = (end - start) as usize;
        let mut buf = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            match self.file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) => return Err(format!("local read: {e}")),
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }
}

/// In-memory [`ByteSource`] for unit tests.
pub struct MemorySource {
    pub data: Vec<u8>,
}

impl ByteSource for MemorySource {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&mut self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let start = start as usize;
        let end = (end as usize).min(self.data.len());
        if start >= end {
            return Ok(Vec::new());
        }
        Ok(self.data[start..end].to_vec())
    }
}

/// Remote archive read through a sync range callback (VFS or FFI driver).
///
/// When the server answers with more bytes than requested, returns
/// `range_unsupported` so callers can fall back to a whole-archive path.
pub struct CallbackSource<F>
where
    F: FnMut(u64, u64) -> Result<Vec<u8>, String> + Send,
{
    size: u64,
    fetch: F,
}

impl<F> CallbackSource<F>
where
    F: FnMut(u64, u64) -> Result<Vec<u8>, String> + Send,
{
    /// `fetch(start, end_inclusive) -> bytes`.
    pub fn new(size: u64, fetch: F) -> Self {
        Self { size, fetch }
    }
}

impl<F> ByteSource for CallbackSource<F>
where
    F: FnMut(u64, u64) -> Result<Vec<u8>, String> + Send,
{
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let want = (end - start) as usize;
        let end_inclusive = end.saturating_sub(1);
        let data = (self.fetch)(start, end_inclusive)?;
        if data.len() > want {
            return Err("range_unsupported".to_string());
        }
        if data.len() != want {
            return Err(format!("range_short: {} of {} bytes", data.len(), want));
        }
        Ok(data)
    }
}

/// `Read + Seek` adapter over a [`ByteSource`] with a block cache.
pub struct RangeReader {
    source: Box<dyn ByteSource>,
    pos: u64,
    size: u64,
    blocks: HashMap<u64, Vec<u8>>,
    /// Insertion order of cached blocks, oldest first.
    order: Vec<u64>,
}

impl RangeReader {
    pub fn new(source: Box<dyn ByteSource>) -> Self {
        let size = source.size();
        Self {
            source,
            pos: 0,
            size,
            blocks: HashMap::new(),
            order: Vec::new(),
        }
    }

    fn ensure_block(&mut self, index: u64) -> io::Result<()> {
        if self.blocks.contains_key(&index) {
            return Ok(());
        }
        let start = index * BLOCK_SIZE;
        if start >= self.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "zip block past end of file",
            ));
        }
        let end = (start + BLOCK_SIZE).min(self.size);
        let data = self
            .source
            .read_at(start, end)
            .map_err(io::Error::other)?;
        if data.len() as u64 != end - start {
            return Err(io::Error::other(format!(
                "zip block short: {} of {} bytes",
                data.len(),
                end - start
            )));
        }
        if self.blocks.len() >= MAX_CACHED_BLOCKS && !self.order.is_empty() {
            let oldest = self.order.remove(0);
            self.blocks.remove(&oldest);
        }
        self.blocks.insert(index, data);
        self.order.push(index);
        Ok(())
    }

    fn cached(&self, index: u64) -> &[u8] {
        self.blocks
            .get(&index)
            .map(|block| block.as_slice())
            .unwrap_or(&[])
    }
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        let want = (self.size - self.pos).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < want {
            let abs = self.pos + done as u64;
            let index = abs / BLOCK_SIZE;
            self.ensure_block(index)?;
            let offset = (abs % BLOCK_SIZE) as usize;
            let block = self.cached(index);
            let n = (want - done).min(block.len().saturating_sub(offset));
            if n == 0 {
                break;
            }
            buf[done..done + n].copy_from_slice(&block[offset..offset + n]);
            done += n;
        }
        self.pos += done as u64;
        Ok(done)
    }
}

impl Seek for RangeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::End(offset) => self.size as i64 + offset,
            SeekFrom::Current(offset) => self.pos as i64 + offset,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zip seek before start",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// One central-directory entry.
#[derive(Clone, Debug)]
pub struct EntryMeta {
    pub index: usize,
    pub name: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub method: u16,
    pub is_dir: bool,
}

impl EntryMeta {
    pub fn as_value(&self) -> serde_json::Value {
        serde_json::json!({
            "index": self.index,
            "name": self.name,
            "compressed_size": self.compressed_size,
            "uncompressed_size": self.uncompressed_size,
            "method": self.method,
        })
    }
}

/// An archive kept open so `read_entry` can reuse the central directory.
pub struct OpenArchive {
    pub size: u64,
    pub entries: Vec<EntryMeta>,
    /// Indices into `entries`, in comic-page order.
    pub images: Vec<usize>,
    archive: Mutex<ZipArchive<RangeReader>>,
}

/// Natural page key (same rule as Dart `mangaPageSortKey` / [`cbz::page_sort_key`]).
pub fn manga_page_sort_key(name: &str) -> String {
    cbz::page_sort_key(name)
}

fn extension_of(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext.to_lowercase(),
        _ => String::new(),
    }
}

fn is_image_entry(entry: &EntryMeta) -> bool {
    if entry.is_dir {
        return false;
    }
    IMAGE_EXTENSIONS.contains(&extension_of(&entry.name).as_str())
}

/// Zip compression method number (0 = store, 8 = deflate, 99 = other).
pub fn compression_code(method: CompressionMethod) -> u16 {
    if method == CompressionMethod::Stored {
        0
    } else if method == CompressionMethod::Deflated {
        8
    } else {
        99
    }
}

/// Comic pages among `entries`, in natural page order.
pub fn image_indices(entries: &[EntryMeta]) -> Vec<usize> {
    let mut images: Vec<usize> = entries
        .iter()
        .filter(|entry| is_image_entry(entry))
        .map(|entry| entry.index)
        .collect();
    images.sort_by(|a, b| {
        manga_page_sort_key(&entries[*a].name)
            .cmp(&manga_page_sort_key(&entries[*b].name))
            .then_with(|| a.cmp(b))
    });
    images
}

/// Read the central directory and pick out the comic pages.
pub fn list_entries(archive: &ZipArchive<RangeReader>) -> (Vec<EntryMeta>, Vec<usize>) {
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        match archive.by_index_data(index) {
            Ok(file) => {
                let raw_name = file.name_raw();
                let name = String::from_utf8_lossy(raw_name)
                    .into_owned()
                    .replace('\\', "/");
                let is_dir = file.is_dir() || name.ends_with('/');
                entries.push(EntryMeta {
                    index,
                    name,
                    compressed_size: file.compressed_size(),
                    uncompressed_size: file.size(),
                    method: compression_code(file.compression()),
                    is_dir,
                });
            }
            Err(_) => entries.push(EntryMeta {
                index,
                name: String::new(),
                compressed_size: 0,
                uncompressed_size: 0,
                method: 99,
                is_dir: true,
            }),
        }
    }
    let images = image_indices(&entries);
    (entries, images)
}

/// Open a ZIP/CBZ from any [`ByteSource`]. Probes `[0,1)` first when size ≥ 1
/// so a non-ranging server fails cheaply with `range_unsupported`.
pub fn open_with_source(mut source: Box<dyn ByteSource>) -> Result<OpenArchive, String> {
    let size = source.size();
    if size < 22 {
        return Err("zip too small".to_string());
    }
    if size >= 1 {
        source.read_at(0, 1)?;
    }
    let reader = RangeReader::new(source);
    let archive = ZipArchive::new(reader).map_err(|e| format!("zip: {e}"))?;
    let (entries, images) = list_entries(&archive);
    Ok(OpenArchive {
        size,
        entries,
        images,
        archive: Mutex::new(archive),
    })
}

/// Open a local archive path.
pub fn open_local(path: &Path) -> Result<OpenArchive, String> {
    open_with_source(Box::new(LocalSource::open(path)?))
}

/// Decompress one entry.
pub fn read_entry_bytes(archive: &OpenArchive, index: usize) -> Result<Vec<u8>, String> {
    let meta = archive
        .entries
        .get(index)
        .ok_or_else(|| "index out of range".to_string())?;
    if meta.uncompressed_size > MAX_ENTRY_BYTES {
        return Err("entry too large".to_string());
    }
    let mut zip = archive.archive.lock().unwrap();
    let mut file = zip
        .by_index(index)
        .map_err(|e| format!("zip entry: {e}"))?;
    let mut data = Vec::with_capacity(meta.uncompressed_size as usize);
    io::copy(&mut file, &mut data).map_err(|e| format!("zip entry read: {e}"))?;
    Ok(data)
}

/// Parsed scrape payload: ComicInfo, image entry names, optional cover bytes.
#[derive(Debug, Clone)]
pub struct ScrapeParse {
    pub comic_info: Option<ComicInfo>,
    pub image_names: Vec<String>,
    pub cover: Option<Vec<u8>>,
}

/// Extract scrape fields from an already-opened archive.
pub fn scrape_from_archive(archive: &OpenArchive) -> Result<ScrapeParse, String> {
    let comic_info = archive
        .entries
        .iter()
        .find(|e| {
            let base = cbz::entry_basename(&e.name);
            base.eq_ignore_ascii_case(cbz::COMIC_INFO_ENTRY)
        })
        .and_then(|e| read_entry_bytes(archive, e.index).ok())
        .and_then(|bytes| cbz::parse_comic_info(&String::from_utf8_lossy(&bytes)));

    let image_names: Vec<String> = archive
        .images
        .iter()
        .filter_map(|i| archive.entries.get(*i).map(|e| e.name.clone()))
        .collect();

    let cover = archive
        .images
        .first()
        .and_then(|i| read_entry_bytes(archive, *i).ok())
        .filter(|bytes| !bytes.is_empty());

    Ok(ScrapeParse {
        comic_info,
        image_names,
        cover,
    })
}

/// Open + scrape from a [`ByteSource`] in one shot.
pub fn scrape_from_source(source: Box<dyn ByteSource>) -> Result<ScrapeParse, String> {
    let archive = open_with_source(source)?;
    scrape_from_archive(&archive)
}

/// Open + scrape a local file.
pub fn scrape_from_local(path: &Path) -> Result<ScrapeParse, String> {
    scrape_from_source(Box::new(LocalSource::open(path)?))
}

/// JSON reply shape used by `wdmm_zip_open`.
pub fn entries_reply(
    handle: u64,
    size: u64,
    entries: &[EntryMeta],
    images: &[usize],
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "handle": handle.to_string(),
        "size": size,
        "entries": entries.iter().map(EntryMeta::as_value).collect::<Vec<_>>(),
        "images": images,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn sample_entries() -> Vec<EntryMeta> {
        let mut entries = Vec::new();
        for (index, name) in [
            (0, "OEBPS/Images/"),
            (1, "OEBPS/Images/page10.png"),
            (2, "OEBPS/Images/page2.png"),
            (3, "OEBPS/Images/Cover.PNG"),
            (4, "OEBPS/Images/p1-a1.jpg"),
            (5, "OEBPS/Images/P2-A2.jpg"),
            (6, "ComicInfo.xml"),
            (7, "OEBPS/Images/notes.txt"),
        ] {
            entries.push(EntryMeta {
                index,
                name: name.to_string(),
                compressed_size: 10,
                uncompressed_size: 20,
                method: 8,
                is_dir: name.ends_with('/'),
            });
        }
        entries
    }

    #[test]
    fn manga_page_sort_key_pads_every_digit_run() {
        assert_eq!(manga_page_sort_key("p1.png"), "p00000001.png");
        assert_eq!(manga_page_sort_key("P12.png"), "p00000012.png");
        assert_eq!(
            manga_page_sort_key("vol2/ch1/p3.jpg"),
            "vol00000002/ch00000001/p00000003.jpg"
        );
        assert_eq!(manga_page_sort_key("p123456789.png"), "p123456789.png");
    }

    #[test]
    fn image_indices_skip_directories_and_non_images() {
        let entries = sample_entries();
        let images = image_indices(&entries);
        assert_eq!(images, vec![3, 4, 5, 2, 1]);
    }

    #[test]
    fn range_reader_serves_seeks_across_block_boundaries() {
        let total = (BLOCK_SIZE * 3 + 17) as usize;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let mut reader = RangeReader::new(Box::new(MemorySource {
            data: data.clone(),
        }));
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), total as u64);

        let mut tail = [0u8; 22];
        reader.seek(SeekFrom::End(-22)).unwrap();
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(&tail[..], &data[total - 22..]);

        let mut straddle = [0u8; 40];
        reader.seek(SeekFrom::Start(BLOCK_SIZE - 20)).unwrap();
        reader.read_exact(&mut straddle).unwrap();
        let start = (BLOCK_SIZE - 20) as usize;
        assert_eq!(&straddle[..], &data[start..start + 40]);
    }

    #[test]
    fn local_zip_scrape_lists_comicinfo_and_cover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.cbz");
        {
            let file = File::create(&path).unwrap();
            let mut writer = ZipWriter::new(file);
            writer
                .add_directory("images/", SimpleFileOptions::default())
                .unwrap();
            for (name, payload) in [
                ("images/p2.png", b"two".as_slice()),
                ("images/p10.png", b"ten".as_slice()),
                ("images/p1.jpg", b"one".as_slice()),
                (
                    "ComicInfo.xml",
                    b"<ComicInfo><Title>t</Title><Writer>w</Writer></ComicInfo>".as_slice(),
                ),
            ] {
                let options =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                writer.start_file(name, options).unwrap();
                writer.write_all(payload).unwrap();
            }
            writer.finish().unwrap();
        }

        let parsed = scrape_from_local(&path).unwrap();
        assert_eq!(
            parsed.image_names,
            vec![
                "images/p1.jpg".to_string(),
                "images/p2.png".to_string(),
                "images/p10.png".to_string()
            ]
        );
        assert_eq!(parsed.cover.as_deref(), Some(b"one".as_slice()));
        let info = parsed.comic_info.expect("comic info");
        assert_eq!(info.title.as_deref(), Some("t"));
        assert_eq!(info.writer.as_deref(), Some("w"));
    }

    #[test]
    fn callback_source_detects_range_unsupported() {
        let data = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let mut source = CallbackSource::new(data.len() as u64, move |_start, _end| {
            Ok(data.clone()) // whole file every time
        });
        let err = source.read_at(0, 1).unwrap_err();
        assert_eq!(err, "range_unsupported");
    }
}
