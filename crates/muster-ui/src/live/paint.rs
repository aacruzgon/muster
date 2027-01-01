//! The marks' images, made on a thread of their own: their pixels drawn, then packed for
//! the terminal, which for a temporary file means a file written for each.
//!
//! A screen has some fifty of them, all new after a switch. On a disk others keep busy
//! their files take a few tenths of a second, and the loop, which answers the keys, must
//! not wait for a disk (GitHub #824).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use super::kitty::{Files, Medium, Packed, Slot};
use crate::graphic::{self, CellSize, Graphic};
use crate::theme::{Rgb, Theme};

/// An image: where it goes, and the hash of what it shows.
pub(crate) type Key = (Slot, u64);

/// One image to make.
#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub(crate) key: Key,
    pub(crate) graphic: Graphic,
    pub(crate) bg: Rgb,
    pub(crate) theme: Theme,
    /// Its size in pixels.
    pub(crate) size: (u16, u16),
    pub(crate) cell: CellSize,
    pub(crate) medium: Medium,
    /// The hash of the pixels its slot shows and keeps until this is placed, if any: if
    /// they come out the same, nothing is packed or sent.
    pub(crate) shown: Option<u64>,
}

impl Job {
    const fn wants(&self) -> Wants {
        Wants {
            medium: self.medium,
            shown: self.shown,
        }
    }
}

/// What an image must be to serve a [`Job`], beside its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wants {
    medium: Medium,
    shown: Option<u64>,
}

/// An image made, ready to be placed.
#[derive(Debug)]
pub(crate) struct Image {
    /// Its bytes for the terminal; none when its slot shows these very pixels.
    pub(crate) packed: Option<Packed>,
    /// The hash of its pixels.
    pub(crate) pixels: u64,
    /// Its size in pixels.
    pub(crate) size: (u16, u16),
    /// How long its pixels took; nothing when they were kept from before.
    pub(crate) render: Duration,
    /// How long packing them took.
    pub(crate) pack: Duration,
}

impl Image {
    /// Whether it is what is wanted: packed for that medium, or not packed because its
    /// slot shows its pixels, which it must still do.
    fn serves(&self, wants: Wants) -> bool {
        match &self.packed {
            Some(packed) => packed.medium() == wants.medium,
            None => wants.shown == Some(self.pixels),
        }
    }
}

/// What the thread sends back for one [`Job`].
#[derive(Debug)]
struct Done {
    key: Key,
    image: io::Result<Image>,
}

/// The loop's end: what the frame on screen still wants, and what is made of it.
#[derive(Debug)]
pub(crate) struct Painter {
    files: Files,
    /// The thread's two ends, once there has been an image to make.
    thread: Option<(Sender<Batch>, Receiver<Done>)>,
    /// What is being made.
    making: HashMap<Key, Wants>,
    /// Since when there has been something being made.
    since: Instant,
    ready: HashMap<Key, Image>,
    /// Made and never placed: the thread removes their files, since that waits for the
    /// one being written.
    unused: Vec<Packed>,
}

/// What the thread is asked: the images to make, and those never placed.
#[derive(Debug, Default)]
struct Batch {
    jobs: Vec<Job>,
    unused: Vec<Packed>,
}

impl Painter {
    /// No images yet; their temporary files are kept in `files`.
    pub(crate) fn new(files: Files) -> Self {
        Self {
            files,
            thread: None,
            making: HashMap::new(),
            since: Instant::now(),
            ready: HashMap::new(),
            unused: Vec::new(),
        }
    }

    /// Asks for `jobs`, and for nothing else any more: what was asked for before and isn't
    /// among them is given up, begun or not.
    pub(crate) fn want(&mut self, jobs: Vec<Job>) {
        let wanted: HashMap<Key, Wants> = jobs.iter().map(|j| (j.key, j.wants())).collect();
        let (kept, gone): (HashMap<_, _>, HashMap<_, _>) = std::mem::take(&mut self.ready)
            .into_iter()
            .partition(|(key, image)| wanted.get(key).is_some_and(|w| image.serves(*w)));
        self.ready = kept;
        self.unused
            .extend(gone.into_values().filter_map(|i| i.packed));
        let missing: Vec<Job> = jobs
            .into_iter()
            .filter(|j| !self.ready.contains_key(&j.key))
            .collect();
        let making: HashMap<Key, Wants> = missing.iter().map(|j| (j.key, j.wants())).collect();
        // The same as it is at already: it goes on, rather than from the first again.
        if making == self.making {
            return;
        }
        self.making = making;
        self.since = Instant::now();
        let files = &self.files;
        let (ask, _) = self.thread.get_or_insert_with(|| start(files.clone()));
        // The thread is gone only after a panic, which `collect` reports.
        let _ = ask.send(Batch {
            jobs: missing,
            unused: std::mem::take(&mut self.unused),
        });
    }

