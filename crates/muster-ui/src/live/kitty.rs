//! The kitty graphics writer (kitty's graphics protocol; the spike's writer, after
//! terminal-browser's): each mark is one image, placed at its cell with the cursor
//! kept still (`C=1`), only failures answered (`q=1`), and re-sent only when it
//! changes. terminal-browser's copyright and MIT licence are in `NOTICE`.
//!
//! Two media. On the terminal's own host, a temporary file (`t=t`), which the
//! terminal reads and deletes; the spike measured it within half a millisecond of
//! shared memory for tiles, and shared memory needs `mmap`, which this workspace's
//! `unsafe` ban rules out. On another host (a plain `ssh`), inline zlib (`t=d,o=z`).

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::BuildHasher as _;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

/// How image bytes reach the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    /// A temporary file the terminal deletes after reading.
    TempFile,
    /// Inline, zlib-compressed and base64-encoded, in chunks.
    Inline,
}

impl Medium {
    /// Its name in the trace.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::TempFile => "temp-file",
            Self::Inline => "inline",
        }
    }
}

/// The largest payload chunk kitty takes in one escape.
const CHUNK: usize = 4096;

/// The first image id this program uses: "MU" in the top bytes, so ours are told
/// from another program's in the same pane.
pub(crate) const FIRST_ID: u32 = 0x4d55_0001;

/// An image's bytes as they go to the terminal.
#[derive(Debug)]
pub(crate) enum Packed {
    /// In the temporary file at this path.
    File(PathBuf),
    /// Compressed and base64-encoded.
    Inline(String),
}

impl Packed {
    /// The medium it was packed for.
    pub(crate) const fn medium(&self) -> Medium {
        match self {
            Self::File(_) => Medium::TempFile,
            Self::Inline(_) => Medium::Inline,
        }
    }
}

/// Where a mark sits, in cells: its slot.
pub(crate) type Slot = (u16, u16, u16, u16);

/// The most temporary files remembered: past it the older half is removed, in case the
/// terminal didn't take them. More than a pane can hold escapes for unread (some hundred
/// bytes each, in buffers of some 64 KiB) with a whole frame's images besides, so one
/// still to be read is kept.
const MOST_FILES: usize = 1024;

/// What makes a temporary file's name one no other user can guess, so none can take it
/// first in a shared /tmp: std's hasher keys are random per process.
static SALT: LazyLock<u64> = LazyLock::new(|| RandomState::new().hash_one(std::process::id()));

/// The next temporary file's number.
static SEQ: AtomicU64 = AtomicU64::new(1);

/// The temporary files handed to the terminal and perhaps not yet taken by it. Shared
/// with the forced exit, which runs no destructor.
#[derive(Debug, Clone)]
pub(crate) struct Files(Arc<Mutex<Option<Vec<PathBuf>>>>);

impl Default for Files {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Vec::new()))))
    }
}

impl Files {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<PathBuf>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes `bytes` to a new file at `path` and remembers it. The lock is held over
    /// both, so no file is made that [`Files::remove_all`] can miss.
    fn create(&self, path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
        let mut files = self.lock();
        let Some(files) = files.as_mut() else {
            return Err(std::io::Error::other("the view is ending"));
        };
        write_new(&path, bytes)?;
        files.push(path);
        // The terminal deletes each file once it has read it; one that doesn't must not
        // pile them up.
        if files.len() > MOST_FILES {
            remove(files.drain(..MOST_FILES / 2));
        }
        Ok(())
    }

