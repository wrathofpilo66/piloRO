//! PlayRO for Android: one process runs rAthena's three servers and the game, as the iOS app (ios/host), the Steam
//! Deck (deck/host) and the Mac (mac/host, which this follows step by step) do.
//!
//! PlayROActivity (android/app, a NativeActivity) loads libplayro.so and calls `android_main` on its own thread.
//! Each server is an ELF shared object (android/servers/build-servers.sh) with its own hidden copy of rAthena's
//! globals, run here on its own thread; the game (nostalRE's client) runs on this thread with the handheld profile on
//! (the iOS UI, touch HUD, console scheme), so an Android phone plays exactly as the iPhone.
//!
//! Folders:
//! - the APK: lib/arm64-v8a (libplayro.so, the servers' .so, libc++_shared.so), assets/payload.tar (server data:
//!   conf, db, npc, the empty ragnarok.db; hud/: the iOS HUD's art; english/ and extra-data/: loose data files),
//!   assets/payload.stamp (the payload's id)
//! - internal storage (`/data/data/com.batteryshark.playro/files`, the app's own): the working directory of servers
//!   and game, as iOS's `Library/Application Support/nostalRE`: config.json, host-state.json, `app/` (the payload,
//!   unpacked when its stamp changes), `conf`, `db`, `npc` (links into `app/server`), `save/ragnarok.db` (the save:
//!   the same `player` account as iOS, so a database copied from the phone plays here), `log/` (rAthena's)
//! - external app storage (`/sdcard/Android/data/com.batteryshark.playro/files`: reachable over USB/MTP and adb, no
//!   permission needed): `game/` (the kRO client files: data.grf, official_data.grf, DATA.INI, BGM/, System/, data/;
//!   4.5 GB, so not in the APK), `logs/` (client.log, the servers' logs, stdio.log; the last launch's as *.prev.log),
//!   `saves/` (Settings > Save data's exports and imports, cloud-save.txt), `env.txt`
//!   (optional KEY=VALUE lines, read before the internal one), `photos/`
//!
//! Cloud save stays Off unless the player sets it up (Settings > Gameplay > Cloud save, or saves/cloud-save.txt).

use std::ffi::{CString, c_char, c_int};
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use winit::event_loop::EventLoop;
use winit::platform::android::EventLoopBuilderExtAndroid;
use winit::platform::android::activity::AndroidApp;

// the iOS host's portable modules, used as they are (as the Deck and the Mac do)
#[path = "../../../ios/host/src/account.rs"]
mod account;
#[path = "../../../ios/host/src/chars.rs"]
mod chars;
#[path = "../../../ios/host/src/compare.rs"]
mod compare;
#[path = "../../../ios/host/src/loadouts.rs"]
mod loadouts;
#[path = "../../../ios/host/src/query.rs"]
mod query;
#[path = "../../../ios/host/src/save_data.rs"]
mod save_data;
#[path = "../../../ios/host/src/device.rs"]
mod device;
#[path = "../../../ios/host/src/cloud_save.rs"]
mod cloud_save;
#[path = "../../../ios/host/src/walk.rs"]
mod walk;
// gd: the shared game-data package's version (PlayRO-gamedata-g<N>.zip)
#[path = "../../../ios/host/src/data_version.rs"]
#[allow(dead_code)] // the desktop folder search (beside, picked) is Windows'
mod data_version;

mod java;
mod lifecycle;
mod payload;
mod screen;

