//! The UI's own settings, kept between runs in `ui.toml` beside the CLI's
//! `config.toml` (`$XDG_CONFIG_HOME/muster/ui.toml`, or `~/.config/muster/ui.toml`).
//! It holds one value so far, the task view's style:
//!
//! ```toml
//! style = "quiet"   # or "vivid", the default
//! ```
//!
//! `c` in the view switches the style and writes it here; `--style` overrides it for
//! one run without writing it. Keys this version doesn't know are kept when it writes.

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

/// Keeps `style` in `ui.toml` at `path`, with the file's other keys, creating the file
/// and its directory when they don't exist. The file is replaced whole, by a rename.
///
/// # Errors
/// When the file can't be read, parsed or written.
pub fn save_style(path: &Path, style: Style) -> Result<(), UiConfigError> {
    let io = |source| UiConfigError::Io {
        path: path.to_owned(),
        source,
    };
    let mut table = table(path)?;
    table.insert("style".to_owned(), toml::Value::from(style.name()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let next = path.with_extension("toml.new");
    std::fs::write(&next, table.to_string()).map_err(io)?;
    std::fs::rename(&next, path).map_err(io)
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
    fn the_file_sits_beside_the_clis_config() {
        let env = Environment {
            xdg_config_home: Some(PathBuf::from("/x/config")),
            ..Environment::default()
        };
        assert_eq!(path(&env), Some(PathBuf::from("/x/config/muster/ui.toml")));
        assert_eq!(path(&Environment::default()), None);
    }
}
