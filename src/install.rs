use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::appimage::{self, AppImageType};
use crate::{desktop, download, settings};
use crate::paths::Paths;
use crate::state::{InstalledApp, InstalledState};

/// Icon sizes the hicolor theme knows about. A PNG of any other size can't be found
/// by name, so we fall back to pointing the desktop entry at the file directly.
const HICOLOR_SIZES: [u32; 10] = [16, 22, 24, 32, 48, 64, 96, 128, 256, 512];

/// What we need from inside the AppImage.
struct Metadata {
    desktop: String,
    /// The desktop file's name without `.desktop`, e.g. `org.example.Photocraft`.
    desktop_stem: String,
    icon: Option<Vec<u8>>,
}

pub fn install_from_file(paths: &Paths, source: &Path) -> Result<InstalledApp, String> {
    let source = source
        .canonicalize()
        .map_err(|e| format!("could not find {}: {e}", source.display()))?;
    let source_label = source.display().to_string();
    install_with(paths, &source_label, None, |incoming| {
        fs::copy(&source, incoming)
            .map(|_| ())
            .map_err(|e| format!("could not copy the AppImage: {e}"))
    })
}

/// The store's listing for an app being installed from the index.
pub struct StoreEntry<'a> {
    pub id: &'a str,
    pub version: &'a str,
    /// The checksum the download must match, when the index has one.
    pub sha256: Option<&'a str>,
}

/// `progress(downloaded, total)` is called as the download comes in.
pub fn install_from_url(
    paths: &Paths,
    url: &str,
    entry: Option<StoreEntry>,
    progress: impl FnMut(u64, Option<u64>),
) -> Result<InstalledApp, String> {
    let expected = entry.as_ref().and_then(|entry| entry.sha256).map(str::to_lowercase);
    install_with(paths, url, entry, |incoming| {
        let actual = download::download(url, incoming, progress)?;
        match expected {
            Some(expected) if expected != actual => Err(
                "the download doesn't match the checksum in the catalogue, so it wasn't installed. \
                 It may be damaged or have been tampered with; try again later"
                    .into(),
            ),
            _ => Ok(()),
        }
    })
}