unsafe extern "C" {
    fn nostalre_login_main(argc: c_int, argv: *mut *mut c_char, log_path: *const c_char) -> c_int;
    fn nostalre_char_main(argc: c_int, argv: *mut *mut c_char, log_path: *const c_char) -> c_int;
    fn nostalre_map_main(argc: c_int, argv: *mut *mut c_char, log_path: *const c_char) -> c_int;
    fn nostalre_login_running() -> c_int;
    fn nostalre_char_running() -> c_int;
    fn nostalre_map_running() -> c_int;
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

type ServerMain = unsafe extern "C" fn(c_int, *mut *mut c_char, *const c_char) -> c_int;
type ServerRunning = unsafe extern "C" fn() -> c_int;

struct Server {
    name: &'static str,
    port: u16,
    main: ServerMain,
    running: ServerRunning,
    timeout: Duration,
}

/// iOS's ports (an app's loopback is its own on Android: no other copy can hold them)
const SERVERS: [Server; 3] = [
    Server { name: "login-server", port: 6900, main: nostalre_login_main, running: nostalre_login_running, timeout: Duration::from_secs(60) },
    Server { name: "char-server", port: 6121, main: nostalre_char_main, running: nostalre_char_running, timeout: Duration::from_secs(60) },
    Server { name: "map-server", port: 5121, main: nostalre_map_main, running: nostalre_map_running, timeout: Duration::from_secs(600) },
];

/// rAthena's thread stack (its script engine and pathfinding recurse): as on iOS
const SERVER_STACK: usize = 16 << 20;

pub(crate) struct Dirs {
    /// The unpacked payload (server/, hud/, english/, extra-data/)
    pub install: PathBuf,
    pub game: PathBuf,
    pub logs: PathBuf,
    pub support: PathBuf,
    pub save: PathBuf,
    /// External app storage (game/, saves/, photos/)
    pub external: PathBuf,
}

/// A line in logcat (tag PlayRO), for what happens before client.log exists or when it fails
pub(crate) fn logcat(text: &str) {
    let tag = c"PlayRO";
    if let Ok(text) = CString::new(text.replace('\0', " ")) {
        unsafe { __android_log_write(4, tag.as_ptr(), text.as_ptr()) };
    }
}

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    // winit allows one event loop per process: a second android_main (the activity made again in the same process)
    // cannot run the game again; the process ends and Android starts a fresh one on the next launch
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        logcat("android_main again in the same process: ending it (the next launch starts fresh)");
        lifecycle::end_process();
    }
    logcat("android_main: libplayro.so loaded, NativeActivity entry reached");
    let mut dirs = dirs(&app);
    let _ = fs::create_dir_all(&dirs.logs);
    rotate_logs(&dirs.logs);
    if std::env::var_os("NOSTALRE_STDIO").is_none() {
        redirect_stdio(&dirs.logs.join("stdio.log"));
    }
    init_logging(&dirs.logs.join("client.log"));
    install_panic_hook(&dirs.logs);
    logcat(&format!("PlayRO Android host starting; logs in {}", dirs.logs.display()));
    tracing::info!(
        "PlayRO Android host {} starting; build {}; payload {}, game {}, support {}, external {}",
        env!("CARGO_PKG_VERSION"),
        option_env!("PLAYRO_BUILD").unwrap_or("dev"),
        dirs.install.display(),
        dirs.game.display(),
        dirs.support.display(),
        dirs.external.display()
    );

    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

    load_env_file(&dirs.external.join("env.txt"));
    load_env_file(&dirs.support.join("env.txt"));
    match payload::unpack(&app, &dirs.install) {
        Ok(note) => tracing::info!("payload: {note}"),
        Err(e) => tracing::error!("payload: {e}"),
    }
    if let Err(e) = stage(&dirs) {
        tracing::error!("staging the save folder failed: {e}");
    }
    let _ = fs::create_dir_all(&dirs.game);
    find_game(&mut dirs);
    logcat(&format!("game folder: {} (readable: {})", dirs.game.display(), fs::metadata(dirs.game.join("data.grf")).map(|m| m.len() > 0).unwrap_or(false)));
    let _ = fs::create_dir_all(saves_dir(&dirs));
    let clock_24h = java::clock_24h();
    tracing::info!("clock: {}", match clock_24h { Some(true) => "24-hour", Some(false) => "12-hour", None => "unknown (24-hour)" });
    // SAFETY: no thread of ours runs yet (Android's own read none of these)
    unsafe {
        if clock_24h == Some(false) {
            std::env::set_var("NOSTALRE_CLOCK_12H", "1");
        }
        std::env::set_var("RA_KEEP_CWD", "1");
        std::env::set_var("RA_SQLITE_DIR", &dirs.save);
        std::env::set_var("NOSTALRE_HUD_DIR", dirs.install.join("hud"));
        if std::env::var_os("NOSTALRE_TOUCH_CONTROLS").is_none() {
            std::env::set_var("NOSTALRE_TOUCH_CONTROLS", "1");
        }
    }
    if let Err(e) = std::env::set_current_dir(&dirs.support) {
        tracing::error!("cannot enter {}: {e}", dirs.support.display());
    }
    save_data::apply_pending(&dirs.save);
    let saves = saves_dir(&dirs);
    SAVES.get_or_init(|| saves.clone());
    save_data::init(dirs.save.clone(), saves.clone(), shown(&saves), pick_newest, lifecycle::save_and_quit, None);
    // d31: the cloud save: Off by default; on only once the player gave a server (Settings, or saves/cloud-save.txt)
    cloud_save::init(dirs.support.clone(), dirs.save.clone(), saves.clone(), "Android", lifecycle::save_and_quit);
    cloud_save::check_local_save();
    cloud_save::at_launch();

    // the handheld profile: iOS's UI (NOSTALRE_HANDHELD=0: the desktop UI, for comparing)
    let handheld = std::env::var("NOSTALRE_HANDHELD").map_or(true, |v| v != "0");
    nostalre_client::platform::set_handheld(handheld);
    let density = app.config().density().unwrap_or(160);
    let ppp = std::env::var("NOSTALRE_PIXELS_PER_POINT").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| screen::pixels_per_point(density));
    nostalre_client::platform::set_pixels_per_point(ppp);
    tracing::info!("handheld profile: {handheld}; density {density} dpi: {ppp:.2} pixels per iPhone point");

    let player = match account::ensure(&dirs.save.join("ragnarok.db")) {
        Ok(account) => {
            tracing::info!(
                "player account '{}' (id {}, group {}){}",
                account.name,
                account.id,
                account.group,
                if account.created { ", created now" } else { "" }
            );
            Some(account)
        }
        Err(e) => {
            tracing::error!("the player account: {e}");
            None
        }
    };
    let state_path = dirs.support.join("host-state.json");
    let mut state: serde_json::Value = fs::read_to_string(&state_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));

    // the automatic login, as iOS: solo.json when there is one, else the player's account; NOSTALRE_NO_SOLO=1 shows
    // the login screen instead. A fresh save lands on character select (the game's New Character makes the first
    // one, as the Mac); NOSTALRE_DEFAULT_CHAR=1 makes a placeholder as early iOS builds did
    let solo_file = fs::read_to_string(dirs.support.join("solo.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let no_solo = std::env::var("NOSTALRE_NO_SOLO").is_ok_and(|v| v == "1");
    let auto_login = !no_solo && (solo_file.is_some() || player.is_some());
    let first_character = match &player {
        Some(p)
            if !no_solo
                && solo_file.is_none()
                && state.get("first_character").is_none()
                && std::env::var("NOSTALRE_DEFAULT_CHAR").is_ok_and(|v| v == "1") =>
        {
            matches!(account::character_count(&dirs.save.join("ragnarok.db"), p.id), Ok(0))
        }
        _ => false,
    };

    let mut ready = false;
    if std::env::var_os("NOSTALRE_NO_SERVERS").is_none() {
        let logs = dirs.logs.clone();
        let support = dirs.support.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("servers".into())
            .spawn(move || {
                let ready = start_servers(&support, &logs);
                let _ = ready_tx.send(ready);
            })
            .expect("the servers' supervisor thread");
        if auto_login {
            let started = Instant::now();
            match ready_rx.recv_timeout(SOLO_WAIT) {
                Ok(r) => {
                    ready = r;
                    tracing::info!("servers ready: {ready} after {:.1}s, starting the game", started.elapsed().as_secs_f32())
                }
                Err(_) => tracing::warn!("servers not ready in {SOLO_WAIT:?}: starting the game anyway"),
            }
        }
    } else {
        tracing::warn!("NOSTALRE_NO_SERVERS set: the in-process servers are not started");
    }

    let mut enter_char = None;
    if first_character && ready && let Some(p) = &player {
        let name = std::env::var("NOSTALRE_CHAR_NAME").unwrap_or_else(|_| capitalized(&p.name));
        match chars::create(&p.name, &p.password, &name) {
            Ok(char_id) => {
                tracing::info!("first character '{name}' (char {char_id}) made through the char server");
                state["first_character"] = serde_json::json!(char_id);
                enter_char = Some(char_id);
            }
            Err(e) => tracing::error!("making the first character '{name}': {e}"),
        }
    }

    let solo = if no_solo {
        None
    } else if let Some(solo) = solo_file {
        tracing::info!("solo.json: logging in and entering the game directly");
        Some(solo)
    } else {
        player.as_ref().map(|p| serde_json::json!({ "username": p.name, "password": p.password, "char_id": enter_char }))
    };
    if let Err(e) = write_config(&dirs, solo, &mut state) {
        tracing::error!("writing config.json failed: {e}");
    }
    if let Ok(text) = serde_json::to_string_pretty(&state) {
        let _ = fs::write(&state_path, text);
    }

    tracing::info!("starting the game");
    logcat("starting the game: creating window and wgpu device (RenderDevice::new)");
    nostalre_client::set_exit_hook(lifecycle::save_and_quit);
    // the app to the background (Home, another app, the screen off): the window loses focus, the save runs
    nostalre_client::set_focus_lost_hook(lifecycle::save_on_focus_lost);
    nostalre_client::set_compare_hook(compare::hook());
    nostalre_client::set_loadout_hooks(loadouts::hooks(dirs.save.join("ragnarok.db")));
    nostalre_client::set_query_hooks(query::hooks());
    nostalre_client::set_save_hooks(save_data::hooks());
    device::init();
    nostalre_client::set_cloud_hooks(cloud_save::hooks());
    nostalre_client::set_walk_dir_hook(walk::hook);
    cloud_save::session_started();
    // the UI scale follows the surface (rotation, a foldable) until the player picks one in Settings
    nostalre_client::platform::set_auto_ui_scale(screen::auto_ui_scale);
    // photo mode's photos into external storage's photos/
    PHOTOS.get_or_init(|| dirs.external.join("photos"));
    nostalre_client::set_photo_hook(save_photo);
    // a controller: Android's key and joystick events, folded into a snapshot by the client (input/android_pad.rs)
    nostalre_client::set_pad_source(nostalre_client::android_pad_snapshot);
    // the phone's haptics in touch play: PlayROActivity.vibrate
    nostalre_client::set_phone_haptics(java::tap);
    // the on-screen keyboard where iOS shows its own
    nostalre_client::platform::set_keyboard_hook(java::keyboard);
    // and the text being typed in a bar above it (in landscape the keyboard covers the field)
    nostalre_client::platform::set_keyboard_preview_hook(java::preview);
    java::log_safe_insets();

    let event_loop = EventLoop::builder().with_android_app(app).build().expect("winit event loop");
    nostalre_client::run(event_loop);
    tracing::info!("the game ended");
    lifecycle::save_and_stop("event loop ended");
    lifecycle::end_process();
}

fn dirs(app: &AndroidApp) -> Dirs {
    let support = std::env::var_os("NOSTALRE_SUPPORT")
        .map(PathBuf::from)
        .or_else(|| app.internal_data_path())
        .unwrap_or_else(|| PathBuf::from("/data/data/com.batteryshark.playro/files"));
    let external = app
        .external_data_path()
        .unwrap_or_else(|| PathBuf::from("/sdcard/Android/data/com.batteryshark.playro/files"));
    // env.txt in external storage may move the game folder; read here so it counts for the folders too
    let game = std::env::var_os("NOSTALRE_GAME")
        .map(PathBuf::from)
        .or_else(|| env_value(&external.join("env.txt"), "NOSTALRE_GAME").map(PathBuf::from))
        .unwrap_or_else(|| external.join("game"));
    Dirs {
        install: support.join("app"),
        game,
        // in external storage: a player (or adb) can read and send them without root
        logs: external.join("logs"),
        save: support.join("save"),
        support,
        external,
    }
}

/// Shared-storage folders a player can fill with any file manager or a USB copy (read with All files access); the
/// game-data zip (PlayRO-gamedata-g<N>.zip, shared with Windows: a PlayRO/ folder) extracted in Download lands in one of them,
/// or one level deeper (an extractor that makes a folder named after the zip): `shared_game` looks there too
const SHARED_GAME: [&str; 2] = ["/storage/emulated/0/Download/PlayRO", "/storage/emulated/0/PlayRO"];
const DOWNLOAD: &str = "/storage/emulated/0/Download";

/// data.grf is there (a stat: works in Download without All files access)
fn has_game(d: &Path) -> bool {
    fs::metadata(d.join("data.grf")).is_ok_and(|m| m.len() > 0)
}

/// data.grf opens and reads (in Download only with All files access)
fn readable_game(d: &Path) -> bool {
    use std::io::Read;
    fs::File::open(d.join("data.grf")).and_then(|mut f| f.read_exact(&mut [0u8; 16])).is_ok()
}

/// A shared folder with the game files: SHARED_GAME or a folder up to three levels under Download; of several, the
/// newest DATA-VERSION (gd: a new PlayRO-gamedata-g<N>.zip extracted beside an old one), the first of equals
fn shared_game() -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = SHARED_GAME.iter().map(PathBuf::from).filter(|d| has_game(d)).collect();
    let mut level = vec![PathBuf::from(DOWNLOAD)];
    for _ in 0..3 {
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if has_game(&p) && !found.contains(&p) {
                        found.push(p.clone());
                    }
                    next.push(p);
                }
            }
        }
        level = next;
    }
    data_version::best(&found).map(|(d, _)| d)
}

