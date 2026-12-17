# Outpost build log

Session of 9–10 October 2026. Built Outpost from an empty folder to a working,
packaged app store for AppImages, following the phases in [CLAUDE.md](CLAUDE.md).

## Where things stand

| Phase | Status |
|---|---|
| 1. Local manager | Done, committed |
| 2. Index repo | Done, live at https://cmumby.github.io/outpost-index/index.json |
| 3. Store UI | Done, committed |
| 4. Updates | Done, committed |
| 5. Ship it | Done. Releases at https://github.com/cmumby/outpost/releases (latest v0.7.2) |

**Tested on this machine:** the AppImage's layout after the theme fix, the
welcome screen, and **Move**, which put Outpost at `~/Applications/Outpost.AppImage`.

## Decisions made

- **App ID:** `io.github.cmumby.Outpost` (GitHub user `cmumby`).
- **Reinstalling replaces** the existing copy. No side-by-side versions.
- **UI:** plain gtk4-rs + libadwaita, no relm4. Screens built in Rust code.
- **Index:** separate public repo `cmumby/outpost-index`. Curated apps are TOML
  files in `curated/`. The build script is stdlib-only Python, run hourly by a
  GitHub Action and published to GitHub Pages.
- **Featured = curated** for now. A separate `featured = true` flag may be needed
  once there are dozens of curated apps.
- **Icon:** option A, the watchtower with a blue download flag (chosen from three
  sketches). Files are in `data/icons/`.
- **Release builds** target Ubuntu 24.04 (libadwaita 1.5, GTK 4.14), so the
  AppImage runs on 24.04 and newer.
- **Background checks** only run while the store is open (v1).
- **No dock badge**; the update count shows on the Installed tab only.

## Dependencies added

`gtk4`, `libadwaita`, `serde`, `serde_json`, `directories`, `reqwest` (blocking,
built-in TLS), `gio-unix` (needed to launch apps through their desktop entry),
`sha2`. Packaging tools (linuxdeploy and its GTK plugin) are downloaded into
`target/` by the build script and are not dependencies.

## What was built

### Phase 1: local manager (`6fb866d`, `8b922a6`)
- `outpost install <file|url>`, `outpost list`, `outpost uninstall <id>`.
- Installs into `~/Applications/<id>.AppImage`. Pulls only the `.desktop` file
  and icon out of the AppImage (`--appimage-extract <pattern>`, no FUSE needed),
  following symlinks inside the image. Writes `outpost-<id>.desktop` and the icon
  into hicolor. Tracks everything in `~/.local/share/outpost/installed.json`.
- Downloads show progress. A libfuse2 check prints the right install command
  for the distro.

### Phase 2: index (`outpost-index` repo)
- `scripts/build_index.py` merges AppImageHub's feed (about 3,000 apps) with
  `curated/`. It looks up latest releases through GitHub GraphQL, 50 repos per
  request, and picks one AppImage per architecture.
- It reuses GitHub's own SHA-256 digests. Otherwise it hashes files itself, up to
  2 GB per run, remembering earlier results via the previously published index.
- Result: about 2,300 installable apps, a 1.8 MB index (380 KB compressed),
  about 6 minutes per full run.
- Curated so far: LocalSend, Photocraft, Upscayl, Zen Browser (plus Outpost,
  unpushed).

### Phase 3: store UI (`e410cca`)
- Explore tab (Featured, Categories, search), app pages, Installed tab.
- Install runs on a background thread with a progress bar. Uninstall asks first.
  Open launches through the app's desktop entry.
- The index is cached with ETags, so the store works offline.

### Phase 4: updates (`0a630ba`)
- Re-checks the index every 15 minutes while open. `OUTPOST_CHECK_INTERVAL`
  (seconds) shortens this for testing.
- Installed tab shows an update count badge, an Updates section and Update All.
- Desktop notification when a new update appears while the window is in the
  background, once per update.
- Store downloads are checked against the index's SHA-256 and refused on mismatch.
- Outpost writes its own launcher entry, which GNOME needs before it will show
  notifications.

### Phase 5: ship it
- `packaging/build-appimage.sh` builds `target/appimage/Outpost-<arch>.AppImage`
  (35 MB) with GTK 4 and libadwaita bundled.
- `.github/workflows/release.yml` builds x86_64 and ARM on Ubuntu 24.04 when a
  `v*` tag is pushed, and publishes a GitHub release.
- Self-update: when running as an AppImage and the index has a newer Outpost, a
  banner offers Update. It downloads, verifies, swaps the file, then offers Restart.
- Welcome screen on first run. It can move Outpost from Downloads into
  `~/Applications/Outpost.AppImage` and restart from there. If the welcome screen
  is skipped, a banner offers the same move.

## Problems found and fixed

- **Launcher icon didn't appear after install.** GTK only re-scans an icon theme
  when the theme folder's own timestamp changes. Outpost now bumps it after
  adding or removing icons.
- **Catalogue failed to load.** 112 AppImageHub entries have `null` categories.
  The index script now drops them, and the store skips any single broken entry
  instead of rejecting the whole catalogue.