    /// Whether an image asked for isn't placed yet.
    pub(crate) fn busy(&self) -> bool {
        !self.making.is_empty() || !self.ready.is_empty()
    }

    /// Since when images have been in the making, when some are.
    pub(crate) fn since(&self) -> Option<Instant> {
        self.busy().then_some(self.since)
    }

    /// As if what is being made was asked for this moment, and no time passes after: a test of
    /// what waits for the images then waits for them alone.
    #[cfg(test)]
    pub(crate) fn hold(&mut self) {
        self.since = Instant::now() + Duration::from_secs(3_600);
    }

    /// Takes in what has been made, waiting until `until` for all of it.
    ///
    /// # Errors
    /// When a temporary file can't be written, or the thread is gone.
    pub(crate) fn collect(&mut self, until: Instant) -> io::Result<()> {
        while !self.making.is_empty() {
            let Some((_, done)) = &self.thread else {
                break;
            };
            let next = match done.try_recv() {
                Err(TryRecvError::Empty) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    done.recv_timeout(left)
                }
                Ok(next) => Ok(next),
                Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
            };
            let Done { key, image } = match next {
                Ok(next) => next,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the thread that makes the images ended"));
                }
            };
            let image = image?;
            if self.making.get(&key).is_some_and(|w| image.serves(*w)) {
                self.making.remove(&key);
                self.ready.insert(key, image);
            } else {
                // Of a frame no longer shown.
                self.unused.extend(image.packed);
            }
        }
        Ok(())
    }

    /// The images made and not taken yet.
    pub(crate) fn take(&mut self) -> Vec<(Key, Image)> {
        let mut all: Vec<_> = std::mem::take(&mut self.ready).into_iter().collect();
        // In reading order, as the marks are.
        all.sort_by_key(|((slot, hash), _)| (slot.1, slot.0, *hash));
        all
    }
}

/// Starts the thread. It makes the newest batch asked for, leaving an older one where it
/// is, and ends with the [`Painter`].
fn start(files: Files) -> (Sender<Batch>, Receiver<Done>) {
    let (ask, asked) = mpsc::channel::<Batch>();
    let (tx, done) = mpsc::channel();
    thread::spawn(move || {
        // The pixels of this batch and the one before: an image that only moved (a
        // resize, a highlight that came and went) isn't drawn again.
        let mut pixels: HashMap<u64, Pixels> = HashMap::new();
        let mut before: HashSet<u64> = HashSet::new();
        while let Ok(mut batch) = asked.recv() {
            let mut at = 0;
            loop {
                let mut unused = std::mem::take(&mut batch.unused);
                while let Ok(newer) = asked.try_recv() {
                    (batch, at) = (newer, 0);
                    unused.append(&mut batch.unused);
                }
                for packed in unused {
                    files.discard(packed);
                }
                let Some(job) = batch.jobs.get(at) else {
                    break;
                };
                at += 1;
                let image = make(job, &mut pixels, &files);
                let made = Done {
                    key: job.key,
                    image,
                };
                if let Err(unsent) = tx.send(made) {
                    if let Ok(Image {
                        packed: Some(packed),
                        ..
                    }) = unsent.0.image
                    {
                        files.discard(packed);
                    }
                    return;
                }
            }
            let used: HashSet<u64> = batch.jobs.iter().map(|j| j.key.1).collect();
            pixels.retain(|hash, _| used.contains(hash) || before.contains(hash));
            before = used;
        }
    });
    (ask, done)
}

/// An image's pixels and their hash.
struct Pixels {
    rgba: Vec<u8>,
    hash: u64,
}

impl Pixels {
    fn draw(job: &Job) -> Self {
        let (w, h) = job.size;
        let rgba = graphic::render(job.theme, &job.graphic, job.bg, w, h, job.cell);
        let mut hasher = DefaultHasher::new();
        (job.size, &rgba).hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            rgba,
        }
    }
}

