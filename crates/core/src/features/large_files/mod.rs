mod scan;
use crate::{common, jobs::Context, *};
use anyhow::{Context as _, Result, bail};
use cplus_platform_windows::{filesystem as winfs, processes, registry};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};
pub const MINIMUM: u64 = 30 * common::MIB + 1;
fn excluded_file_type(path: &Path) -> bool {
    matches!(
        path.extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
            .as_str(),
        "dll"
            | "sys"
            | "drv"
            | "ocx"
            | "efi"
            | "mui"
            | "ttf"
            | "ttc"
            | "otf"
            | "otc"
            | "fon"
            | "fnt"
            | "woff"
            | "woff2"
            | "eot"
            | "pfb"
            | "pfm"
    )
}

/// Returns true ONLY when an exe looks like a safe-to-delete installer. Any exe that is
/// part of an installed application or a bundled component returns false so it is excluded
/// from large-file cleanup. This is the inverse of the previous approach: instead of
/// trying to enumerate every possible app directory, we positively identify installers.
///
/// An exe is considered cleanable when:
///   A. Its filename contains installer keywords (setup / install / installer / 安装), OR
///   B. It sits in a strict download location (Downloads / Desktop / user root / Public Downloads).
///
/// But it is ALWAYS excluded when the path hits a "component" marker, because real
/// applications and their shipped binaries live in these locations.
pub fn is_cleanable_installer_exe(path: &Path, _installed: &[PathBuf]) -> bool {
    let is_exe = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
        .eq_ignore_ascii_case("exe");
    if !is_exe {
        return false;
    }
    // Exclude known component/protected locations FIRST so that even an exe named
    // "setup.exe" shipped inside an app folder is still treated as a component.
    if is_component_path(path) {
        return false;
    }

    // A. Filename installer keywords (case-insensitive).
    let file_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let name_is_installer = file_name.contains("setup")
        || file_name.contains("installer")
        || file_name.contains("install")
        || file_name.contains("安装");

    // B. Strict download locations.
    let in_download_dir = is_strict_download_dir(path);

    name_is_installer || in_download_dir
}

/// Paths where real application binaries live. Any file inside them (exe or otherwise)
/// is treated as a component, never as a cleanable installer.
pub fn is_component_path(path: &Path) -> bool {
    let p = common::canonical(path);
    // The user home directory itself (C:\Users\<name>) must NOT be treated as a component:
    // protected_data_root flags it, but Downloads/Desktop sit directly under it and must
    // remain scannable. Anything *inside* home (AppData, Programs, dot-folders) is still
    // caught by the rules below.
    if common::key(&p) == common::key(&common::home()) {
        return false;
    }
    // Standard protected roots (Program Files, ProgramData, Windows).
    if common::protected_data_root(&p) {
        return true;
    }
    // Skip the Temp tree: it is not an app location, and tests rely on scanning inside it.
    // Honor whatever TEMP/TMP currently point at, not just the default LOCALAPPDATA\Temp:
    // CI runners redirect TEMP to a sibling of the profile (e.g. cplus-cleaner-ci-temp),
    // and tempfile creates directories whose name starts with a dot (".tmpXXX") which
    // the dot-segment rule below would otherwise treat as a hidden app-data folder.
    let mut temp_roots: Vec<PathBuf> = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        temp_roots.push(PathBuf::from(local).join("Temp"));
    }
    for var in ["TEMP", "TMP"] {
        if let Some(dir) = std::env::var_os(var) {
            temp_roots.push(PathBuf::from(dir));
        }
    }
    for temp in &temp_roots {
        if common::inside(&p, temp) {
            return false;
        }
    }
    // Per-user install convention.
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let user_programs = PathBuf::from(local).join("Programs");
        if common::inside(&p, &user_programs) {
            return true;
        }
    }
    // Walk every path segment and reject known component markers.
    for segment in p.iter() {
        let name = segment.to_string_lossy().to_ascii_lowercase();
        // Any leading dot in a segment marks a hidden app data folder (.codex, .minimax, ...).
        if name.starts_with('.') {
            return true;
        }
        if name == "node_modules"
            || name == "xplugin"
            || name == "components"
            || name == "extracted"
            || name == "chrome-headless-shell"
            || name == "remotion"
            // Folder names like "CC-Switch-v4.0.28-Windows-Portable" are portable apps.
            || name.contains("portable")
        {
            return true;
        }
    }
    // Anywhere under AppData\Local / AppData\Roaming / AppData\LocalLow.
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && common::inside(&p, &PathBuf::from(local))
    {
        return true;
    }
    if let Some(roaming) = std::env::var_os("APPDATA")
        && common::inside(&p, &PathBuf::from(roaming))
    {
        return true;
    }
    if let Some(local_low) = local_low_appdata()
        && common::inside(&p, &local_low)
    {
        return true;
    }
    false
}