    /// Packs `rgba` for `medium`: compressed, or written to a new temporary file.
    ///
    /// # Errors
    /// When the file can't be written.
    pub(crate) fn pack(&self, medium: Medium, rgba: &[u8]) -> std::io::Result<Packed> {
        match medium {
            Medium::TempFile => {
                let path = std::env::temp_dir().join(format!(
                    "tty-graphics-protocol-muster-ui-{}-{:016x}-{}.rgba",
                    std::process::id(),
                    *SALT,
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                self.create(path.clone(), rgba)?;
                Ok(Packed::File(path))
            }
            Medium::Inline => {
                let packed = miniz_oxide::deflate::compress_to_vec_zlib(rgba, 1);
                Ok(Packed::Inline(B64.encode(packed)))
            }
        }
    }

    /// Removes the file of an image the terminal was never told of.
    pub(crate) fn discard(&self, packed: Packed) {
        if let Packed::File(path) = packed {
            if let Some(files) = self.lock().as_mut() {
                files.retain(|kept| *kept != path);
            }
            remove([path]);
        }
    }

    /// Holds up every file, as a busy disk does, until it is dropped.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> impl Drop + '_ {
        self.lock()
    }

    /// The files remembered.
    #[cfg(test)]
    pub(crate) fn held(&self) -> Vec<PathBuf> {
        self.lock().clone().unwrap_or_default()
    }

    /// Removes them for the last time: none is made after this.
    pub(crate) fn remove_all(&self) {
        if let Some(files) = self.lock().take() {
            remove(files);
        }
    }
}

fn remove(paths: impl IntoIterator<Item = PathBuf>) {
    for path in paths {
        // Most are already gone: the terminal deletes what it reads.
        let _ = std::fs::remove_file(path);
    }
}

/// An image on screen.
#[derive(Debug, Clone, Copy)]
struct Shown {
    id: u32,
    /// The hash of what it was drawn from.
    hash: u64,
    /// The hash of its pixels.
    pixels: u64,
}

/// The images on screen, by slot, and the files handed to the terminal.
#[derive(Debug)]
pub(crate) struct Images {
    medium: Medium,
    /// The first id sent by `medium`: a refusal of an older id answers an image sent
    /// by the medium before.
    since: u32,
    next_id: u32,
    shown: BTreeMap<Slot, Shown>,
    files: Files,
}

impl Images {
    /// No images yet, sent by `medium`, their temporary files kept in `files`.
    pub(crate) const fn new(medium: Medium, files: Files) -> Self {
        Self {
            medium,
            since: FIRST_ID,
            next_id: FIRST_ID,
            shown: BTreeMap::new(),
            files,
        }
    }

    /// How images are sent now.
    pub(crate) const fn medium(&self) -> Medium {
        self.medium
    }

    /// Sends later images by `medium`. Its first frame must be drawn in full, which
    /// deletes every image shown, so each is sent again under a new id.
    pub(crate) fn switch(&mut self, medium: Medium) {
        self.medium = medium;
        self.since = self.next_id;
    }

    /// Whether image `id` was sent by the medium in use, rather than one before it.
    pub(crate) const fn sent_now(&self, id: u32) -> bool {
        id >= self.since
    }

    /// Whether `slot` shows the image whose content hashes to `hash`.
    pub(crate) fn shows(&self, slot: Slot, hash: u64) -> bool {
        self.shown.get(&slot).is_some_and(|s| s.hash == hash)
    }

    /// The hash of the pixels `slot` shows, if it shows an image.
    pub(crate) fn pixels(&self, slot: Slot) -> Option<u64> {
        self.shown.get(&slot).map(|s| s.pixels)
    }

    /// Notes that the pixels `slot` shows are also those of the content that hashes to
    /// `hash`.
    pub(crate) fn same(&mut self, slot: Slot, hash: u64) {
        if let Some(shown) = self.shown.get_mut(&slot) {
            shown.hash = hash;
        }
    }

    /// Writes the escapes that show `image` (`w` × `h` px, its pixels hashing to `pixels`)
    /// at `slot`, replacing what was there.
    pub(crate) fn show(
        &mut self,
        out: &mut String,
        slot: Slot,
        (hash, pixels): (u64, u64),
        image: &Packed,
        (w, h): (u16, u16),
    ) {
        let id = if let Some(shown) = self.shown.get(&slot) {
            shown.id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(FIRST_ID);
            id
        };
        // The cursor to the slot's cell, 1-based.
        let _ = write!(out, "\x1b[{};{}H", slot.1 + 1, slot.0 + 1);
        let keys = format!("a=T,f=32,s={w},v={h},i={id},p=1,C=1,q=1");
        match image {
            Packed::File(path) => {
                let name = B64.encode(path.to_string_lossy().as_bytes());
                let _ = write!(out, "\x1b_G{keys},t=t;{name}\x1b\\");
            }
            Packed::Inline(text) => {
                let chunks: Vec<&str> = text
                    .as_bytes()
                    .chunks(CHUNK)
                    .map(|c| std::str::from_utf8(c).unwrap_or_default())
                    .collect();
                let last = chunks.len().saturating_sub(1);
                for (i, chunk) in chunks.iter().enumerate() {
                    let more = u8::from(i < last);
                    if i == 0 {
                        let _ = write!(out, "\x1b_G{keys},t=d,o=z,m={more};{chunk}\x1b\\");
                    } else {
                        let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
                    }
                }
            }
        }
        self.shown.insert(slot, Shown { id, hash, pixels });
    }

    /// Writes the escapes that delete every image not in `keep`.
    pub(crate) fn retain(&mut self, out: &mut String, keep: &[Slot]) {
        let gone: Vec<Slot> = self
            .shown
            .keys()
            .filter(|s| !keep.contains(s))
            .copied()
            .collect();
        for slot in gone {
            if let Some(Shown { id, .. }) = self.shown.remove(&slot) {
                let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            }
        }
    }