fn make(job: &Job, pixels: &mut HashMap<u64, Pixels>, files: &Files) -> io::Result<Image> {
    let began = Instant::now();
    let drawn = pixels.entry(job.key.1).or_insert_with(|| Pixels::draw(job));
    let rendered = Instant::now();
    let packed = if job.shown == Some(drawn.hash) {
        None
    } else {
        Some(files.pack(job.medium, &drawn.rgba)?)
    };
    Ok(Image {
        packed,
        pixels: drawn.hash,
        size: job.size,
        render: rendered.duration_since(began),
        pack: rendered.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Job, Painter};
    use crate::graphic::{CellSize, Graphic, Tone};
    use crate::live::kitty::{Files, Medium, Packed};
    use crate::theme::{Ink, Mode, Theme};

    fn job(x: u16, hash: u64, medium: Medium) -> Job {
        let theme = Theme::new(Mode::Dark);
        Job {
            key: ((x, 0, 2, 1), hash),
            graphic: Graphic::Lease {
                left: 0.5,
                tone: Tone::Calm,
                assumed: false,
            },
            bg: theme.rgb(Ink::Pane),
            theme,
            size: (28, 28),
            cell: CellSize::RETINA,
            medium,
            shown: None,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    fn file(packed: Option<&Packed>) -> std::path::PathBuf {
        match packed {
            Some(Packed::File(path)) => path.clone(),
            Some(Packed::Inline(_)) | None => panic!("not a file"),
        }
    }

    #[test]
    fn what_is_asked_for_is_made_once_and_taken_in_reading_order() {
        let mut painter = Painter::new(Files::default());
        assert!(!painter.busy());
        painter.want(vec![job(4, 1, Medium::Inline), job(0, 1, Medium::Inline)]);
        assert!(painter.since().is_some());
        painter.collect(soon()).expect("made");
        let made: Vec<_> = painter.take().into_iter().map(|(key, _)| key).collect();
        assert_eq!(made, [((0, 0, 2, 1), 1), ((4, 0, 2, 1), 1)]);
        assert!(!painter.busy());
        painter.collect(soon()).expect("nothing to wait for");
    }

    #[test]
    fn a_frame_no_longer_shown_leaves_no_image_and_no_file() {
        let files = Files::default();
        let mut painter = Painter::new(files.clone());
        painter.want(vec![job(0, 1, Medium::TempFile)]);
        painter.collect(soon()).expect("made");
        let first = files.held().remove(0);
        assert!(first.exists());
        // Made, then given up before it was placed; and one given up in the making.
        painter.want(vec![job(0, 2, Medium::TempFile)]);
        painter.want(vec![job(0, 3, Medium::TempFile)]);
        painter.collect(soon()).expect("made");
        let made = painter.take();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].0.1, 3);
        let kept = file(made[0].1.packed.as_ref());
        assert!(kept.exists());
        // The one given up last goes with the next that is asked for.
        painter.want(vec![job(0, 4, Medium::Inline)]);
        painter.collect(soon()).expect("made");
        assert_eq!(files.held(), std::slice::from_ref(&kept));
        assert!(!first.exists(), "its file is left on the disk");
        files.remove_all();
        assert!(!kept.exists());
    }

    #[test]
    fn an_image_made_for_the_medium_before_is_not_placed() {
        // Taken in already when the medium changes, or made and still to be taken in.
        for taken_in in [true, false] {
            let files = Files::default();
            let mut painter = Painter::new(files.clone());
            painter.want(vec![job(0, 1, Medium::TempFile)]);
            let end = soon();
            while files.held().is_empty() {
                assert!(Instant::now() < end, "never made");
                std::thread::sleep(Duration::from_millis(1));
            }
            if taken_in {
                painter.collect(soon()).expect("made");
            }
            painter.want(vec![job(0, 1, Medium::Inline)]);
            painter.collect(soon()).expect("made");
            let made = painter.take();
            assert_eq!(made.len(), 1);
            assert!(
                matches!(made[0].1.packed, Some(Packed::Inline(_))),
                "{taken_in}"
            );
            files.remove_all();
        }
    }

    /// Pixels the slot shows already are neither packed nor sent, but only while it shows
    /// them: once it doesn't, the same content is made again in full.
    #[test]
    fn pixels_already_shown_are_not_packed_unless_they_are_gone_by_then() {
        let files = Files::default();
        let mut painter = Painter::new(files.clone());
        painter.want(vec![job(0, 1, Medium::TempFile)]);
        painter.collect(soon()).expect("made");
        let first = painter.take().remove(0).1;
        assert!(first.packed.is_some());
        // Another content, by its hash, that comes out the same.
        let again = |shown| Job {
            shown,
            ..job(0, 2, Medium::TempFile)
        };
        painter.want(vec![again(Some(first.pixels))]);
        painter.collect(soon()).expect("made");
        assert_eq!(files.held().len(), 1, "a file was written for it");
        painter.want(vec![again(None)]);
        painter.collect(soon()).expect("made");
        let made = painter.take();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].1.pixels, first.pixels);
        assert!(made[0].1.packed.is_some(), "its slot is left empty");
        painter.want(vec![again(Some(first.pixels))]);
        painter.collect(soon()).expect("made");
        assert!(painter.take().remove(0).1.packed.is_none());
        files.remove_all();
    }

    #[test]
    fn a_file_that_cant_be_written_is_an_error() {
        let files = Files::default();
        files.remove_all();
        let mut painter = Painter::new(files);
        painter.want(vec![job(0, 1, Medium::TempFile)]);
        assert!(painter.collect(soon()).is_err());
    }
}