fn local_low_appdata() -> Option<PathBuf> {
    let home = common::home();
    let candidate = home.join("AppData").join("LocalLow");
    if candidate.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

/// Strict download locations: Downloads, Desktop, user root, Public Downloads.
fn is_strict_download_dir(path: &Path) -> bool {
    let p = common::canonical(path);
    let home = common::home();
    // Direct child of user root (e.g. C:\Users\jack\SomeInstaller.exe).
    if p.parent()
        .is_some_and(|parent| common::key(parent) == common::key(&home))
    {
        return true;
    }
    for dir in [
        home.join("Downloads"),
        home.join("Desktop"),
        PathBuf::from(r"C:\Users\Public\Downloads"),
    ] {
        if common::inside(&p, &dir) {
            return true;
        }
    }
    false
}

pub fn history(store: &Store) -> Vec<serde_json::Value> {
    use std::io::{BufRead, BufReader};
    let mut rows = std::collections::BTreeMap::new();
    if let Ok(file) = fs::File::open(store.root.join("bigfiles-history.jsonl")) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(row) = serde_json::from_str::<serde_json::Value>(&line)
                && let Some(id) = row["id"].as_str()
            {
                rows.insert(id.to_owned(), row);
            }
        }
    }
    for row in store
        .read::<Vec<serde_json::Value>>("rust-bigfiles-history.json")
        .unwrap_or_default()
    {
        if let Some(id) = row["id"].as_str() {
            rows.insert(id.to_owned(), row);
        }
    }
    let mut rows = rows.into_values().collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b["time"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["time"].as_f64().unwrap_or(0.0))
    });
    rows
}
pub fn category(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    match ext.as_str() {
        "rar" | "zip" | "7z" | "tar" | "iso" | "xz" | "gz" | "bz2" => Some("archives"),
        "exe" => Some("installers"),
        "log" => Some("logs"),
        "mp4" | "ts" | "mov" | "mxf" | "mpg" | "flv" | "wmv" | "avi" | "m4v" | "f4v" | "3gp"
        | "asf" | "mkv" => Some("videos"),
        "mp3" | "ogg" | "wav" | "wma" | "ape" | "flac" | "aac" | "ac3" | "mmf" | "amr" | "m4a"
        | "m4r" | "wv" | "mp2" => Some("audio"),
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "csv" | "pdf" | "odt" | "ods"
        | "odp" | "rtf" | "txt" => Some("documents"),
        "tmp" => Some("temporary"),
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "heic" | "raw"
        | "psd" => Some("images"),
        _ => Some("other"),
    }
}
pub use scan::{scan, scan_root, scan_root_with_mode};
fn block_reason(
    path: &Path,
    info: &winfs::Identity,
    installed: &[PathBuf],
    active: &[processes::Process],
) -> String {
    if excluded_file_type(path) {
        return "Program components, fonts and drivers are protected".into();
    }
    if info.links > 1 {
        return "Hard-linked file; display only".into();
    }
    if common::protected_data_root(path) || installed.iter().any(|r| common::inside(path, r)) {
        return "Installed or protected file; use App Mover".into();
    }
    if active
        .iter()
        .any(|p| common::key(Path::new(&p.path)) == common::key(path))
    {
        return "Application is running".into();
    }
    String::new()
}
pub fn delete(
    store: &Store,
    report: &ScanResult,
    selected: &[String],
    ctx: &Context,
) -> OperationResult {
    if report.cancelled || report.token.is_empty() {
        return OperationResult {
            errors: vec![Issue {
                path: String::new(),
                message: "Scan again before deleting or moving files".into(),
            }],
            ..Default::default()
        };
    }
    let installed = registry::installed()
        .iter()
        .map(super::uninstall::location)
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<Vec<_>>();
    let active = match processes::list() {
        Ok(p) => p,
        Err(e) => {
            return OperationResult {
                errors: vec![Issue {
                    path: String::new(),
                    message: e.to_string(),
                }],
                ..Default::default()
            };
        }
    };
    let entries = report
        .files
        .iter()
        .filter(|f| selected.contains(&f.id) || selected.contains(&f.category))
        .map(|f| {
            let mut f = f.clone();
            let reason = block_reason(&f.path, &f.identity, &installed, &active);
            if !reason.is_empty() {
                f.blocked = reason;
            }
            f
        })
        .collect::<Vec<_>>();
    let mut result = common::delete_entries(&entries, &report.rules, ctx);
    result.bytes = entries
        .iter()
        .filter(|file| result.succeeded.contains(&file.id))
        .map(|file| file.allocated)
        .sum();
    let _ = store.append(
        "large_file_delete",
        "large_file_delete",
        result.count,
        result.bytes,
        result.ok(),
    );
    result
}
pub fn move_files(
    store: &Store,
    report: &ScanResult,
    chosen: &BTreeSet<String>,
    destination: &Path,
    ctx: &Context,
) -> OperationResult {
    if report.cancelled || report.token.is_empty() {
        return OperationResult {
            errors: vec![Issue {
                path: String::new(),
                message: "Scan again before deleting or moving files".into(),
            }],
            ..Default::default()
        };
    }
    let mut result = OperationResult::default();
    let mut records = store
        .read::<Vec<serde_json::Value>>("rust-bigfiles-history.json")
        .unwrap_or_default();
    let files: Vec<_> = report
        .files
        .iter()
        .filter(|f| chosen.contains(&f.id))
        .collect();
    for (index, file) in files.iter().enumerate() {
        if ctx.cancel.cancelled() {
            break;
        }
        let attempt = (|| -> Result<PathBuf> {
            common::validate_file(file)?;
            let installed = registry::installed()
                .iter()
                .map(super::uninstall::location)
                .filter(|p| !p.as_os_str().is_empty())
                .collect::<Vec<_>>();
            let processes = processes::list()?;
            let fresh = block_reason(&file.path, &file.identity, &installed, &processes);
            if !fresh.is_empty() {
                bail!("{fresh}");
            }
            if !file.blocked.is_empty() {
                bail!("{}", file.blocked);
            }
            validate_destination(&file.path, destination)?;
            let value = file.path.to_string_lossy();
            let plain = value.trim_start_matches(r"\\?\");
            let drive = plain
                .chars()
                .next()
                .context("Missing source drive")?
                .to_string();
            let relative = plain.get(3..).context("Invalid local source path")?;
            let target = destination.join(drive).join(relative);
            if target.exists() {
                bail!("Destination already exists");
            }
            let record = serde_json::json!({"id":common::token(),"path":file.path,"target":target,"size":file.size,"time":chrono::Utc::now().timestamp(),"status":"copying"});
            records.push(record);
            store.write("rust-bigfiles-history.json", &records)?;
            common::copy_verified(&file.path, &target, ctx, |bytes| {
                ctx.set(
                    "copy",
                    file.path.display().to_string(),
                    bytes,
                    Some(file.size),
                    result.bytes + bytes,
                )
            })?;
            common::validate_file(file)?;
            fs::remove_file(&file.path)?;
            let row = records.last_mut().unwrap();
            row["status"] = "success".into();
            store.write("rust-bigfiles-history.json", &records)?;
            Ok(target)
        })();
        match attempt {
            Ok(_) => {
                result.count += 1;
                result.bytes += file.size;
                result.succeeded.push(file.id.clone());
            }
            Err(e) => {
                if let Some(row) = records.iter_mut().rev().find(|r| {
                    r["path"] == file.path.to_string_lossy().as_ref() && r["status"] == "copying"
                }) {
                    row["status"] = if ctx.cancel.cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    }
                    .into();
                    row["error"] = e.to_string().into();
                    let _ = store.write("rust-bigfiles-history.json", &records);
                }
                result.errors.push(Issue {
                    path: file.path.display().to_string(),
                    message: e.to_string(),
                });
            }
        };
        ctx.set(
            "move",
            file.path.display().to_string(),
            index as u64 + 1,
            Some(files.len() as u64),
            result.bytes,
        );
    }
    result.cancelled = ctx.cancel.cancelled();
    let _ = store.append(
        "large_file_move",
        "large_file_move",
        result.count,
        result.bytes,
        result.ok(),
    );
    result
}
pub fn validate_destination(source: &Path, destination: &Path) -> Result<()> {
    if destination.to_string_lossy().starts_with(r"\\") {
        bail!("Choose a local drive folder");
    }
    if !destination.is_absolute()
        || destination.as_os_str().is_empty()
        || destination.parent().is_none()
    {
        bail!("Choose a folder on another local drive");
    }
    common::no_links(destination)?;
    if common::inside(destination, source) || common::inside(source, destination) {
        bail!("Source and destination overlap");
    }
    let existing = destination
        .ancestors()
        .find(|p| p.exists())
        .context("Destination drive does not exist")?;
    let a = winfs::disk(source)?;
    let b = winfs::disk(existing)?;
    if a.root.eq_ignore_ascii_case(&b.root) {
        bail!("Destination must be on another volume");
    }
    if b.free < fs::metadata(source)?.len() + common::MIB {
        bail!("Not enough free space on the destination drive");
    }
    Ok(())
}