/// Shared install steps. `fetch` puts the AppImage at the path it's given.
fn install_with(
    paths: &Paths,
    source: &str,
    entry: Option<StoreEntry>,
    fetch: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<InstalledApp, String> {
    // The apps folder can be anywhere the user chose, so check it still works (a
    // drive may have been unplugged, say) before downloading anything.
    settings::prepare_apps_folder(&paths.applications)
        .map_err(|e| format!("{e} You can choose a different apps folder in Outpost's Settings."))?;
    for dir in [&paths.desktop_entries, &paths.data, &paths.cache] {
        fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }

    // Bring the file in under a temporary name first, so a failed install never
    // leaves a half-finished app behind.
    let incoming = paths
        .applications
        .join(format!(".outpost-incoming-{}.AppImage", unique_suffix()));
    let result = fetch(&incoming)
        .and_then(|()| check_appimage(&incoming, source))
        .and_then(|()| make_executable(&incoming))
        .and_then(|()| install_incoming(paths, &incoming, source, entry));
    if result.is_err() {
        let _ = fs::remove_file(&incoming);
    }
    result
}

fn check_appimage(path: &Path, source: &str) -> Result<(), String> {
    match appimage::detect(path) {
        Ok(AppImageType::Two) => Ok(()),
        Ok(AppImageType::One) => Err(format!(
            "{source} is an old-style (type 1) AppImage, which Outpost doesn't support"
        )),
        Err(e) => Err(format!("{source} {e}")),
    }
}

fn install_incoming(
    paths: &Paths,
    incoming: &Path,
    source: &str,
    entry: Option<StoreEntry>,
) -> Result<InstalledApp, String> {
    let meta = read_metadata(paths, incoming)?;
    let id = sanitize_id(&meta.desktop_stem);
    let name = desktop::get(&meta.desktop, "Name").unwrap_or_else(|| id.clone());
    // Many AppImages don't record their version, so trust the store's when we have it.
    let version = match &entry {
        Some(entry) => Some(entry.version.to_string()),
        None => desktop::get(&meta.desktop, "X-AppImage-Version"),
    };
    let appimage_path = paths.applications.join(format!("{id}.AppImage"));

    // Installing an app that's already installed replaces it.
    let _lock = lock_state();
    let mut state = InstalledState::load(&paths.installed_json())?;
    if let Some(old) = state.find(&id) {
        remove_files(old)?;
        state.apps.retain(|app| app.id != id);
    } else if appimage_path.exists() {
        return Err(format!(
            "{} already exists and wasn't installed by Outpost; move it out of the way first",
            appimage_path.display()
        ));
    }

    fs::rename(incoming, &appimage_path)
        .map_err(|e| format!("could not move the AppImage into place: {e}"))?;
    let (icon_path, desktop_path) = add_to_launcher(paths, &meta, &id, &appimage_path)?;

    let app = InstalledApp {
        id,
        name,
        version,
        appimage_path,
        desktop_path,
        icon_path,
        installed_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        source: source.to_string(),
        index_id: entry.map(|entry| entry.id.to_string()),
    };
    state.apps.push(app.clone());
    state.save(&paths.installed_json())?;
    Ok(app)
}

/// Saves the app's icon and writes its launcher entry, pointing at `appimage`.
/// Returns the icon's path (if it had one Outpost could use) and the entry's path.
fn add_to_launcher(
    paths: &Paths,
    meta: &Metadata,
    id: &str,
    appimage: &Path,
) -> Result<(Option<PathBuf>, PathBuf), String> {
    let (icon_path, icon_value) = match meta.icon.as_deref().map(|bytes| place_icon(paths, id, bytes)) {
        Some(Ok(Some((path, value)))) => (Some(path), value),
        Some(Err(e)) => return Err(e),
        // No icon, or one we don't recognise: use a generic one.
        _ => (None, "application-x-executable".to_string()),
    };
    let desktop_path = launcher_entry_path(paths, &meta.desktop_stem, id, appimage, &system_entry_dirs());
    let launcher_entry = desktop::rewrite(&meta.desktop, appimage, &icon_value, id, &meta.desktop_stem);
    fs::write(&desktop_path, launcher_entry)
        .map_err(|e| format!("could not write {}: {e}", desktop_path.display()))?;
    refresh_launcher(paths);
    Ok((icon_path, desktop_path))
}

/// Where an app's launcher entry goes. It's named after the app's own desktop file
/// (its app ID, like `com.tmog.taskmanager.desktop`), because Wayland desktops match
/// a running window to its launcher entry, and so its dock icon, by that name.
/// When the name belongs to something else, the entry is called
/// `outpost-<id>.desktop` instead, so Outpost never overwrites or hides it.
fn launcher_entry_path(paths: &Paths, stem: &str, id: &str, appimage: &Path, system_dirs: &[PathBuf]) -> PathBuf {
    let fallback = paths.desktop_entries.join(format!("outpost-{id}.desktop"));
    // Desktop file names are app IDs: letters, digits, dots, dashes and underscores.
    let usable = !stem.is_empty()
        && !stem.starts_with(['.', '-'])
        && !stem.starts_with("outpost-")
        && stem.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !usable {
        return fallback;
    }
    let file_name = format!("{stem}.desktop");
    // A system-wide app with the same name (from a package, say) would be hidden.
    if system_dirs.iter().any(|dir| dir.join(&file_name).exists()) {
        return fallback;
    }
    let path = paths.desktop_entries.join(&file_name);
    match fs::read_to_string(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => path,
        // Outpost's own entry for this app, or one the app wrote for this same copy
        // (some apps add themselves to the launcher), can be replaced.
        Ok(entry)
            if desktop::get(&entry, "X-Outpost-Id").as_deref() == Some(id)
                || desktop::get(&entry, "Exec").is_some_and(|exec| exec.contains(&*appimage.to_string_lossy())) =>
        {
            path
        }
        _ => fallback,
    }
}

/// The folders system-wide launcher entries live in (`$XDG_DATA_DIRS`).
fn system_entry_dirs() -> Vec<PathBuf> {
    let dirs = std::env::var("XDG_DATA_DIRS").ok().filter(|dirs| !dirs.is_empty());
    dirs.as_deref()
        .unwrap_or("/usr/local/share:/usr/share")
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join("applications"))
        .collect()
}