/// The game folder's music and System files open (logged: a folder another app or adb made may not be readable)
fn check_readable(game: &Path) {
    use std::io::Read;
    let first = |dir: &Path, ext: &str| -> (usize, Option<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return (0, None) };
        let files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| ext.is_empty() || x.eq_ignore_ascii_case(ext)) && p.is_file())
            .collect();
        (files.len(), files.into_iter().next())
    };
    let opens = |p: &Option<PathBuf>| {
        p.as_ref().is_some_and(|p| fs::File::open(p).and_then(|mut f| f.read_exact(&mut [0u8; 4])).is_ok())
    };
    let (bgm, bgm_first) = first(&game.join("BGM"), "mp3");
    let (sys, sys_first) = first(&game.join("System"), "");
    tracing::info!(
        "game files readable: BGM {bgm} mp3 (first opens: {}), System {sys} files (first opens: {}), DATA.INI {}",
        opens(&bgm_first),
        opens(&sys_first),
        fs::read(game.join("DATA.INI")).is_ok()
    );
}

/// The game files: the app's own folder (external app storage's game/), else the game-data zip extracted in
/// Download (needs All files access). Not readable or not found: the sheet walks the player through it (the client's
/// own "Game files needed" screen names Download/PlayRO); the next launch finds them.
fn find_game(dirs: &mut Dirs) {
    let needed = data_version::needed();
    if std::env::var_os("NOSTALRE_GAME").is_some() || readable_game(&dirs.game) {
        tracing::info!("game files: {}", dirs.game.display());
        check_readable(&dirs.game);
        check_version(&dirs.game, needed);
        return;
    }
    let access = java::all_files();
    if let Some(d) = shared_game() {
        if readable_game(&d) {
            tracing::info!("game files: {} (shared storage)", d.display());
            check_readable(&d);
            check_version(&d, needed);
            dirs.game = d;
            return;
        }
        tracing::warn!("game files: {} found but not readable (all files access: {access})", d.display());
        dirs.game = d;
        java::ask_game_files(
            "Allow access to the game files",
            "PlayRO found its game files in Download. To read them it needs access:\n\n\
             1. Tap Allow access below.\n\
             2. Turn on access for PlayRO, then go back.\n\
             3. Open PlayRO again.",
            true,
        );
        return;
    }
    tracing::warn!("game files: none in {} or Download (all files access: {access})", dirs.game.display());
    // the client's "Game files needed" screen names this folder
    dirs.game = PathBuf::from(SHARED_GAME[0]);
    let text = format!(
        "PlayRO needs its game files (about 4.8 GB), the second download beside the app: \
         {}. You download it once; app updates do not need it again.\n\n\
         1. Put the zip in this phone's Download folder.\n\
         2. In the Files app, tap the zip and choose Extract (it makes Download/PlayRO).\n\
         {}\
         {}. Open PlayRO again.",
        data_version::zip_name(needed),
        if access { "" } else { "3. Tap Allow access below and turn on access for PlayRO.\n" },
        if access { 3 } else { 4 }
    );
    java::ask_game_files("Game files needed", &text, !access);
}

