//! The kitty graphics writer (kitty's graphics protocol; the spike's writer, after
//! terminal-browser's): each mark is one image, placed at its cell with the cursor
//! kept still (`C=1`), only failures answered (`q=1`), and re-sent only when it
//! changes.
//!
//! Two media. On the terminal's own host, a temporary file (`t=t`), which the
//! terminal reads and deletes; the spike measured it within half a millisecond of
//! shared memory for tiles, and shared memory needs `mmap`, which this workspace's
//! `unsafe` ban rules out. On another host (a plain `ssh`), inline zlib (`t=d,o=z`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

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

/// The largest payload chunk kitty takes in one escape.
const CHUNK: usize = 4096;

/// The first image id this program uses: "MU" in the top bytes, so ours are told
/// from another program's in the same pane.
const FIRST_ID: u32 = 0x4d55_0001;

/// Where a mark sits, in cells: its slot.
pub(crate) type Slot = (u16, u16, u16, u16);

/// The images on screen, by slot, and the files handed to the terminal.
#[derive(Debug)]
pub(crate) struct Images {
    medium: Medium,
    next_id: u32,
    shown: BTreeMap<Slot, (u32, u64)>,
    files: Vec<PathBuf>,
    seq: u64,
}

impl Images {
    /// No images yet, sent by `medium`.
    pub(crate) const fn new(medium: Medium) -> Self {
        Self {
            medium,
            next_id: FIRST_ID,
            shown: BTreeMap::new(),
            files: Vec::new(),
            seq: 0,
        }
    }

    /// Whether `slot` shows the image whose content hashes to `hash`.
    pub(crate) fn shows(&self, slot: Slot, hash: u64) -> bool {
        self.shown.get(&slot).is_some_and(|(_, h)| *h == hash)
    }

    /// Writes the escapes that show `rgba` (`w` × `h` px) at `slot`, replacing what was
    /// there.
    ///
    /// # Errors
    /// When the temporary file can't be written.
    pub(crate) fn show(
        &mut self,
        out: &mut String,
        slot: Slot,
        hash: u64,
        rgba: &[u8],
        w: u16,
        h: u16,
    ) -> std::io::Result<()> {
        let id = if let Some((id, _)) = self.shown.get(&slot) {
            *id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(FIRST_ID);
            id
        };
        // The cursor to the slot's cell, 1-based.
        let _ = write!(out, "\x1b[{};{}H", slot.1 + 1, slot.0 + 1);
        let keys = format!("a=T,f=32,s={w},v={h},i={id},p=1,C=1,q=1");
        match self.medium {
            Medium::TempFile => {
                self.seq += 1;
                let path = std::env::temp_dir().join(format!(
                    "tty-graphics-protocol-muster-ui-{}-{}.rgba",
                    std::process::id(),
                    self.seq
                ));
                std::fs::write(&path, rgba)?;
                let name = B64.encode(path.to_string_lossy().as_bytes());
                let _ = write!(out, "\x1b_G{keys},t=t;{name}\x1b\\");
                self.files.push(path);
                // The terminal deletes each file once read; the list only keeps what
                // to tidy at exit if it didn't.
                if self.files.len() > 256 {
                    self.files.drain(..128);
                }
            }
            Medium::Inline => {
                let packed = miniz_oxide::deflate::compress_to_vec_zlib(rgba, 1);
                let text = B64.encode(packed);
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
        self.shown.insert(slot, (id, hash));
        Ok(())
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
            if let Some((id, _)) = self.shown.remove(&slot) {
                let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            }
        }
    }

    /// Writes the escapes that delete every image of ours.
    pub(crate) fn clear(&mut self, out: &mut String) {
        self.retain(out, &[]);
    }

    /// Removes the files the terminal didn't take.
    pub(crate) fn tidy(&mut self) {
        for path in self.files.drain(..) {
            // Most are already gone: the terminal deletes what it reads.
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The query that asks whether the terminal speaks kitty graphics: a 1×1 image by
/// `a=q`, answered with `OK` or an error, followed by DA1, which every terminal
/// answers, so a terminal without graphics is known by DA1 arriving alone.
pub(crate) const PROBE: &str = "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c";

#[cfg(test)]
mod tests {
    use super::{Images, Medium};

    #[test]
    fn an_inline_image_is_chunked_and_the_last_chunk_ends_it() {
        let mut images = Images::new(Medium::Inline);
        let mut out = String::new();
        // Noise compresses badly, so the payload passes one chunk.
        let rgba: Vec<u8> = (0..40_000_u32)
            .map(|i| u8::try_from(i.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0))
            .collect();
        images
            .show(&mut out, (3, 4, 10, 1), 7, &rgba, 100, 100)
            .unwrap();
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