/// Earlier versions called every launcher entry `outpost-<id>.desktop`, which kept
/// some apps' windows from finding their dock icon. This renames those entries
/// after the app's ID, where that name is free. Returns how many were renamed.
pub fn rename_launcher_entries(paths: &Paths) -> usize {
    let _lock = lock_state();
    let Ok(mut state) = InstalledState::load(&paths.installed_json()) else { return 0 };
    let system_dirs = system_entry_dirs();
    let mut renamed = 0;
    for app in &mut state.apps {
        let old_style = app.desktop_path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("outpost-"));
        if !old_style || !app.desktop_path.exists() {
            continue;
        }
        // The app's original desktop file name wasn't recorded; the id is that name
        // in lowercase. The entry's StartupWMClass stays, so anything that matched
        // before still does. Its next update uses the exact name.
        let new = launcher_entry_path(paths, &app.id, &app.id, &app.appimage_path, &system_dirs);
        if new != app.desktop_path && fs::rename(&app.desktop_path, &new).is_ok() {
            app.desktop_path = new;
            renamed += 1;
        }
    }
    if renamed > 0 && state.save(&paths.installed_json()).is_ok() {
        refresh_launcher(paths);
    }
    renamed
}

/// AppImages in the apps folder that Outpost didn't install, such as ones copied
/// there by hand, by file name. `skip` lists files to leave out (Outpost itself,
/// and ones the user hid). Only the first bytes of each file are read, so this is
/// quick.
pub fn untracked(paths: &Paths, skip: &[PathBuf]) -> Vec<PathBuf> {
    let installed: Vec<PathBuf> = list(paths).unwrap_or_default().into_iter().map(|app| app.appimage_path).collect();
    let Ok(entries) = fs::read_dir(&paths.applications) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            // Hidden files include Outpost's own half-finished downloads.
            !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'))
                && path.is_file()
                && !installed.contains(path)
                && !skip.contains(path)
                && matches!(appimage::detect(path), Ok(AppImageType::Two))
        })
        .collect();
    found.sort_by_key(|path| path.file_name().map(|name| name.to_string_lossy().to_lowercase()));
    found
}

/// Whether the file is marked as a program its owner can run.
pub fn is_runnable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o100 != 0)
}

/// The name and icon (PNG or SVG data) inside an AppImage Outpost hasn't added,
/// for showing it before it is. Reading them means running the file in extract
/// mode, so files that aren't marked runnable are left alone (`None`).
pub fn preview(paths: &Paths, appimage: &Path) -> Option<(String, Option<Vec<u8>>)> {
    if !is_runnable(appimage) {
        return None;
    }
    fs::create_dir_all(&paths.cache).ok()?;
    let meta = read_metadata(paths, appimage).ok()?;
    let name = desktop::get(&meta.desktop, "Name").unwrap_or_else(|| sanitize_id(&meta.desktop_stem));
    Some((name, meta.icon))
}

