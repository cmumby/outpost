//! App icons and screenshots from the catalogue, downloaded on demand and cached on disk.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, gdk_pixbuf, gio, glib};

use crate::download;

const PLACEHOLDER: &str = "outpost-application-x-executable-symbolic";

/// The most detail an icon is kept at. The largest icon on screen is the 128 px
/// Featured slide, and 256 keeps that sharp on high-resolution (2×) screens. Icons
/// are still drawn at their usual sizes; this only limits what's held in memory.
const ICON_PIXELS: i32 = 256;

/// How many icons stay in memory. Past this, the one unused longest is dropped;
/// it reloads from the disk cache (no download) if it's needed again. At most
/// about 256 KB each, so icons never take more than about 130 MB.
const ICONS_KEPT: usize = 500;

thread_local! {
    /// Icons already loaded this session, so scrolling back doesn't reload them,
    /// each with when it was last used.
    static LOADED: RefCell<Loaded> = RefCell::default();
}

#[derive(Default)]
struct Loaded {
    icons: HashMap<String, (gdk::Texture, u64)>,
    clock: u64,
}

impl Loaded {
    fn get(&mut self, url: &str) -> Option<gdk::Texture> {
        self.clock += 1;
        let clock = self.clock;
        self.icons.get_mut(url).map(|(texture, used)| {
            *used = clock;
            texture.clone()
        })
    }

    fn insert(&mut self, url: String, texture: gdk::Texture) {
        self.clock += 1;
        self.icons.insert(url, (texture, self.clock));
        if self.icons.len() > ICONS_KEPT
            && let Some(oldest) = self.icons.iter().min_by_key(|(_, (_, used))| *used).map(|(url, _)| url.clone())
        {
            self.icons.remove(&oldest);
        }
    }
}

/// Shows the icon at `url` in `image`, with a generic icon until it arrives.
/// `still_wanted` is checked when it does: list rows get reused while scrolling, so
/// by then the row may be showing a different app.
pub fn show(image: &gtk::Image, url: Option<&str>, cache: &Path, still_wanted: impl Fn() -> bool + 'static) {
    image.set_icon_name(Some(PLACEHOLDER));
    let Some(url) = url else { return };
    let image = image.downgrade();
    with_icon(url, cache, move |texture| {
        if let Some(image) = image.upgrade()
            && still_wanted()
        {
            image.set_paintable(Some(texture));
        }
    });
}

/// Hands the icon at `url` to `use_icon` once it's loaded. A missing icon never
/// arrives, so whatever was showing stays.
pub fn with_icon(url: &str, cache: &Path, use_icon: impl FnOnce(&gdk::Texture) + 'static) {
    if let Some(texture) = LOADED.with_borrow_mut(|loaded| loaded.get(url)) {
        use_icon(&texture);
        return;
    }
    let remember = url.to_string();
    load(url, &cache.join("icons"), icon_texture, move |texture| {
        let Some(texture) = texture else { return };
        LOADED.with_borrow_mut(|loaded| loaded.insert(remember, texture.clone()));
        use_icon(&texture);
    });
}

/// Shows a screenshot in `picture` once it has downloaded, then calls `done` with
/// whether it worked. Screenshots are cached on disk only; they're too big to keep
/// in memory like icons.
pub fn show_screenshot(picture: &gtk::Picture, url: &str, cache: &Path, done: impl FnOnce(bool) + 'static) {
    let picture = picture.downgrade();
    // Screenshots are shown large, so they keep their full size.
    load(url, &cache.join("screenshots"), full_texture, move |texture| {
        let shown = match (picture.upgrade(), texture) {
            (Some(picture), Some(texture)) => {
                picture.set_paintable(Some(&texture));
                true
            }
            _ => false,
        };
        done(shown);
    });
}

