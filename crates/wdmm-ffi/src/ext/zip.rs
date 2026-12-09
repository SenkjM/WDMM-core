//! Slice 6: CBZ (ZIP) parsing over remote byte ranges owned by Rust (audit item 6).
//!
//! `wdmm_zip_open(account_id, remote_path)` returns the central directory, and
//! `wdmm_zip_read_entry(handle, index)` returns one entry's bytes. Replaces
//! `lib/utils/cbz_range_zip.dart`, which built its own `Dio` and re-implemented
//! EOCD/central-directory parsing in Dart.
//!
//! The Range reader itself lives in `wdmm_jobs::range_zip` so manga scrape and
//! this FFI edge share one implementation.
//!
//! Reply contracts (`dart-cutover-slices.md` §Wave 3 Slice 6):
//!
//! ```text
//! wdmm_zip_open        {"ok":true,"handle":"1","size":N,
//!                       "entries":[{"index","name","compressed_size","uncompressed_size","method"}],
//!                       "images":[index,...]}
//! wdmm_zip_read_entry  {"ok":true,"index":n,"name":"...","bytes_b64":"..."}
//! ```
//!
//! Bytes come from `crate::read_account_range` / the account driver. A server
//! that ignores `Range` is reported as `error:range_unsupported` so the Dart
//! caller keeps its existing "cache the whole archive" fallback.
//!
//! Local archives are supported through the same reader (empty `account_id`
//! means "`remote_path` is a local file path").

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use base64::prelude::*;
use wdmm_drivers::{DriverError, WdmmVfs};
use wdmm_jobs::range_zip::{
    entries_reply, open_local, open_with_source, read_entry_bytes, CallbackSource, OpenArchive,
};

use super::{json_reply, parse_u64_arg, require_arg};
use crate::{ptr_to_str, rt, FfiString};

/// How many archives stay open; handles are evicted oldest-first because the
/// slice contract has no explicit `close` symbol.
const MAX_OPEN_ARCHIVES: usize = 4;

fn registry() -> &'static Mutex<HashMap<u64, Arc<OpenArchive>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Arc<OpenArchive>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_handle() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn register(archive: Arc<OpenArchive>) -> u64 {
    let handle = next_handle();
    let mut map = registry().lock().unwrap();
    while map.len() >= MAX_OPEN_ARCHIVES {
        match map.keys().min().copied() {
            Some(oldest) => {
                map.remove(&oldest);
            }
            None => break,
        }
    }
    map.insert(handle, archive);
    handle
}

fn take_ffi_string(value: FfiString) -> String {
    let text = unsafe { CStr::from_ptr(value.ptr) }
        .to_string_lossy()
        .into_owned();
    crate::wdmm_ffi_free_string(value);
    text
}

