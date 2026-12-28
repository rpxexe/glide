//! The sending side of a drag or file copy: which files were offered, and serving their bytes.

use crate::net::Request;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CHUNK: u32 = 1 << 20;
/// FILEDESCRIPTORW stores the relative path in a 260-character buffer.
const MAX_REL: usize = 259;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// Path relative to the drop folder, separated by backslashes.
    pub rel: String,
    pub size: u64,
    pub mtime: u64,
    pub dir: bool,
}

struct Offer {
    roots: Vec<PathBuf>,
    /// Filled by the first List request; Read may only name an index in here.
    files: Vec<(Entry, PathBuf)>,
}

// shortcut: offers stay for the life of the process (a few paths each), prune if that ever shows up.
static OFFERS: Mutex<BTreeMap<u64, Offer>> = Mutex::new(BTreeMap::new());

/// Only the newest image is kept, since a newer one replaces it on the clipboard anyway.
static IMAGE: Mutex<(u64, Vec<u8>)> = Mutex::new((0, Vec::new()));

/// When file contents last came or went.
static MOVED: Mutex<Option<Instant>> = Mutex::new(None);

pub fn moved() {
    *MOVED.lock().unwrap() = Some(Instant::now());
}

pub fn moved_within(time: Duration) -> bool {
    MOVED.lock().unwrap().is_some_and(|t| t.elapsed() < time)
}

pub fn offer_image(data: Vec<u8>) -> u64 {
    let id = crate::random_u64();
    *IMAGE.lock().unwrap() = (id, data);
    id
}

pub fn image(id: u64, offset: usize, most: usize) -> io::Result<Vec<u8>> {
    let image = IMAGE.lock().unwrap();
    let rest = (image.0 == id).then(|| image.1.get(offset..)).flatten();
    let rest = rest.ok_or_else(|| err("image was replaced".into()))?;
    Ok(rest[..rest.len().min(most)].to_vec())
}

pub fn roots(id: u64) -> Vec<PathBuf> {
    OFFERS.lock().unwrap().get(&id).map(|o| o.roots.clone()).unwrap_or_default()
}

pub fn offer(roots: Vec<PathBuf>) -> u64 {
    let id = crate::random_u64();
    OFFERS.lock().unwrap().insert(id, Offer { roots, files: Vec::new() });
    id
}

fn err(text: String) -> io::Error {
    io::Error::new(io::ErrorKind::Other, text)
}

fn walk(path: &Path, rel: String, out: &mut Vec<(Entry, PathBuf)>) -> io::Result<()> {
    let context = |e: io::Error| err(format!("{}: {e}", path.display()));
    let link = fs::symlink_metadata(path).map_err(context)?;
    if link.is_symlink() && fs::metadata(path).map_err(context)?.is_dir() {
        crate::log!("skipping linked folder {}", path.display());
        return Ok(());
    }
    if !is_safe(&rel) {
        return Err(err(format!("{rel}: name or path length not transferable")));
    }
    let meta = fs::metadata(path).map_err(context)?;
    let dir = meta.is_dir();
    let size = if dir { 0 } else { meta.len() };
    out.push((Entry { rel: rel.clone(), size, mtime: meta.last_write_time(), dir }, path.to_path_buf()));
    if dir {
        for child in fs::read_dir(path).map_err(context)? {
            let child = child.map_err(context)?;
            let name = child.file_name().into_string().map_err(|n| err(format!("{n:?}: name is not valid Unicode")))?;
            walk(&child.path(), format!("{rel}\\{name}"), out)?;
        }
    }
    Ok(())
}