    /// Writes the escapes that delete every image of ours.
    pub(crate) fn clear(&mut self, out: &mut String) {
        self.retain(out, &[]);
    }
}

impl Drop for Images {
    /// The files go on every way out, a panic or an error included, not only a quit; and
    /// none is made after, by a painter still at work.
    fn drop(&mut self) {
        self.files.remove_all();
    }
}

/// Writes `bytes` to a new file at `path`, readable by this user alone. A file or a
/// link already there is an error, never followed or overwritten.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

/// The query that asks whether the terminal speaks kitty graphics: a 1×1 image by
/// `a=q`, answered with `OK` or an error, followed by DA1, which every terminal
/// answers, so a terminal without graphics is known by DA1 arriving alone.
pub(crate) const PROBE: &str = "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c";

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::{Files, Images, Medium, write_new};

    /// Shows a small image, by the medium in use.
    fn show(images: &mut Images, out: &mut String) {
        let packed = images.files.pack(images.medium, &[0; 16]).unwrap();
        images.show(out, (0, 0, 1, 1), (1, 1), &packed, (2, 2));
    }

    #[test]
    fn a_temporary_image_is_private_and_never_follows_a_link() {
        let dir = std::env::temp_dir().join(format!("muster-ui-kitty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("victim");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.join("planted");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_new(&link, b"rgba").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        let fresh = dir.join("fresh.rgba");
        let _ = std::fs::remove_file(&fresh);
        write_new(&fresh, b"rgba").unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropping_the_images_removes_the_files_the_terminal_left() {
        let mut images = Images::new(Medium::TempFile, Files::default());
        let mut out = String::new();
        show(&mut images, &mut out);
        let path = images.files.lock().as_ref().unwrap()[0].clone();
        assert!(path.exists());
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("tty-graphics-protocol-muster-ui-"),
            "{name}"
        );
        drop(images);
        assert!(!path.exists());
    }

    /// The cap is 1024: that many files are kept for a terminal that is behind, and one
    /// more removes the older half.
    #[test]
    fn up_to_1024_files_are_kept_and_one_more_removes_the_older_half() {
        let dir = tempfile::tempdir().unwrap();
        let count = || std::fs::read_dir(dir.path()).unwrap().count();
        let files = Files::default();
        let create = |n: usize| files.create(dir.path().join(n.to_string()), b"x").unwrap();
        (0..1024).for_each(create);
        assert_eq!(count(), 1024, "one of them may still be read");
        create(1024);
        assert_eq!(count(), 513);
        assert!(!dir.path().join("511").exists() && dir.path().join("512").exists());
    }

    #[test]
    fn files_a_terminal_never_takes_dont_pile_up_and_none_is_made_after_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let count = || std::fs::read_dir(dir.path()).unwrap().count();
        let files = Files::default();
        for n in 0..3000 {
            files.create(dir.path().join(n.to_string()), b"x").unwrap();
        }
        assert!(count() <= super::MOST_FILES, "{}", count());
        assert!(dir.path().join("2999").exists());
        files.remove_all();
        assert_eq!(count(), 0);
        assert!(files.create(dir.path().join("late"), b"x").is_err());
        assert_eq!(count(), 0);
    }

    #[test]
    fn after_a_switch_new_ids_are_told_from_the_old_mediums() {
        let mut images = Images::new(Medium::TempFile, Files::default());
        let mut out = String::new();
        show(&mut images, &mut out);
        let old = super::FIRST_ID;
        assert!(images.sent_now(old));
        images.switch(Medium::Inline);
        images.clear(&mut out);
        assert!(!images.sent_now(old));
        let mut out = String::new();
        show(&mut images, &mut out);
        assert!(out.contains(&format!("i={}", old + 1)), "{out}");
        assert!(out.contains(",t=d,o=z,"), "{out}");
        assert!(images.sent_now(old + 1));
    }

    #[test]
    fn an_inline_image_is_chunked_and_the_last_chunk_ends_it() {
        let mut images = Images::new(Medium::Inline, Files::default());
        let mut out = String::new();
        // Noise compresses badly, so the payload passes one chunk.
        let rgba: Vec<u8> = (0..40_000_u32)
            .map(|i| u8::try_from(i.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0))
            .collect();
        let packed = images.files.pack(Medium::Inline, &rgba).unwrap();
        images.show(&mut out, (3, 4, 10, 1), (7, 7), &packed, (100, 100));
        assert!(out.starts_with("\x1b[5;4H\x1b_Ga=T,f=32,s=100,v=100,i="));
        assert!(out.contains(",t=d,o=z,m=1;"));
        assert!(out.ends_with("\x1b_Gm=0;") || out.contains("\x1b_Gm=0;"));
        assert!(images.shows((3, 4, 10, 1), 7));
        let mut out = String::new();
        images.retain(&mut out, &[]);
        assert!(out.starts_with("\x1b_Ga=d,d=I,i="));
        assert!(!images.shows((3, 4, 10, 1), 7));
    }
}
