//! The UI's own settings, kept between runs in `ui.toml` beside the CLI's
//! `config.toml` (`$XDG_CONFIG_HOME/muster/ui.toml`, or `~/.config/muster/ui.toml`).
//! It holds one value so far, the task view's style:
//!
//! ```toml
//! style = "quiet"   # or "vivid", the default
//! ```
//!
//! `c` in the task view switches the style and writes it here; `--style` overrides it
//! for one run without writing it. Keys this version doesn't know are kept when it
//! writes. A broken file doesn't stop the view: it starts vivid and says why, and `c`
//! writes a good file. A write goes to a new file beside the old one, synced, then
//! renamed over it; when `ui.toml` is a symbolic link, the file it points to is
//! replaced and the link is kept.

use std::io::Write as _;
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

/// Keeps `style` in `ui.toml` at `path`, with the file's other keys, creating the file
/// and its directory when they don't exist. A file that isn't TOML is replaced by one
/// that holds only the style. The new text goes to a temporary file of its own in the
/// same directory, synced, then renamed over the file (the link's target, when `path`
/// is a symbolic link), keeping the old file's permissions.
///
/// # Errors
/// When the file can't be read or written.
pub fn save_style(path: &Path, style: Style) -> Result<(), UiConfigError> {
    let io = |source| UiConfigError::Io {
        path: path.to_owned(),
        source,
    };
    let file = target(path).map_err(io)?;
    let mut table = match table(&file) {
        Ok(table) => table,
        Err(UiConfigError::Parse { .. }) => toml::Table::new(),
        Err(e) => return Err(e),
    };
    table.insert("style".to_owned(), toml::Value::from(style.name()));
    let dir = match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&dir).map_err(io)?;
    let mut next = tempfile::Builder::new()
        .prefix(".ui.toml.")
        .tempfile_in(&dir)
        .map_err(io)?;
    if let Ok(meta) = std::fs::metadata(&file) {
        next.as_file()
            .set_permissions(meta.permissions())
            .map_err(io)?;
    }
    next.write_all(table.to_string().as_bytes()).map_err(io)?;
    next.as_file().sync_all().map_err(io)?;
    next.persist(&file).map_err(|e| io(e.error))?;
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
    fn the_file_sits_beside_the_clis_config() {
        let env = Environment {
            xdg_config_home: Some(PathBuf::from("/x/config")),
            ..Environment::default()
        };
        assert_eq!(path(&env), Some(PathBuf::from("/x/config/muster/ui.toml")));
        assert_eq!(path(&Environment::default()), None);
    }
}