/// gd: the game files are at least the version this app needs (DATA-VERSION; none = g1), else the sheet names the
/// zip to download (the game still starts: an older package only lacks what the app added)
fn check_version(game: &Path, needed: u32) {
    let found = data_version::of(game);
    match data_version::too_old(found, needed) {
        None => tracing::info!("game data g{found} (needs g{needed}): ok"),
        Some(text) => {
            tracing::error!("game data g{found} is too old (needs g{needed}: {})", data_version::zip_name(needed));
            java::ask_game_files(
                "Game files too old",
                &format!("{text}\n\nOn this phone: extract it in Download (it replaces Download/PlayRO), then open PlayRO again."),
                false,
            );
        }
    }
}

fn env_value(path: &Path, key: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()?
        .lines()
        .filter_map(|l| l.trim().split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_string())
}

fn rotate_logs(logs: &Path) {
    let Ok(entries) = fs::read_dir(logs) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".log")
            && !stem.ends_with(".prev")
        {
            let _ = fs::rename(&path, logs.join(format!("{stem}.prev.log")));
        }
    }
}

fn redirect_stdio(path: &Path) {
    use std::os::fd::AsRawFd;
    if let Ok(file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        unsafe {
            libc::dup2(file.as_raw_fd(), 1);
            libc::dup2(file.as_raw_fd(), 2);
        }
    }
}