/// Remote file size: reuses the account entry FFI so the token-refresh path is
/// the same one every other account call takes.
fn remote_size(account_id: &str, path: &str) -> Result<u64, String> {
    let account = CString::new(account_id).map_err(|_| "invalid account_id".to_string())?;
    let remote = CString::new(path).map_err(|_| "invalid remote_path".to_string())?;
    let reply = crate::wdmm_account_get_entry(account.as_ptr(), remote.as_ptr());
    let text = take_ffi_string(reply);
    if let Some(error) = text.strip_prefix("error:") {
        return Err(error.trim().to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("entry json: {e}"))?;
    value
        .get("size")
        .and_then(serde_json::Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| "empty archive".to_string())
}

fn open_archive(account_id: &str, remote_path: &str) -> Result<Arc<OpenArchive>, String> {
    if account_id.is_empty() {
        return open_local(std::path::Path::new(remote_path)).map(Arc::new);
    }
    let size = remote_size(account_id, remote_path)?;
    let driver = crate::driver_for_account(account_id).map_err(take_ffi_string)?;
    let account_id = account_id.to_string();
    let path = remote_path.to_string();
    let source = CallbackSource::new(size, move |start, end_inclusive| {
        let want = (end_inclusive - start + 1) as usize;
        let result = rt().block_on(WdmmVfs::get_content_range(
            &*driver,
            &path,
            start,
            Some(end_inclusive),
        ));
        let data = match result {
            Ok(data) => data,
            Err(DriverError::AuthFailed) => {
                crate::read_account_range(&account_id, &path, start, Some(end_inclusive))?
            }
            Err(e) => return Err(e.to_string()),
        };
        // CallbackSource also checks len > want → range_unsupported. Pass
        // through here so AuthFailed refresh path stays consistent.
        if data.len() > want {
            return Err("range_unsupported".to_string());
        }
        Ok(data)
    });
    open_with_source(Box::new(source)).map(Arc::new)
}

/// Open a CBZ/ZIP archive and cache its central directory.
///
/// `account_id` empty means `remote_path` is a local file path (the cached-CBZ
/// path). Returns the JSON documented at the top of this module, or
/// `error:range_unsupported` when the remote ignores HTTP Range.
#[no_mangle]
pub extern "C" fn wdmm_zip_open(
    account_id: *const c_char,
    remote_path: *const c_char,
) -> FfiString {
    let account_id = ptr_to_str(account_id).unwrap_or_default();
    let remote_path = match require_arg(remote_path, "remote_path") {
        Ok(path) => path,
        Err(error) => return error,
    };
    match open_archive(account_id, remote_path) {
        Ok(archive) => {
            let handle = register(Arc::clone(&archive));
            json_reply(Ok(entries_reply(
                handle,
                archive.size,
                &archive.entries,
                &archive.images,
            )))
        }
        Err(error) => json_reply(Err(error)),
    }
}

/// Read one entry of a previously opened archive, base64-encoded.
#[no_mangle]
pub extern "C" fn wdmm_zip_read_entry(handle: *const c_char, index: *const c_char) -> FfiString {
    let handle_id = match parse_u64_arg(handle, "handle") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let index = match parse_u64_arg(index, "index") {
        Ok(value) => value as usize,
        Err(error) => return error,
    };
    let archive = match registry().lock().unwrap().get(&handle_id).cloned() {
        Some(archive) => archive,
        None => return FfiString::from("error:handle not found"),
    };
    let result = read_entry_bytes(&archive, index).map(|data| {
        serde_json::json!({
            "ok": true,
            "index": index,
            "name": archive.entries[index].name,
            "bytes_b64": BASE64_STANDARD.encode(&data),
        })
    });
    json_reply(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    use wdmm_jobs::range_zip::{
        image_indices, manga_page_sort_key, read_entry_bytes, EntryMeta, BLOCK_SIZE,
    };
    use zip::CompressionMethod;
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
    }

    #[test]
    fn image_indices_skip_directories_and_non_images() {
        let entries = sample_entries();
        let images = image_indices(&entries);
        assert_eq!(images, vec![3, 4, 5, 2, 1]);
    }

    #[test]
    fn open_reply_carries_handle_size_entries_and_images() {
        let entries = sample_entries();
        let images = vec![3, 4];
        let reply = entries_reply(42, 1234, &entries, &images);
        assert_eq!(reply["ok"], serde_json::json!(true));
        assert_eq!(reply["handle"], serde_json::json!("42"));
        assert_eq!(reply["size"], serde_json::json!(1234));
        assert_eq!(reply["images"], serde_json::json!([3, 4]));
    }

    #[test]
    fn local_zip_roundtrip_lists_and_reads_entries() {
        let path = std::env::temp_dir().join(format!(
            "wdmm_zip_slice6_{}_{}.cbz",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let file = File::create(&path).unwrap();
            let mut writer = ZipWriter::new(file);
            writer
                .add_directory("images/", SimpleFileOptions::default())
                .unwrap();
            for (name, payload) in [
                ("images/p2.png", b"two".to_vec()),
                ("images/p10.png", b"ten".to_vec()),
                ("images/p1.jpg", b"one".to_vec()),
                ("ComicInfo.xml", b"<ComicInfo><Title>t</Title></ComicInfo>".to_vec()),
            ] {
                let options = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated);
                writer.start_file(name, options).unwrap();
                writer.write_all(&payload).unwrap();
            }
            writer.finish().unwrap();
        }

        let archive = open_archive("", path.to_str().unwrap()).unwrap();
        assert!(archive.size > 0);
        assert_eq!(archive.images.len(), 3);
        let page_names: Vec<&str> = archive
            .images
            .iter()
            .map(|index| archive.entries[*index].name.as_str())
            .collect();
        assert_eq!(page_names, vec!["images/p1.jpg", "images/p2.png", "images/p10.png"]);

        let cover = archive.images[0];
        assert_eq!(read_entry_bytes(&archive, cover).unwrap(), b"one");
        let _ = std::fs::remove_file(&path);
        let _ = BLOCK_SIZE; // keep import used when only open path is tested
    }
}