/// Starts managing an AppImage that's already in the apps folder: makes it
/// runnable, adds it to the launcher and records it, leaving the file where it is
/// under its own name. `listing(name)` finds the app's store id from its name, so
/// it gets a store page and updates.
pub fn add_existing(
    paths: &Paths,
    appimage: &Path,
    listing: impl FnOnce(&str) -> Option<String>,
) -> Result<InstalledApp, String> {
    let label = appimage.file_name().map_or_else(|| appimage.display().to_string(), |n| n.to_string_lossy().into_owned());
    check_appimage(appimage, &label)?;
    // Reading its name and icon means running it, so it has to be runnable first.
    make_executable(appimage)?;
    for dir in [&paths.desktop_entries, &paths.data, &paths.cache] {
        fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    let meta = read_metadata(paths, appimage)?;
    let id = sanitize_id(&meta.desktop_stem);
    let name = desktop::get(&meta.desktop, "Name").unwrap_or_else(|| id.clone());

    let _lock = lock_state();
    let mut state = InstalledState::load(&paths.installed_json())?;
    if let Some(other) = state.find(&id) {
        return Err(format!(
            "{name} is already installed ({}), so {label} looks like a second copy of it. \
             You can delete it, or hide it from this list",
            other.appimage_path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    let (icon_path, desktop_path) = add_to_launcher(paths, &meta, &id, appimage)?;

    let app = InstalledApp {
        index_id: listing(&name),
        id,
        name,
        version: desktop::get(&meta.desktop, "X-AppImage-Version"),
        appimage_path: appimage.to_path_buf(),
        desktop_path,
        icon_path,
        installed_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        source: appimage.display().to_string(),
    };
    state.apps.push(app.clone());
    state.save(&paths.installed_json())?;
    Ok(app)
}

pub fn uninstall(paths: &Paths, id: &str) -> Result<InstalledApp, String> {
    let _lock = lock_state();
    let mut state = InstalledState::load(&paths.installed_json())?;
    let index = state
        .apps
        .iter()
        .position(|app| app.id == id)
        .ok_or_else(|| format!("no installed app with id '{id}' (run `outpost list` to see them)"))?;

    remove_files(&state.apps[index])?;
    let app = state.apps.remove(index);
    refresh_launcher(paths);
    state.save(&paths.installed_json())?;
    Ok(app)
}

/// Moves every installed app into `folder` (after the apps folder setting changes),
/// pointing their launcher entries at the new location. Apps moved before an error
/// stay moved. Returns how many apps moved.
pub fn move_apps(paths: &Paths, folder: &Path) -> Result<usize, String> {
    settings::prepare_apps_folder(folder)?;
    let _lock = lock_state();
    let mut state = InstalledState::load(&paths.installed_json())?;
    let mut moved = 0;
    let mut result = Ok(());
    for app in &mut state.apps {
        let Some(name) = app.appimage_path.file_name() else { continue };
        let dest = folder.join(name);
        if app.appimage_path == dest || !app.appimage_path.exists() {
            continue;
        }
        if dest.exists() {
            result = Err(format!("couldn't move {}: {} already exists", app.name, dest.display()));
            break;
        }
        if let Err(e) = move_file(&app.appimage_path, &dest) {
            result = Err(format!("couldn't move {}: {e}", app.name));
            break;
        }
        if let Ok(entry) = fs::read_to_string(&app.desktop_path) {
            let icon = desktop::get(&entry, "Icon").unwrap_or_default();
            let wm_class = desktop::get(&entry, "StartupWMClass").unwrap_or_default();
            let _ = fs::write(&app.desktop_path, desktop::rewrite(&entry, &dest, &icon, &app.id, &wm_class));
        }
        app.appimage_path = dest;
        moved += 1;
    }
    state.save(&paths.installed_json())?;
    refresh_launcher(paths);
    result.map(|()| moved)
}

/// Moves a file, copying and deleting when it's going to another drive (where a
/// plain rename doesn't work).
pub fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)
        .and_then(|_| fs::set_permissions(to, fs::Permissions::from_mode(0o755)))
        .map_err(|e| {
            let _ = fs::remove_file(to);
            e.to_string()
        })?;
    let _ = fs::remove_file(from);
    Ok(())
}

pub fn list(paths: &Paths) -> Result<Vec<InstalledApp>, String> {
    Ok(InstalledState::load(&paths.installed_json())?.apps)
}

/// Pulls just the desktop file and icon out of the AppImage into a scratch folder.
fn read_metadata(paths: &Paths, appimage: &Path) -> Result<Metadata, String> {
    let work = paths.cache.join(format!("extract-{}", unique_suffix()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| format!("could not create {}: {e}", work.display()))?;
    let _cleanup = RemoveDirOnDrop(work.clone());
    let root = work.join("squashfs-root");

    appimage::extract(appimage, &work, "*.desktop")?;
    let desktop_link = fs::read_dir(&root)
        .ok()
        .and_then(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .find(|path| path.extension().is_some_and(|ext| ext == "desktop"))
        })
        .ok_or("the AppImage has no .desktop file, so it can't be added to the launcher")?;
    let desktop_stem = desktop_link
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let desktop_file = resolve_in_image(appimage, &work, &root, &desktop_link)
        .ok_or("the AppImage's .desktop file is a broken link")?;
    let desktop = fs::read_to_string(&desktop_file)
        .map_err(|e| format!("could not read the AppImage's .desktop file: {e}"))?;

    // Prefer the icon the desktop file names, then `.DirIcon`, the AppImage's own icon.
    // Icon extraction is best-effort: an app without an icon still installs.
    let mut candidates = Vec::new();
    if let Some(name) = desktop::get(&desktop, "Icon").filter(|name| !name.contains('/')) {
        let _ = appimage::extract(appimage, &work, &format!("{name}.*"));
        candidates.push(root.join(format!("{name}.svg")));
        candidates.push(root.join(format!("{name}.png")));
    }
    let _ = appimage::extract(appimage, &work, ".DirIcon");
    candidates.push(root.join(".DirIcon"));

    let icon = candidates
        .iter()
        .find_map(|path| resolve_in_image(appimage, &work, &root, path))
        .and_then(|path| fs::read(path).ok());

    Ok(Metadata { desktop, desktop_stem, icon })
}

/// Files at the top of an AppImage are often symlinks into `usr/share/...`. Since we
/// only extracted the files we asked for, follow each link and extract its target.
fn resolve_in_image(appimage: &Path, work: &Path, root: &Path, path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..8 {
        if current.exists() {
            return Some(current);
        }
        let target = fs::read_link(&current).ok()?;
        let resolved = normalize(&current.parent()?.join(target));
        let inside = resolved.strip_prefix(root).ok()?;
        appimage::extract(appimage, work, inside.to_str()?).ok()?;
        current = resolved;
    }
    None
}

/// Resolves `..` and `.` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Saves the icon where the launcher can find it. Returns the file path and the value
/// for `Icon=`, or `None` if the data isn't a PNG or SVG.
fn place_icon(paths: &Paths, id: &str, bytes: &[u8]) -> Result<Option<(PathBuf, String)>, String> {
    let name = format!("outpost-{id}");
    let (path, value) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        if width == height && HICOLOR_SIZES.contains(&width) {
            let path = paths.icons.join(format!("{width}x{width}/apps/{name}.png"));
            (path, name)
        } else {
            let path = paths.data.join(format!("icons/{id}.png"));
            let value = path.display().to_string();
            (path, value)
        }
    } else if String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).contains("<svg") {
        (paths.icons.join(format!("scalable/apps/{name}.svg")), name)
    } else {
        return Ok(None);
    };

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    fs::write(&path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(Some((path, value)))
}

fn remove_files(app: &InstalledApp) -> Result<(), String> {
    let files = [Some(&app.appimage_path), Some(&app.desktop_path), app.icon_path.as_ref()];
    for path in files.into_iter().flatten() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not remove {}: {e}", path.display())),
        }
    }
    Ok(())
}