fn init_logging(path: &Path) {
    let Ok(file) = fs::File::create(path) else {
        logcat(&format!("cannot write {}", path.display()));
        return;
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info,winit=error,wgpu_core=warn,wgpu_hal=warn,naga=warn")
            }),
        )
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init()
        .ok();
}

fn install_panic_hook(logs: &Path) {
    let report = std::panic::take_hook();
    let crash_log = logs.join("crash.log");
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        let text = format!("panic: {info}\n");
        let _ = fs::write(&crash_log, &text);
        if let Ok(text) = CString::new(text.replace('\0', " ")) {
            unsafe { __android_log_write(6, c"PlayRO".as_ptr(), text.as_ptr()) };
        }
        report(info);
    }));
}

fn load_env_file(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else { return };
    for (key, value) in text.lines().filter_map(|line| line.trim().split_once('=')) {
        if key.trim().starts_with('#') {
            continue;
        }
        tracing::info!("{}: {}={}", path.display(), key.trim(), value.trim());
        // SAFETY: before any thread of ours starts
        unsafe { std::env::set_var(key.trim(), value.trim()) };
    }
}

/// The servers' working directory: conf/db/npc linked into the unpacked payload (made again each launch), a writable
/// database copied once, rAthena's log folder
fn stage(dirs: &Dirs) -> std::io::Result<()> {
    fs::create_dir_all(&dirs.support)?;
    fs::create_dir_all(&dirs.save)?;
    fs::create_dir_all(dirs.support.join("log"))?;
    let server = dirs.install.join("server");
    for name in ["conf", "db", "npc"] {
        let link = dirs.support.join(name);
        if let Ok(meta) = fs::symlink_metadata(&link) {
            if meta.file_type().is_symlink() || meta.is_file() {
                fs::remove_file(&link)?;
            } else {
                fs::remove_dir_all(&link)?;
            }
        }
        std::os::unix::fs::symlink(server.join(name), &link)?;
    }
    let db = dirs.save.join("ragnarok.db");
    if !db.exists() {
        fs::copy(server.join("ragnarok.db"), &db)?;
        tracing::info!("new database {}", db.display());
    }
    Ok(())
}