/// Answers requests from the peer. Only files the user dragged or copied are reachable.
pub fn handler() -> impl FnMut(Request) -> io::Result<Vec<u8>> {
    let mut open: Option<((u64, u32), File)> = None;
    move |request| {
        moved();
        match request {
            Request::List { drag } => {
                let roots = OFFERS.lock().unwrap().get(&drag).map(|o| o.roots.clone());
                let mut found = Vec::new();
                for root in roots.ok_or_else(|| err("unknown drag".into()))? {
                    let name = root.file_name().and_then(|n| n.to_str());
                    let name = name.ok_or_else(|| err(format!("{}: cannot be dragged", root.display())))?.to_string();
                    walk(&root, name, &mut found)?;
                }
                let entries: Vec<&Entry> = found.iter().map(|(entry, _)| entry).collect();
                let reply = postcard::to_stdvec(&entries).map_err(|e| err(e.to_string()));
                if let Some(offer) = OFFERS.lock().unwrap().get_mut(&drag) {
                    offer.files = found;
                }
                reply
            }
            Request::Image { id, offset } => image(id, offset as usize, CHUNK as usize),
            Request::Read { drag, index, offset, len } => {
                let id = (drag, index);
                if open.as_ref().map(|o| o.0) != Some(id) {
                    let path = OFFERS.lock().unwrap().get(&drag).and_then(|o| o.files.get(index as usize).cloned());
                    let (entry, path) = path.ok_or_else(|| err("file was not offered".into()))?;
                    let file = File::open(&path).map_err(|e| err(format!("{}: {e}", path.display())))?;
                    // The peer sized its copy from the list, so a file edited since would arrive cut short.
                    let meta = file.metadata()?;
                    if (meta.len(), meta.last_write_time()) != (entry.size, entry.mtime) {
                        return Err(err(format!("{}: changed since it was listed, copy it again", path.display())));
                    }
                    open = Some((id, file));
                }
                let file = &open.as_ref().unwrap().1;
                let mut data = vec![0u8; len.min(CHUNK) as usize];
                let mut filled = 0;
                while filled < data.len() {
                    match file.seek_read(&mut data[filled..], offset + filled as u64)? {
                        0 => break,
                        n => filled += n,
                    }
                }
                data.truncate(filled);
                Ok(data)
            }
        }
    }
}

/// Rejects anything that could land outside the drop folder or in an alternate data stream.
pub fn is_safe(rel: &str) -> bool {
    rel.encode_utf16().count() <= MAX_REL
        && rel.split('\\').all(|part| {
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| c < ' ' || "<>:\"/|?*".contains(c))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_are_rejected() {
        for good in ["a.txt", "dir\\ünï 1.txt", ".gitignore"] {
            assert!(is_safe(good), "{good}");
        }
        let long = "x".repeat(260);
        for bad in ["", "..", "a\\..\\b", "\\a", "C:\\a", "a/b", "a:stream", "a\\", "a.", "a\0b", long.as_str()] {
            assert!(!is_safe(bad), "{bad}");
        }
    }

    #[test]
    fn files_edited_after_listing_are_refused() {
        let path = std::env::temp_dir().join(format!("glide-edit-{:x}", crate::random_u64()));
        fs::write(&path, "old").unwrap();
        let mut serve = handler();
        let id = offer(vec![path.clone()]);
        serve(Request::List { drag: id }).unwrap();
        fs::write(&path, "new and longer").unwrap();
        let reply = serve(Request::Read { drag: id, index: 0, offset: 0, len: 3 });
        fs::remove_file(&path).unwrap();
        assert!(reply.unwrap_err().to_string().contains("changed"));
    }

    #[test]
    fn only_offered_files_are_served() {
        let mut serve = handler();
        assert!(serve(Request::List { drag: 1 }).is_err());
        let id = offer(vec![PathBuf::from("Cargo.toml")]);
        assert!(serve(Request::Read { drag: id, index: 0, offset: 0, len: 9 }).is_err());
        serve(Request::List { drag: id }).unwrap();
        assert_eq!(serve(Request::Read { drag: id, index: 0, offset: 0, len: 9 }).unwrap(), b"[package]");
        assert!(serve(Request::Read { drag: id, index: 1, offset: 0, len: 9 }).is_err());
    }
}