/// Fetches an image on a background thread (or from the disk cache in `dir`) and
/// hands it to `loaded` on the main thread, or `None` if it couldn't be fetched or
/// read.
/// `decode` turns the bytes into a picture, on the background thread too.
fn load(
    url: &str,
    dir: &Path,
    decode: fn(&[u8]) -> Option<gdk::Texture>,
    loaded: impl FnOnce(Option<gdk::Texture>) + 'static,
) {
    let url = url.to_string();
    let file = dir.join(file_name(&url));
    glib::spawn_future_local(async move {
        let texture = gio::spawn_blocking(move || fetch(&url, &file).and_then(|bytes| decode(&bytes)))
            .await
            .ok()
            .flatten();
        loaded(texture);
    });
}

fn full_texture(bytes: &[u8]) -> Option<gdk::Texture> {
    gdk::Texture::from_bytes(&glib::Bytes::from(bytes)).ok()
}

/// Decodes an icon (PNG, SVG and the rest), shrunk to fit `ICON_PIXELS` if it's
/// bigger. Smaller icons keep their size; they're never blown up.
pub fn icon_texture(bytes: &[u8]) -> Option<gdk::Texture> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(|loader, width, height| {
        let largest = width.max(height);
        if largest > ICON_PIXELS {
            let shrink = |side: i32| (side * ICON_PIXELS / largest).max(1);
            loader.set_size(shrink(width), shrink(height));
        }
    });
    let decoded = loader.write(bytes).and_then(|()| loader.close()).ok().and_then(|()| loader.pixbuf());
    #[allow(deprecated)] // for_pixbuf is only deprecated in newer GTK than Outpost targets.
    decoded.map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf)).or_else(|| full_texture(bytes))
}

/// Shows an icon from a local file, such as an installed app's.
pub fn show_file(image: &gtk::Image, path: Option<&Path>) {
    match path.and_then(|path| fs::read(path).ok()).and_then(|bytes| icon_texture(&bytes)) {
        Some(texture) => image.set_paintable(Some(&texture)),
        None => image.set_icon_name(Some(PLACEHOLDER)),
    }
}

fn fetch(url: &str, file: &PathBuf) -> Option<Vec<u8>> {
    if let Ok(bytes) = fs::read(file) {
        return Some(bytes);
    }
    let bytes = download::client()
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.bytes())
        .ok()?
        .to_vec();
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(file, &bytes);
    Some(bytes)
}

fn file_name(url: &str) -> String {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: i32, height: i32) -> Vec<u8> {
        let pixbuf = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, width, height).unwrap();
        pixbuf.fill(0x3366ccff);
        pixbuf.save_to_bufferv("png", &[]).unwrap()
    }

    fn size(texture: gdk::Texture) -> (i32, i32) {
        (texture.width(), texture.height())
    }

    #[test]
    fn big_icons_are_kept_at_256_pixels_at_most() {
        assert_eq!(size(icon_texture(&png(1024, 1024)).unwrap()), (256, 256));
        assert_eq!(size(icon_texture(&png(512, 256)).unwrap()), (256, 128), "shape kept");
        assert_eq!(size(icon_texture(&png(64, 64)).unwrap()), (64, 64), "small ones never grow");
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="2048" height="2048"><rect width="2048" height="2048" fill="red"/></svg>"#;
        assert_eq!(size(icon_texture(svg).unwrap()), (256, 256));
        assert!(icon_texture(b"not an image").is_none());
    }

    #[test]
    fn keeps_a_limited_number_of_icons() {
        let texture = icon_texture(&png(16, 16)).unwrap();
        let mut loaded = Loaded::default();
        for n in 0..ICONS_KEPT {
            loaded.insert(n.to_string(), texture.clone());
        }
        // Using the first icon makes the second the one unused longest.
        assert!(loaded.get("0").is_some());
        loaded.insert("new".into(), texture);
        assert_eq!(loaded.icons.len(), ICONS_KEPT);
        assert!(loaded.get("0").is_some() && loaded.get("new").is_some());
        assert!(loaded.get("1").is_none(), "the one unused longest was dropped");
    }
}