/// The game folder's archives in the order the game reads them (as iOS and the Mac)
fn archives(game: &Path) -> Vec<PathBuf> {
    let mut numbered: Vec<(u32, String)> = fs::read_to_string(game.join("DATA.INI"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some((key.trim().parse().ok()?, value.trim().to_string()))
        })
        .filter(|(_, name)| !name.is_empty())
        .collect();
    numbered.sort_by_key(|(order, _)| *order);
    let mut names: Vec<String> = numbered.into_iter().map(|(_, name)| name).collect();
    if names.is_empty() {
        names.push("data.grf".into());
    }
    if game.join("official_data.grf").is_file() && !names.iter().any(|n| n.eq_ignore_ascii_case("official_data.grf")) {
        names.push("official_data.grf".into());
    }
    names.into_iter().map(|name| game.join(name)).collect()
}

/// config.json as the iOS host writes it: what the game saved stays; the game files, the local login server, the
/// automatic login, full screen and (unless the player chose one) the UI scale are set
fn write_config(dirs: &Dirs, solo: Option<serde_json::Value>, state: &mut serde_json::Value) -> std::io::Result<()> {
    use serde_json::{Value, json};
    let path = dirs.support.join("config.json");
    let mut config: Value = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let archives = archives(&dirs.game);
    for archive in &archives {
        if !archive.is_file() {
            tracing::warn!("{} is missing: copy the kRO client files into {} (BUILDING.md, Android)", archive.display(), dirs.game.display());
        }
    }
    let map = config.as_object_mut().expect("an object");
    map.insert("grf_paths".into(), Value::Array(archives.iter().map(|p| Value::String(p.display().to_string())).collect()));
    map.insert("bgm_path".into(), Value::String(dirs.game.join("BGM").display().to_string()));
    map.insert("install_dir".into(), Value::String(dirs.game.display().to_string()));
    map.insert(
        "data_dir".into(),
        match loose_files(dirs) {
            Some(mirror) => Value::String(mirror.display().to_string()),
            None => Value::Null,
        },
    );
    map.insert("fullscreen".into(), Value::Bool(true));
    match std::env::var("NOSTALRE_UI_SCALE").ok().and_then(|v| v.parse::<f64>().ok()) {
        Some(forced) => {
            tracing::info!("UI scale: {forced}% (NOSTALRE_UI_SCALE)");
            map.insert("dpi_scale".into(), json!(forced));
            screen::set_auto(None, dirs.support.join("host-state.json"));
        }
        None => {
            // the surface is not known before winit's window: the last one seen (host-state.json), else a 1080p
            // phone's; the client's auto hook corrects it on the first frame
            let scale = state.get("dpi_scale").and_then(Value::as_f64).unwrap_or(150.0);
            let written = state.get("dpi_scale").and_then(Value::as_f64);
            let current = map.get("dpi_scale").and_then(Value::as_f64);
            let ours = match (current, written) {
                (None, _) => true,
                (Some(c), Some(w)) => c == w,
                (Some(_), None) => false,
            };
            if ours {
                map.insert("dpi_scale".into(), json!(scale));
                state["dpi_scale"] = json!(scale);
                tracing::info!("UI scale: {scale}% to start (automatic: follows the screen)");
                screen::set_auto(Some(scale), dirs.support.join("host-state.json"));
            } else {
                tracing::info!("UI scale: the player's {}% kept", current.unwrap_or_default());
                screen::set_auto(None, dirs.support.join("host-state.json"));
            }
        }
    }
    if std::env::var("NOSTALRE_MUTE").is_ok_and(|v| v == "1") {
        map.insert("bgm_enabled".into(), Value::Bool(false));
        map.insert("sfx_enabled".into(), Value::Bool(false));
        tracing::info!("NOSTALRE_MUTE: music and sound effects off");
    }
    map.insert("login_servers".into(), json!([{ "name": "PlayRO", "host": "127.0.0.1", "port": SERVERS[0].port }]));
    let auto_login = solo.is_some();
    match solo {
        Some(solo) => {
            map.insert("solo".into(), solo);
        }
        None => {
            map.remove("solo");
        }
    }
    let text = serde_json::to_string_pretty(&config).expect("json");
    let mut file = fs::File::create(&path)?;
    file.write_all(text.as_bytes())?;
    tracing::info!("config.json: grf_paths {:?}, automatic login {auto_login}", archives);
    Ok(())
}

