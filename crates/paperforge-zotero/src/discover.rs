//! Cross-OS discovery for Zotero data directories and linked attachment base paths.
//!
//! Mirrors `paperforge/adapters/zotero_sqlite.py` discovery logic:
//! parses Firefox/Gecko `profiles.ini` and `prefs.js` (`extensions.zotero.dataDir`,
//! `extensions.zotero.baseAttachmentPath`) across Windows, macOS, and Linux
//! (native, Flatpak, and Snap), falling back to OS defaults (`~/Zotero`, etc.).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Parsed Zotero directory preferences from a Firefox/Gecko `prefs.js`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoteroPrefs {
    pub data_dir: Option<PathBuf>,
    pub base_attachment_path: Option<PathBuf>,
    pub raw: HashMap<String, String>,
}

/// Classification of where a Zotero data directory resides relative to a vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZoteroLocationStatus {
    /// Zotero data directory resides directly inside the vault.
    InsideVault { zotero_dir: PathBuf },
    /// Zotero data directory is outside the vault, reached via a symlink/junction inside the vault.
    OutsideWithJunction {
        junction_path: PathBuf,
        target_dir: PathBuf,
    },
    /// Zotero data directory exists outside the vault without an in-vault junction.
    OutsideNoJunction { zotero_dir: PathBuf },
    /// No Zotero data directory (`zotero.sqlite`) could be found.
    Missing,
}

/// Parse Firefox/Gecko `prefs.js` content and extract relevant Zotero string preferences.
pub fn parse_prefs_js_str(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = text;
    while let Some(pos) = rest.find("user_pref(") {
        let after = &rest[pos + "user_pref(".len()..];
        let trimmed = after.trim_start();
        let Some(after_key_quote) = trimmed.strip_prefix('"') else {
            rest = after;
            continue;
        };
        let Some((key, after_key)) = parse_js_string_rest(after_key_quote) else {
            rest = after;
            continue;
        };
        if key != "extensions.zotero.dataDir" && key != "extensions.zotero.baseAttachmentPath" {
            rest = after_key;
            continue;
        }
        let after_comma = match after_key.trim_start().strip_prefix(',') {
            Some(s) => s.trim_start(),
            None => {
                rest = after_key;
                continue;
            }
        };
        let Some(after_val_quote) = after_comma.strip_prefix('"') else {
            rest = after_comma;
            continue;
        };
        let Some((val, after_val)) = parse_js_string_rest(after_val_quote) else {
            rest = after_comma;
            continue;
        };
        let after_close = after_val.trim_start();
        if let Some(after_paren) = after_close.strip_prefix(')') {
            if after_paren.trim_start().starts_with(';') {
                out.insert(key, val);
                rest = after_paren;
                continue;
            }
        }
        rest = after_val;
    }
    out
}

/// Parse a `prefs.js` file on disk into structured [`ZoteroPrefs`].
pub fn parse_prefs_js(prefs_path: &Path) -> ZoteroPrefs {
    let text = match fs::read_to_string(prefs_path) {
        Ok(t) => t,
        Err(_) => return ZoteroPrefs::default(),
    };
    let raw = parse_prefs_js_str(&text);
    let data_dir = raw
        .get("extensions.zotero.dataDir")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(expand_tilde);
    let base_attachment_path = raw
        .get("extensions.zotero.baseAttachmentPath")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(expand_tilde);
    ZoteroPrefs {
        data_dir,
        base_attachment_path,
        raw,
    }
}

fn parse_js_string_rest(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            '"' => return Some((out, &s[idx + 1..])),
            other => out.push(other),
        }
    }
    None
}

/// Parse a Firefox/Gecko `profiles.ini` file relative to `root` and return existing profile dirs.
pub fn parse_profiles_ini_str(text: &str, root: &Path) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    let mut in_profile_section = false;
    let mut raw_path: Option<String> = None;
    let mut is_relative = true;

    let flush =
        |in_prof: bool, path: &mut Option<String>, rel: &mut bool, out: &mut Vec<PathBuf>| {
            if in_prof {
                if let Some(p) = path.take() {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() {
                        let candidate = if *rel {
                            root.join(trimmed)
                        } else {
                            PathBuf::from(trimmed)
                        };
                        if candidate.is_dir() {
                            out.push(candidate);
                        }
                    }
                }
            } else {
                *path = None;
            }
            *rel = true;
        };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(section) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            flush(
                in_profile_section,
                &mut raw_path,
                &mut is_relative,
                &mut profiles,
            );
            in_profile_section = section.starts_with("Profile");
            continue;
        }
        if !in_profile_section {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            match k.trim() {
                "Path" => raw_path = Some(v.trim().to_string()),
                "IsRelative" => is_relative = v.trim() == "1",
                _ => {}
            }
        }
    }
    flush(
        in_profile_section,
        &mut raw_path,
        &mut is_relative,
        &mut profiles,
    );
    profiles
}

/// Candidate Zotero Firefox/Gecko profile root directories for the current OS.
pub fn candidate_profile_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let home = home_dir();

    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join("AppData").join("Roaming")))
        {
            roots.push(appdata.join("Zotero").join("Zotero"));
        }
    } else if cfg!(target_os = "macos") {
        if let Some(h) = home.as_ref() {
            roots.push(h.join("Library").join("Application Support").join("Zotero"));
        }
    } else if let Some(h) = home.as_ref() {
        roots.push(h.join(".zotero").join("zotero"));
        roots.push(
            h.join(".var")
                .join("app")
                .join("org.zotero.Zotero")
                .join(".zotero")
                .join("zotero"),
        );
        roots.push(
            h.join("snap")
                .join("zotero-snap")
                .join("common")
                .join(".zotero")
                .join("zotero"),
        );
    }
    roots
}