- **GitHub "403" during index builds.** These were GitHub's secondary rate
  limits. The script now waits and retries.
- **Concurrent installs could collide.** Scratch files now get unique names, and
  `installed.json` changes take turns behind a lock.
- **Window froze after the update notification.** VSCodium (Electron) sets
  `GDK_BACKEND=x11` for programs started from its terminal, and GTK 4 windows can
  stop redrawing under XWayland. Outpost now removes that setting when Wayland
  is available.
- **AppImage looked unstyled** (no spacing around icons, squashed rows). The
  linuxdeploy GTK plugin's startup script forces `GTK_THEME` and
  `GDK_BACKEND=x11`. The build script now deletes both lines before packaging.

## Next steps

1. Look into GNOME's Open Desktop Ratings Service (ODRS) for ratings and reviews:
   its terms for other app stores, its API, and how many of our apps it covers.
2. Decide what Featured should be: dropped, automatic (weekly rotating picks of
   verified apps), or manual as now (`featured = true`).
3. Read names, categories and screenshots from inside each AppImage, so followed
   apps get categories and correctly capitalized names.
4. Find a usable screenshot for LocalSend (its official ones are WebP).

## Testing notes

- Network tests run only on request: `cargo test -- --ignored`.
- To fake an available update: edit the app's `"version"` in
  `~/.local/share/outpost/installed.json`.
- To see the welcome screen again: `rm ~/.local/share/outpost/welcomed`.
- Only one copy of Outpost runs at a time. A second launch hands over to the
  open window.
- Apps installed with the command line (Upscayl, LocalSend on this machine)
  don't get store updates, because they aren't linked to a store entry.
  Reinstalling them from the store fixes that.

### After Phase 5: screenshots (v0.2.0)
- The index carries AppImageHub's screenshots (3,017 of about 3,050 apps have
  one) as `screenshot_urls`. Curated files can list `screenshots`, falling back
  to AppImageHub's. Photocraft has its official demo screenshot.
- App pages show screenshots in a carousel under the Install button, with arrow
  buttons and dots when there's more than one. They load on demand and are
  cached on disk.
- About one AppImageHub screenshot link in eight is broken (404). The screenshot
  area stays hidden until an image actually loads, and failed ones are dropped,
  so those apps show no empty frame.
- Upscayl has two screenshots and Zen Browser one, added in their curated files.

### v0.3.0: less manual curation, and fixes outside Ubuntu/GNOME
- Self-update from v0.1.0 to v0.2.0 worked on this machine.
- `outpost-index` gained `follow.toml`: every AppImage-publishing repo under a
  followed GitHub account is included, verified, with its icon found in the
  repo. `owners = ["storytold"]` brought in all 12 Craft apps.
- Every app carries GitHub stars and its latest release date. The home page adds
  New & Updated and Popular, worked out automatically; Featured shows only
  curated apps with `featured = true`.
- Opening apps failed on CachyOS: the bundled GIO looked for its launch helper at
  Debian's path. The AppImage now ships the helper and points GIO at it, and apps
  Outpost opens no longer inherit the AppImage's GTK settings.
- Icons were missing on KDE: Outpost now uses its own `outpost-` named copies of
  the Adwaita icons it needs (`data/icons/fallback/`).
- Running `cargo run` no longer points the launcher away from the installed
  AppImage.

### v0.3.1: icons readable in dark mode
- The `outpost-` interface icons showed dark grey in dark mode in the AppImage.
  The AppImage's older GTK (Ubuntu 24.04's) only recolors symbolic icons loaded
  the standard way, not loose files on an icon search path. The icons are now
  compiled into the program as a GTK resource (`build.rs`, using the
  `glib-build-tools` build dependency), which every GTK version recolors.

### v0.3.2: SVG icons on CachyOS
- v0.3.1 still showed "image missing" for every SVG icon on CachyOS, GTK's own
  included. GTK's debug output: "Unable to load image-loading module:
  libpixbufloader-svg.so: cannot open shared object file". The bundled loader list
  names loaders by bare file name and leaves finding them to the system's library
  loader, which works on Ubuntu but not on CachyOS. The AppImage now writes a copy
  of the list with full paths at startup (`$XDG_RUNTIME_DIR/outpost-pixbuf-loaders.cache`).
- Also from debugging: the AppImage no longer loads the system's GIO plugins
  (gvfs) and ships without GTK's video plugin (GStreamer), both of which printed
  "undefined symbol" errors against the bundled GLib on Ubuntu 26.04.
- Debugging tip: `G_MESSAGES_DEBUG=all ~/Applications/Outpost.AppImage` prints
  GTK's reasons for icons failing to load.

