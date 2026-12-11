//! The UI's own settings, kept between runs in `ui.toml` beside the CLI's
//! `config.toml` (`$XDG_CONFIG_HOME/muster/ui.toml`, or `~/.config/muster/ui.toml`).
//! It holds one value so far, the task view's style:
//!
//! ```toml
//! style = "quiet"   # or "vivid", the default
//! ```
//!
//! `c` in the task view switches the style and writes it here; `--style` overrides it
//! for one run without writing it. Keys this version doesn't know, comments and layout
//! are kept when it writes. A broken file doesn't stop the view: it starts vivid and
//! says why, and `c` writes a good file, if the file can be read and written at all.
//! A write goes to a new file beside the old one, synced, then renamed over it
//! ([`write_atomic`]); when `ui.toml` is a symbolic link, the file it points to is
//! replaced and the link is kept. A new file is made readable by all (0644), as an
//! editor would make it: it holds no secret.

use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use muster::config::Environment;

use crate::theme::Style;

/// The file's name in the CLI's configuration directory.
pub const FILE: &str = "ui.toml";

/// Where `ui.toml` is, or none when no configuration directory can be named.
pub fn path(env: &Environment) -> Option<PathBuf> {
    env.config_dir().ok().map(|dir| dir.join(FILE))
}

/// What `ui.toml` couldn't give.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UiConfigError {
    /// The file exists and couldn't be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: std::io::Error,
    },
    /// The file isn't TOML.
    #[error("{path} isn't TOML: {source}")]
    Parse {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: toml::de::Error,
    },
    /// `style` names no style.
    #[error("{path}: style is \"vivid\" or \"quiet\"")]
    Style {
        /// The file.
        path: PathBuf,
    },
}

/// The file's table, empty when there is no file.
fn table(path: &Path) -> Result<toml::Table, UiConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(source) => {
            return Err(UiConfigError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    text.parse().map_err(|source| UiConfigError::Parse {
        path: path.to_owned(),
        source,
    })
}

/// The style `ui.toml` at `path` keeps, or none when it keeps none.
///
/// # Errors
/// When the file can't be read, isn't TOML, or names no style.
pub fn style(path: &Path) -> Result<Option<Style>, UiConfigError> {
    match table(path)?.get("style") {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(Style::named)
            .map(Some)
            .ok_or_else(|| UiConfigError::Style {
                path: path.to_owned(),
            }),
    }
}

impl UiConfigError {
    /// The error on one line, for a note in the key row or a warning: the file and the
    /// first line of what is wrong with it.
    pub fn one_line(&self) -> String {
        self.to_string()
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    }
}

/// The style to start in: `given` (from `--style`), else the one `ui.toml` at `path`
/// keeps, else vivid. The file isn't read when a style is given. A file that can't be
/// read, isn't TOML or names no style gives vivid, and the error to show.
pub fn chosen(given: Option<Style>, path: Option<&Path>) -> (Style, Option<UiConfigError>) {
    if let Some(given) = given {
        return (given, None);
    }
    match path.map(style).transpose() {
        Ok(kept) => (kept.flatten().unwrap_or_default(), None),
        Err(e) => (Style::default(), Some(e)),
    }
}

/// The file `path` names, following symbolic links (at most 40, as the kernel does):
/// what a write replaces, so a link to a dotfile repository stays a link.
fn target(path: &Path) -> std::io::Result<PathBuf> {
    let mut at = path.to_owned();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&at)?;
                at = match at.parent() {
                    Some(dir) if link.is_relative() => dir.join(link),
                    _ => link,
                };
            }
            _ => return Ok(at),
        }
    }
    Err(std::io::Error::other("too many symbolic links"))
}

/// Keeps `style` in `ui.toml` at `path`, with the file's other keys, its comments and
/// its layout, creating the file and its directory when they don't exist. A file that
/// isn't TOML is replaced by one that holds only the style. A symbolic link to a file
/// that isn't there is left as it is, and nothing is made where it points. The file is
/// written with [`write_atomic`].
///
/// # Errors
/// When the file can't be read or written, or is a link to nothing.
pub fn save_style(path: &Path, style: Style) -> Result<(), UiConfigError> {
    let io = |source| UiConfigError::Io {
        path: path.to_owned(),
        source,
    };
    let text = match std::fs::read_to_string(target(path).map_err(io)?) {
        Ok(text) => text,
        // TOML is UTF-8, so a file of other bytes isn't TOML either.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => String::new(),
        Err(e) => return Err(io(e)),
    };
    // What the file says, as it says it; a file that isn't TOML starts again.
    let mut doc: toml_edit::DocumentMut = text.parse().unwrap_or_default();
    let name = toml_edit::Value::from(style.name());
    match doc.get_mut("style").and_then(toml_edit::Item::as_value_mut) {
        // The value changes; the comment after it and the spaces around it stay.
        Some(value) => {
            let decor = value.decor().clone();
            *value = name;
            *value.decor_mut() = decor;
        }
        None => {
            doc.insert("style", toml_edit::Item::Value(name));
        }
    }
    write_atomic(path, doc.to_string().as_bytes()).map_err(io)
}