/// Candidate fallback default Zotero data directories across OSes.
pub fn default_zotero_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = home_dir() {
        dirs.push(h.join("Zotero"));
        if !cfg!(windows) && !cfg!(target_os = "macos") {
            dirs.push(
                h.join(".var")
                    .join("app")
                    .join("org.zotero.Zotero")
                    .join("Zotero"),
            );
            dirs.push(
                h.join("snap")
                    .join("zotero-snap")
                    .join("common")
                    .join("Zotero"),
            );
        }
    }
    dirs
}

/// Collect existing Zotero profile directories from `roots` (each containing `profiles.ini`).
pub fn zotero_profile_dirs_from_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    for root in roots {
        let ini = root.join("profiles.ini");
        if !ini.is_file() {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&ini) {
            profiles.extend(parse_profiles_ini_str(&text, root));
        }
    }
    profiles
}

/// Return existing Zotero profile directories discovered on this machine.
pub fn zotero_profile_dirs() -> Vec<PathBuf> {
    zotero_profile_dirs_from_roots(&candidate_profile_roots())
}

/// Auto-detect Zotero data directory from explicit profile directories and fallback defaults.
pub fn detect_zotero_data_dir_with(
    profile_dirs: &[PathBuf],
    fallback_dirs: &[PathBuf],
) -> Option<PathBuf> {
    for prof in profile_dirs {
        let prefs = parse_prefs_js(&prof.join("prefs.js"));
        if let Some(dir) = prefs.data_dir {
            if dir.join("zotero.sqlite").is_file() {
                return Some(dir);
            }
        }
    }
    for cand in fallback_dirs {
        if cand.join("zotero.sqlite").is_file() {
            return Some(cand.clone());
        }
    }
    None
}

/// Auto-detect Zotero data directory via `profiles.ini`/`prefs.js` then OS defaults.
pub fn auto_detect_zotero_data_dir() -> Option<PathBuf> {
    detect_zotero_data_dir_with(&zotero_profile_dirs(), &default_zotero_data_dirs())
}

/// Resolve Zotero's linked attachment base directory from explicit profile dirs.
pub fn read_base_attachment_path_from_profiles(
    profile_dirs: &[PathBuf],
    zotero_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    for prof in profile_dirs {
        let prefs = parse_prefs_js(&prof.join("prefs.js"));
        let Some(base_p) = prefs.base_attachment_path else {
            continue;
        };
        if !base_p.exists() {
            continue;
        }
        if let Some(target_dir) = zotero_dir {
            if let Some(prof_data_dir) = prefs.data_dir.as_ref() {
                if same_dir_path(prof_data_dir, target_dir) {
                    return Some(base_p);
                }
            }
        }
        if fallback.is_none() {
            fallback = Some(base_p);
        }
    }
    fallback
}

/// Resolve Zotero's linked attachment base directory from discovered `prefs.js` files.
pub fn read_zotero_base_attachment_path(zotero_dir: Option<&Path>) -> Option<PathBuf> {
    read_base_attachment_path_from_profiles(&zotero_profile_dirs(), zotero_dir)
}

/// Detect Zotero's location relative to an Obsidian vault (ADR-011 D-07).
pub fn detect_zotero_location(
    vault_dir: &Path,
    configured_zotero_dir: Option<&Path>,
) -> ZoteroLocationStatus {
    let vault_canon = crate::paths::canonicalize_lossy(vault_dir);

    // Check common in-vault junction locations first.
    for sub in [".paperforge", "System"] {
        let cand = vault_dir.join(sub).join("Zotero");
        if cand.join("zotero.sqlite").is_file() {
            let target = crate::paths::canonicalize_lossy(&cand);
            if !target.starts_with(&vault_canon) {
                return ZoteroLocationStatus::OutsideWithJunction {
                    junction_path: cand,
                    target_dir: target,
                };
            }
            return ZoteroLocationStatus::InsideVault { zotero_dir: cand };
        }
    }

    let zotero_dir = configured_zotero_dir
        .map(Path::to_path_buf)
        .or_else(auto_detect_zotero_data_dir);
    let Some(dir) = zotero_dir else {
        return ZoteroLocationStatus::Missing;
    };
    if !dir.join("zotero.sqlite").is_file() {
        return ZoteroLocationStatus::Missing;
    }
    let dir_canon = crate::paths::canonicalize_lossy(&dir);
    if dir_canon.starts_with(&vault_canon) {
        ZoteroLocationStatus::InsideVault { zotero_dir: dir }
    } else {
        ZoteroLocationStatus::OutsideNoJunction { zotero_dir: dir }
    }
}

/// Expand a leading `~` or `~/`/`~\` against the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(h) = home_dir() {
            return h;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(h) = home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

/// Return the current user's home directory using standard environment variables.
pub fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                let mut buf = PathBuf::from(drive);
                buf.push(path);
                Some(buf)
            })
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn same_dir_path(a: &Path, b: &Path) -> bool {
    let sa = crate::paths::path_to_posix(&crate::paths::canonicalize_lossy(a));
    let sb = crate::paths::path_to_posix(&crate::paths::canonicalize_lossy(b));
    let sa = sa.trim_end_matches('/');
    let sb = sb.trim_end_matches('/');
    if cfg!(windows) {
        sa.eq_ignore_ascii_case(sb)
    } else {
        sa == sb
    }
}