### v0.4.0: apps folder, Settings, About, stars and downloads
- One apps folder for all apps: `~/Applications` by default, chosen on the welcome
  screen and changeable in Settings (saved in `~/.config/outpost/settings.json`).
  Folders are created if missing and checked before use: Outpost must be able to
  write there, and programs must be able to run there (not read-only, not mounted
  `noexec`, not a drive that can't mark files executable).
- Changing the folder moves every installed AppImage there, and Outpost itself if
  it lived in the old folder, updating launcher entries. Apps outside the folder
  are also gathered at startup, so a hand-edited settings.json works too.
- Header menu with Settings (Ctrl+,) and About Outpost. The version shows in both,
  and `outpost --version` prints it.
- App pages show GitHub stars and downloads of the latest version; the index now
  carries `downloads` for every app.
- A GitHub Pages publish timed out once. Re-running the failed run doesn't work
  (it finds two uploaded copies of the site); start a fresh run instead
  (`gh workflow run build-index.yml --repo cmumby/outpost-index`).

### v0.5.0: What's New for updates
- Clicking an app under Updates on the Installed tab opens "What's New in
  <app> <version>": the latest release's notes, Update, and View on GitHub.
- The index publishes each app's latest release notes as `notes/<id>.md` next
  to `index.json` (kept out of the catalogue so it stays small; Outpost fetches
  them only when opened). Notes over 20,000 characters are cut short.
- A small Markdown reader lays notes out as headings, spaced bullet points,
  paragraphs and code. GitHub's generated "by @someone in <link>" credits are
  dimmed, and pull request and compare links shortened (#7155, v1.0...v1.1).
- Outpost tries the notes file even if its saved catalogue predates the notes.

### v0.5.1: Fixes
- What's New no longer freezes the AppImage for seconds while it lays out long
  notes. The GTK 4.14 bundled in the AppImage re-measured every line inside a
  `gtk::Stack`; a plain box fixed it (3.6 s to about 0.2 s). Running from source
  uses the system's newer GTK, so the slowness showed only in the AppImage. When
  testing from source, quit every running Outpost first: a second copy just
  brings up the one already open.
- Installed rows without a store page keep their Open button lined up with the
  others.

### v0.5.2: Update progress, and Update All fix
- Rows under Updates show progress: the Update button becomes a progress bar
  in a slot of the same width (so rows stay lined up), and the subtitle says
  "Downloading… 42%" or "Installing…".
- Update All could fail with "Couldn't check <folder>: No such file or
  directory". Each install checks the apps folder with a small test file, and
  every check used the same name, so one install deleted it while another was
  still checking. Each check now uses its own file.

### v0.6.0: Featured slideshow, and cleaner text everywhere
- Explore opens with a Featured slideshow: big slides against a deep shade of
  each app's icon color (worked out from the icon's most common vivid hue),
  moving along on their own. Arrows (each side's whole strip is the button),
  dots, and a pause button that's remembered.
- Slides: every hand-picked (`featured`) app first, then the slots left split
  between Popular and New & Updated, Popular taking the odd one, each badged.
  If one list runs out the other fills in; no app twice; apps need an icon.
- Settings → Featured Slideshow: seconds per slide (3–30, default 6) and number
  of recommendations (1–10, default 5), applied straight away.
- The index cleans text as it's built: AppImageHub's HTML descriptions become
  simple Markdown and summaries plain text (they showed "<p>…" before). The
  index's tests run before every build.
- App pages lay out descriptions like release notes. The Markdown reader now
  handles tables, underlined headings, HTML (kept as text and links instead of
  dropping the line), quotes and GitHub alerts, badges, entities, escapes,
  `__bold__`, `~~strike~~`, checklists and common emoji codes. Checked against
  every published note and description (`OUTPOST_NOTES_DIR=<folder> cargo test
  -- --ignored`).

### v0.7.0: AppImages Outpost didn't install
- Installed lists "Found in Your Apps Folder": AppImages sitting in the apps
  folder that Outpost didn't install (copied in by hand, say). It looks again
  each time the tab opens. Each shows its own name and icon, and has Add (desktop
  entry, icon, and update checks when the catalogue knows the app), Hide, and
  Delete (asks first; removes the file for good). Add All adds the lot.
- A file that can't run yet shows a dim icon and a small ▶ to allow it to run,
  without adding it to Outpost.
- Settings → "Add AppImages found in the apps folder" (off by default) adds new
  ones automatically. A second copy of an installed app isn't added; the row
  says why.
- Rows without a store page keep their buttons lined up with the rest.

### v0.7.1: Dock icons for every app
- Some apps (TMOG, for one) showed their raw ID and no icon in the dock. Wayland
  docks match a window to its launcher entry by the entry's file name, and Outpost
  called every entry `outpost-<id>.desktop`. Entries are now named after the app's
  own ID (`com.tmog.taskmanager.desktop`), and existing ones are renamed once at
  startup. A name that belongs to something else (a system-wide app, or another
  launcher entry) is never taken; those keep the `outpost-` name.

### v0.7.2: Less memory for icons
- Icons were kept in memory at full size (up to 1024 px, about 4 MB each) for
  the whole session, so browsing pushed Outpost towards half a gigabyte. Icons
  are now kept at 256 px at most (still sharp on 2× screens; drawn at the same
  sizes as before), decoded in the background, and at most 500 stay in memory,
  the one unused longest making way (it reloads from the disk cache).