/// The mode of a file [`write_atomic`] makes: readable by all, as an editor makes one.
#[cfg(unix)]
const NEW_MODE: u32 = 0o644;

/// Writes `bytes` to the file `path` names, whole or not at all: to a temporary file
/// of its own in the same directory, synced, then renamed over it (the link's target,
/// when `path` is a symbolic link, so the link stays), keeping the old file's
/// permissions; a new file, and its directory, are made. A symbolic link to a file
/// that isn't there is an error, and nothing is made where it points.
///
/// # Errors
/// When the file or its directory can't be written, or `path` is a link to nothing.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file = target(path)?;
    if file != path && !file.try_exists()? {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            "a symbolic link to a file that doesn't exist",
        ));
    }
    let dir = match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&dir)?;
    let name = file
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut next = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .tempfile_in(&dir)?;
    match std::fs::metadata(&file) {
        Ok(meta) => next.as_file().set_permissions(meta.permissions())?,
        #[cfg(unix)]
        Err(_) => {
            use std::os::unix::fs::PermissionsExt as _;
            next.as_file()
                .set_permissions(std::fs::Permissions::from_mode(NEW_MODE))?;
        }
        #[cfg(not(unix))]
        Err(_) => {}
    }
    next.write_all(bytes)?;
    next.as_file().sync_all()?;
    next.persist(&file).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_is_kept_with_the_files_other_keys() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("muster").join(FILE);
        assert_eq!(style(&path).expect("no file is no style"), None);
        save_style(&path, Style::Quiet).expect("saved");
        assert_eq!(style(&path).expect("read"), Some(Style::Quiet));
        std::fs::write(&path, "later = 3\nstyle = \"quiet\"\n").expect("written");
        save_style(&path, Style::Vivid).expect("saved");
        assert_eq!(style(&path).expect("read"), Some(Style::Vivid));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("later = 3"), "{text}");
    }

    #[test]
    fn saving_keeps_the_files_comments_and_layout() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        let before = "# my muster-ui settings\nstyle   = \"vivid\"  # the task view\n\n[later]\n# kept\nkey = 1\n";
        std::fs::write(&path, before).expect("written");
        save_style(&path, Style::Quiet).expect("saved");
        let after = std::fs::read_to_string(&path).expect("read");
        assert_eq!(after, before.replace("\"vivid\"", "\"quiet\""));
        // A file with no style gains one, its comments kept.
        std::fs::write(&path, "# only a comment\n").expect("written");
        save_style(&path, Style::Quiet).expect("saved");
        let after = std::fs::read_to_string(&path).expect("read");
        assert!(after.contains("# only a comment\n"), "{after}");
        assert_eq!(style(&path).expect("read"), Some(Style::Quiet));
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_is_readable_by_all_and_an_old_one_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("muster").join(FILE);
        save_style(&path, Style::Quiet).expect("saved");
        let mode = |p: &Path| std::fs::metadata(p).expect("read").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o644);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("set");
        save_style(&path, Style::Vivid).expect("saved");
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_bad_file_is_an_error_not_a_default() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        std::fs::write(&path, "style = \"loud\"\n").expect("written");
        assert!(matches!(style(&path), Err(UiConfigError::Style { .. })));
        std::fs::write(&path, "style = [").expect("written");
        assert!(matches!(style(&path), Err(UiConfigError::Parse { .. })));
    }

    #[test]
    fn a_given_style_wins_and_needs_no_readable_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        assert_eq!(chosen(None, None).0, Style::Vivid);
        assert_eq!(chosen(None, Some(&path)).0, Style::Vivid);
        std::fs::write(&path, "style = \"quiet\"\n").expect("written");
        assert!(matches!(chosen(None, Some(&path)), (Style::Quiet, None)));
        assert!(matches!(
            chosen(Some(Style::Vivid), Some(&path)),
            (Style::Vivid, None)
        ));
        // A broken file starts vivid and says why, on one line naming the file; a
        // given style doesn't read it.
        for broken in ["style = [", "style = \"loud\"", "style = 3"] {
            std::fs::write(&path, broken).expect("written");
            let (style, error) = chosen(None, Some(&path));
            assert_eq!(style, Style::Vivid, "{broken}");
            let line = error.expect("an error").one_line();
            assert!(line.starts_with(&path.display().to_string()), "{line}");
            assert!(!line.contains('\n'), "{line}");
            assert!(matches!(
                chosen(Some(Style::Quiet), Some(&path)),
                (Style::Quiet, None)
            ));
        }
        // Giving a style writes nothing.
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "style = 3");
    }

    #[test]
    fn saving_mends_a_broken_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        for broken in ["style = [", "style = \"loud\"\nlater = 1", "style = 3"] {
            std::fs::write(&path, broken).expect("written");
            save_style(&path, Style::Quiet).expect("saved");
            assert!(matches!(chosen(None, Some(&path)), (Style::Quiet, None)));
        }
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            !text.contains("later"),
            "a file that wasn't TOML was replaced: {text}"
        );
        // No temporary file is left beside it.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("listed")
            .map(|e| e.expect("an entry").file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(FILE)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_written_through_its_link() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).expect("made");
        let real = dotfiles.join("ui.toml");
        std::fs::write(&real, "later = 3\n").expect("written");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("set");
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).expect("made");
        let link = conf.join(FILE);
        std::os::unix::fs::symlink("../dotfiles/ui.toml", &link).expect("linked");
        save_style(&link, Style::Quiet).expect("saved");
        let meta = std::fs::symlink_metadata(&link).expect("still there");
        assert!(meta.file_type().is_symlink(), "the link was replaced");
        let text = std::fs::read_to_string(&real).expect("read");
        assert!(
            text.contains("later = 3") && text.contains("quiet"),
            "{text}"
        );
        let mode = std::fs::metadata(&real).expect("read").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(style(&link).expect("read"), Some(Style::Quiet));
    }

    #[test]
    fn saving_keeps_a_valid_files_keys_and_replaces_bytes_that_arent_text() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(FILE);
        // TOML with a style that names none is still TOML: its other keys stay.
        std::fs::write(&path, "style = \"loud\"\nlater = 1\n[more]\nkey = true\n")
            .expect("written");
        save_style(&path, Style::Quiet).expect("saved");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("later = 1") && text.contains("key = true"),
            "{text}"
        );
        // TOML is UTF-8, so a file of other bytes isn't TOML and `c` replaces it.
        std::fs::write(&path, b"style = \"\xff\"\n").expect("written");
        assert!(chosen(None, Some(&path)).1.is_some());
        save_style(&path, Style::Quiet).expect("saved");
        assert!(matches!(chosen(None, Some(&path)), (Style::Quiet, None)));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_cant_be_written_through_is_an_error_and_stays() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().expect("a temporary directory");
        let link = dir.path().join(FILE);
        let refused = |to: &str| {
            assert!(
                matches!(
                    save_style(&link, Style::Quiet),
                    Err(UiConfigError::Io { .. })
                ),
                "{to}"
            );
            assert_eq!(
                std::fs::read_link(&link).expect("still a link"),
                Path::new(to)
            );
            std::fs::remove_file(&link).expect("removed");
        };
        // To a file that isn't there, whether or not its directory is: nothing is made.
        std::fs::create_dir(dir.path().join("there")).expect("made");
        for to in ["gone/ui.toml", "there/ui.toml"] {
            symlink(to, &link).expect("linked");
            refused(to);
            assert!(!dir.path().join(to).exists(), "{to} was made");
        }
        assert!(!dir.path().join("gone").exists());
        // Round in a loop.
        symlink(FILE, dir.path().join("other")).expect("linked");
        symlink("other", &link).expect("linked");
        refused("other");
        // Into a directory that can't be written: the file there is left as it was.
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).expect("made");
        std::fs::write(locked.join(FILE), "later = 1\n").expect("written");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).expect("set");
        // Root writes there anyway, and then there is nothing to see.
        if std::fs::File::create(locked.join("probe")).is_err() {
            symlink("locked/ui.toml", &link).expect("linked");
            refused("locked/ui.toml");
            assert_eq!(
                std::fs::read_to_string(locked.join(FILE)).expect("read"),
                "later = 1\n"
            );
            assert_eq!(std::fs::read_dir(&locked).expect("listed").count(), 1);
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).expect("set");
    }

    #[test]
    fn the_file_sits_beside_the_clis_config() {
        let env = Environment {
            xdg_config_home: Some(PathBuf::from("/x/config")),
            ..Environment::default()
        };
        assert_eq!(path(&env), Some(PathBuf::from("/x/config/muster/ui.toml")));
        assert_eq!(path(&Environment::default()), None);
    }
}