/// The loose data/ files under their decoded names (as the Mac's loose_files): the game folder's own first, then the
/// English translation and the extra data the APK carries. A name already linked keeps its first file.
fn loose_files(dirs: &Dirs) -> Option<PathBuf> {
    let roots: Vec<PathBuf> = [dirs.game.join("data"), dirs.install.join("english/data"), dirs.install.join("extra-data/data")]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    if roots.is_empty() {
        return None;
    }
    let mirror = dirs.support.join("loose-data");
    let _ = fs::remove_dir_all(&mirror);
    for loose in roots {
        let mut linked = 0;
        let mut stack = vec![loose.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Ok(relative) = path.strip_prefix(&loose) else { continue };
                let decoded = loose_names::decoded(&relative.to_string_lossy());
                let link = mirror.join(&decoded);
                if let Some(parent) = link.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if std::os::unix::fs::symlink(&path, &link).is_ok() {
                    linked += 1;
                }
            }
        }
        tracing::info!("loose data files: {linked} from {} linked under their decoded names", loose.display());
    }
    Some(mirror)
}

fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map(|c| c.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default()
}

const SOLO_WAIT: Duration = Duration::from_secs(30);
const MAP_CONNECT_WAIT: Duration = Duration::from_secs(120);

/// Each server's main returned (its final save done): login, char, map, as `SERVERS`
pub(crate) static SERVER_ENDED: [std::sync::atomic::AtomicBool; 3] = [const { std::sync::atomic::AtomicBool::new(false) }; 3];
/// The servers were started (the shutdown waits on them only then)
pub(crate) static SERVERS_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn start_servers(support: &Path, logs: &Path) -> bool {
    // a port taken would make rAthena exit() the whole process
    for server in &SERVERS {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, server.port);
        if let Err(e) = TcpListener::bind(addr) {
            tracing::error!("port {} for the {} is taken ({e}): the in-process servers are not started", server.port, server.name);
            return false;
        }
    }
    SERVERS_STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
    for (index, server) in SERVERS.iter().enumerate() {
        let started = Instant::now();
        let exe = support.join(server.name);
        let log = logs.join(format!("{}.log", server.name));
        let name = server.name;
        let main = server.main;
        let thread = std::thread::Builder::new()
            .name(server.name.into())
            .stack_size(SERVER_STACK)
            .spawn(move || {
                let arg0 = CString::new(exe.display().to_string()).expect("path");
                let log = CString::new(log.display().to_string()).expect("path");
                let arg0 = arg0.into_raw();
                let argv = Box::leak(Box::new([arg0, std::ptr::null_mut()]));
                let status = unsafe { main(1, argv.as_mut_ptr(), log.as_ptr()) };
                SERVER_ENDED[index].store(true, std::sync::atomic::Ordering::SeqCst);
                if status == 0 {
                    tracing::info!("{name} stopped with status 0");
                } else {
                    tracing::warn!("{name} stopped with status {status}");
                }
            })
            .expect("a server thread");
        tracing::info!("{} started", server.name);
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, server.port);
        loop {
            if TcpStream::connect_timeout(&addr.into(), Duration::from_millis(200)).is_ok() {
                tracing::info!(
                    "{} listens on {} after {:.1}s (main loop running: {})",
                    server.name,
                    server.port,
                    started.elapsed().as_secs_f32(),
                    unsafe { (server.running)() } != 0
                );
                break;
            }
            if thread.is_finished() {
                tracing::error!("{} ended before opening port {}", server.name, server.port);
                return false;
            }
            if started.elapsed() > server.timeout {
                tracing::error!("{} did not open port {} in {:?}", server.name, server.port, server.timeout);
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    tracing::info!("all three servers listen");
    let started = Instant::now();
    let map_log = logs.join("map-server.log");
    while started.elapsed() < MAP_CONNECT_WAIT {
        if fs::read_to_string(&map_log).is_ok_and(|text| text.contains("connected to char-server")) {
            tracing::info!("map-server connected to char-server {:.1}s after its port opened: servers ready", started.elapsed().as_secs_f32());
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::error!("map-server not connected to char-server in {MAP_CONNECT_WAIT:?}");
    false
}

/// Where exports go and imports come from: external app storage's saves/ (USB/MTP, adb)
fn saves_dir(dirs: &Dirs) -> PathBuf {
    std::env::var_os("NOSTALRE_SAVES").map(PathBuf::from).unwrap_or_else(|| dirs.external.join("saves"))
}

/// A folder as the player finds it over USB: from Android/ on
fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    match text.find("/Android/") {
        Some(i) => text[i + 1..].to_string(),
        None => text,
    }
}

/// Import save: the newest .db in saves/ (no file picker in a NativeActivity, as the Deck)
fn pick_newest() {
    let Some(dir) = SAVES.get() else { return };
    match save_data::newest_in(dir) {
        Some(path) => save_data::picked(&path),
        None => save_data::failed(&format!("Import: put a save (.db) in {} first.", shown(dir))),
    }
}

static SAVES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
static PHOTOS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Photo mode: external storage's photos/PlayRO-<date>-<time>.png
fn save_photo(png: Vec<u8>) -> Result<String, String> {
    let dir = PHOTOS.get().cloned().ok_or("no photos folder")?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    };
    let path = dir.join(format!("PlayRO-{stamp}.png"));
    fs::write(&path, png).map_err(|e| e.to_string())?;
    Ok(shown(&path))
}