/// `chmod u+x` and friends: owner can read/write/run, everyone else can read/run.
pub fn make_executable(path: &Path) -> Result<(), String> {
    let mut permissions = fs::metadata(path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?
        .permissions();
    permissions.set_mode(permissions.mode() | 0o755);
    fs::set_permissions(path, permissions)
        .map_err(|e| format!("could not make {} executable: {e}", path.display()))
}

/// Turns a desktop file name into an id that's safe to use in file names.
fn sanitize_id(stem: &str) -> String {
    let id: String = stem
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    let id = id.trim_matches(['.', '-']).to_string();
    if id.is_empty() { "app".to_string() } else { id }
}

/// Nudges the launcher to pick up added or removed apps. Failures don't matter.
pub fn refresh_launcher(paths: &Paths) {
    // GNOME notices new desktop files on its own; this refreshes the MIME-type cache.
    let _ = Command::new("update-desktop-database")
        .arg(&paths.desktop_entries)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    // GTK only re-scans an icon theme when the theme folder's own timestamp changes,
    // and icons go in subfolders that don't bump it, so bump it ourselves.
    let _ = fs::File::open(&paths.icons).and_then(|dir| dir.set_modified(SystemTime::now()));
}

/// Installs can run at the same time (the store runs each on its own thread), so
/// changes to installed.json take turns, and scratch files get unique names.
static STATE_LOCK: Mutex<()> = Mutex::new(());
static NEXT_SUFFIX: AtomicU64 = AtomicU64::new(0);

fn lock_state() -> MutexGuard<'static, ()> {
    // A panic mid-install doesn't leave the file half-written (saves are atomic),
    // so it's safe to carry on after one.
    STATE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unique_suffix() -> String {
    format!("{}-{}", process::id(), NEXT_SUFFIX.fetch_add(1, Ordering::Relaxed))
}

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_appimages_outpost_did_not_install() {
        let dir = std::env::temp_dir().join(format!("outpost-test-untracked-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths {
            applications: dir.join("apps"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        fs::create_dir_all(&paths.applications).unwrap();
        // Just enough of an AppImage for `appimage::detect`: ELF, then "AI" and the type.
        let appimage = b"\x7fELF\x02\x01\x01\x00AI\x02 and the rest";
        let apps = &paths.applications;
        for name in ["Zed.AppImage", "lichii-linux-x86_64.AppImage", "Godot", ".outpost-incoming-1.AppImage", "Outpost.AppImage"] {
            fs::write(apps.join(name), appimage).unwrap();
        }
        fs::write(apps.join("notes.txt"), "not an app").unwrap();
        fs::write(apps.join("old.AppImage"), b"\x7fELF\x02\x01\x01\x00AI\x01 type 1").unwrap();
        fs::create_dir(apps.join("Backups")).unwrap();

        let found = untracked(&paths, &[apps.join("Outpost.AppImage")]);
        // Sorted by name; Godot has no .AppImage ending but is one inside.
        assert_eq!(found, [apps.join("Godot"), apps.join("lichii-linux-x86_64.AppImage"), apps.join("Zed.AppImage")]);

        // Files are listed whether or not they may run yet, and can be allowed to.
        let zed = apps.join("Zed.AppImage");
        fs::set_permissions(&zed, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!is_runnable(&zed));
        make_executable(&zed).unwrap();
        assert!(is_runnable(&zed));
        // Only permissions are added, never taken away.
        assert_eq!(fs::metadata(&zed).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn names_launcher_entries_after_the_app_id() {
        let dir = std::env::temp_dir().join(format!("outpost-test-entries-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths {
            applications: dir.join("apps"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        let system = dir.join("system");
        fs::create_dir_all(&paths.desktop_entries).unwrap();
        fs::create_dir_all(&system).unwrap();
        fs::create_dir_all(&paths.data).unwrap();
        let entries = &paths.desktop_entries;
        let tmog = paths.applications.join("TaskManagerOG.AppImage");
        let name = |stem: &str, id: &str| launcher_entry_path(&paths, stem, id, &tmog, std::slice::from_ref(&system));

        // Named after the app's own desktop file, case and all, so docks match it.
        assert_eq!(name("com.tmog.TaskManager", "com.tmog.taskmanager"), entries.join("com.tmog.TaskManager.desktop"));

        // An entry the app wrote for this same copy, or Outpost's own, is replaced.
        fs::write(entries.join("tmog.desktop"), format!("[Desktop Entry]\nExec=\"{}\" %F\n", tmog.display())).unwrap();
        assert_eq!(name("tmog", "tmog"), entries.join("tmog.desktop"));
        fs::write(entries.join("mine.desktop"), "[Desktop Entry]\nX-Outpost-Id=mine\nExec=/elsewhere\n").unwrap();
        assert_eq!(name("mine", "mine"), entries.join("mine.desktop"));

        // Anyone else's entry, here or system-wide, is left alone.
        fs::write(entries.join("other.desktop"), "[Desktop Entry]\nExec=/usr/bin/other\n").unwrap();
        assert_eq!(name("other", "other"), entries.join("outpost-other.desktop"));
        fs::write(system.join("pkg.desktop"), "[Desktop Entry]\nExec=/usr/bin/pkg\n").unwrap();
        assert_eq!(name("pkg", "pkg"), entries.join("outpost-pkg.desktop"));
        assert_eq!(name("../sneaky", "sneaky"), entries.join("outpost-sneaky.desktop"));
        assert_eq!(name("LM Studio", "lm-studio"), entries.join("outpost-lm-studio.desktop"));

        // Entries from earlier versions get renamed once.
        let old = entries.join("outpost-com.tmog.taskmanager.desktop");
        fs::write(&old, "[Desktop Entry]\nX-Outpost-Id=com.tmog.taskmanager\nStartupWMClass=Task Manager TMOG\n").unwrap();
        let app = InstalledApp {
            id: "com.tmog.taskmanager".into(),
            name: "TMOG".into(),
            version: None,
            appimage_path: tmog.clone(),
            desktop_path: old.clone(),
            icon_path: None,
            installed_at: 0,
            source: String::new(),
            index_id: None,
        };
        InstalledState { schema_version: crate::state::SCHEMA_VERSION, apps: vec![app] }.save(&paths.installed_json()).unwrap();
        assert_eq!(rename_launcher_entries(&paths), 1);
        let new = entries.join("com.tmog.taskmanager.desktop");
        assert!(new.exists() && !old.exists());
        assert_eq!(list(&paths).unwrap()[0].desktop_path, new);
        assert_eq!(rename_launcher_entries(&paths), 0, "only once");
        let _ = fs::remove_dir_all(dir);
    }

    /// Downloads a real AppImage (about 14 MB), so it only runs when asked:
    /// `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn adds_an_appimage_already_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("outpost-test-add-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths {
            applications: dir.join("apps"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        fs::create_dir_all(&paths.applications).unwrap();
        let file = paths.applications.join("my-tool.AppImage");
        let url = "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage";
        download::download(url, &file, |_, _| {}).unwrap();
        // Downloaded files aren't runnable yet; adding makes them so.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(untracked(&paths, &[]), [file.clone()]);

        let app = add_existing(&paths, &file, |name| (name == "appimagetool").then(|| "store-id".to_string())).unwrap();
        // The file stays where it was, under its own name, now runnable.
        assert_eq!(app.appimage_path, file);
        assert!(fs::metadata(&file).unwrap().permissions().mode() & 0o100 != 0);
        assert_eq!(app.index_id.as_deref(), Some("store-id"));
        assert!(fs::read_to_string(&app.desktop_path).unwrap().contains(&format!("Exec={}", file.display())));
        assert!(untracked(&paths, &[]).is_empty());
        // A second copy of the same app is refused.
        let copy = paths.applications.join("copy.AppImage");
        fs::copy(&file, &copy).unwrap();
        assert!(add_existing(&paths, &copy, |_| None).unwrap_err().contains("already installed"));
        let _ = fs::remove_dir_all(dir);
    }

    /// Downloads a real AppImage (about 14 MB), so it only runs when asked:
    /// `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn refuses_a_download_with_the_wrong_checksum() {
        let dir = std::env::temp_dir().join(format!("outpost-test-checksum-{}", process::id()));
        let paths = Paths {
            applications: dir.join("apps"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        let url = "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage";
        let entry = StoreEntry { id: "appimagetool", version: "1", sha256: Some(&"0".repeat(64)) };

        let error = install_from_url(&paths, url, Some(entry), |_, _| {}).unwrap_err();
        assert!(error.contains("checksum"), "{error}");
        // Nothing is left behind.
        assert_eq!(fs::read_dir(&paths.applications).unwrap().count(), 0);
        assert!(list(&paths).unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    /// Downloads LocalSend 1.18.2 (about 66 MB) and checks it against the checksum
    /// GitHub publishes for it. Only runs when asked: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn accepts_a_download_with_the_right_checksum() {
        let dir = std::env::temp_dir().join(format!("outpost-test-checksum-ok-{}", process::id()));
        let paths = Paths {
            applications: dir.join("apps"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        let url = "https://github.com/localsend/localsend/releases/download/v1.18.2/LocalSend-1.18.2-linux-x86-64.AppImage";
        let sha256 = "19F21613D1834F6CAA69517113670461A3F10B80A2A315F86548C0663D9C0AAF"; // case shouldn't matter
        let entry = StoreEntry { id: "localsend", version: "1.18.2", sha256: Some(sha256) };

        let app = install_from_url(&paths, url, Some(entry), |_, _| {}).unwrap();
        assert_eq!(app.index_id.as_deref(), Some("localsend"));
        assert_eq!(app.version.as_deref(), Some("1.18.2"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn moves_installed_apps_and_their_launcher_entries() {
        let dir = std::env::temp_dir().join(format!("outpost-test-move-apps-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths {
            applications: dir.join("old"),
            desktop_entries: dir.join("entries"),
            icons: dir.join("icons"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        };
        for d in [&paths.applications, &paths.desktop_entries, &paths.data] {
            fs::create_dir_all(d).unwrap();
        }
        let old_path = paths.applications.join("demo.AppImage");
        fs::write(&old_path, "appimage").unwrap();
        let desktop_path = paths.desktop_entries.join("outpost-demo.desktop");
        let entry = desktop::rewrite("[Desktop Entry]\nExec=demo %U\nIcon=demo\n", &old_path, "outpost-demo", "demo", "demo");
        fs::write(&desktop_path, entry).unwrap();
        let state = InstalledState {
            schema_version: 1,
            apps: vec![InstalledApp {
                id: "demo".into(),
                name: "Demo".into(),
                version: None,
                appimage_path: old_path.clone(),
                desktop_path: desktop_path.clone(),
                icon_path: None,
                installed_at: 0,
                source: String::new(),
                index_id: None,
            }],
        };
        state.save(&paths.installed_json()).unwrap();

        let new_folder = dir.join("new");
        assert_eq!(move_apps(&paths, &new_folder).unwrap(), 1);
        let new_path = new_folder.join("demo.AppImage");
        assert!(new_path.exists() && !old_path.exists());
        let entry = fs::read_to_string(&desktop_path).unwrap();
        assert!(entry.contains(&format!("Exec=\"{}\" %U", new_path.display())), "{entry}");
        assert!(entry.contains("Icon=outpost-demo"), "{entry}");
        assert_eq!(list(&paths).unwrap()[0].appimage_path, new_path);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sanitizes_ids() {
        assert_eq!(sanitize_id("org.example.Photocraft"), "org.example.photocraft");
        assert_eq!(sanitize_id("My App"), "my-app");
        assert_eq!(sanitize_id("..."), "app");
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize(Path::new("/r/usr/../a/./b.png")), PathBuf::from("/r/a/b.png"));
    }
}
