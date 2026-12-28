//! The tray icon with the six most recently played games, Open and Quit.
//!
//! - Windows (tray-icon): the light or dark icon per taskbar theme,
//!   double-click shows the window, right-click opens the app's own menu
//!   window (tray_menu.rs): "Recent games" over the games with their icons,
//!   then Open and Quit.
//! - Linux (ksni): a StatusNotifierItem over D-Bus. Its own thread serves
//!   it, so the winit loop needs no GTK. Click (Activate) shows the window,
//!   right-click shows the menu; the host fetches the menu over dbusmenu.

use hydra_db::{Db, keys};
use serde_json::Value;

/// A recently played game in the menu.
#[derive(Clone)]
#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
struct RecentGame {
    label: String,
    executable: String,
    /// `customIconUrl`, else `iconUrl`.
    #[cfg_attr(not(windows), allow(dead_code))]
    icon_url: Option<String>,
}

/// The six most recently played games with an executable.
#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
fn recent_games(db: &Db) -> Vec<RecentGame> {
    let mut games: Vec<Value> = db
        .entries_where::<Value>(keys::GAMES, |_, g| {
            g.get("isDeleted").and_then(Value::as_bool) != Some(true)
                && g.get("executablePath")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.is_empty())
                && g.get("lastTimePlayed").is_some_and(|v| !v.is_null())
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(_, game)| game)
        .collect();
    let played = |g: &Value| {
        g.get("lastTimePlayed")
            .and_then(Value::as_str)
            .and_then(hydra_core::library::parse_iso_millis)
            .unwrap_or(0)
    };
    games.sort_by_key(|g| std::cmp::Reverse(played(g)));
    games
        .into_iter()
        .take(6)
        .map(|g| {
            let text = |k: &str| {
                g.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let icon_url = ["customIconUrl", "iconUrl"]
                .into_iter()
                .map(text)
                .find(|url| !url.is_empty());
            RecentGame {
                label: label(&text("title")),
                executable: text("executablePath"),
                icon_url,
            }
        })
        .collect()
}

/// The title, cut at 32 characters (the menu grows to fit it).
#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
fn label(title: &str) -> String {
    const MAX: usize = 32;
    if title.chars().count() > MAX {
        format!("{}…", title.chars().take(MAX).collect::<String>())
    } else {
        title.to_string()
    }
}

/// The menu actions, run on the UI thread.
#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Open,
    Game(String),
    Quit,
}

#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn run(action: Action, cx: &mut gpui::App) {
    super::analytics::pressed(match action {
        Action::Open => "tray_open",
        Action::Game(_) => "tray_game",
        Action::Quit => "tray_quit",
    });
    match action {
        // the main window shows (or a new one opens)
        Action::Open => crate::services::deeplink::show_main_window(cx),
        // the game's executable opens
        Action::Game(executable) => {
            let _ = std::thread::Builder::new()
                .name("tray-open-game".into())
                .spawn(move || {
                    if !hydra_launch::open_path(&executable) {
                        log::error!("Failed to open {executable}");
                    }
                });
        }
        Action::Quit => {
            super::main_window::quit(cx);
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    use gpui::RenderImage;
    use image::RgbaImage;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use crate::app;
    use crate::services::tray_menu::{self, MenuGame};

    static TRAY_ICON: &[u8] = include_bytes!("../../../../resources/tray-icon.png");
    static TRAY_ICON_DARK: &[u8] = include_bytes!("../../../../resources/tray-icon-dark.png");

    thread_local! {
        static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
        /// The menu's games, as the last refresh read them, with their icons'
        /// URLs (the icons join them as they load).
        static GAMES: RefCell<Vec<(MenuGame, Option<String>)>> = const { RefCell::new(Vec::new()) };
        /// The icons loaded so far, by URL, ready to draw.
        static RENDERED: RefCell<HashMap<String, Arc<RenderImage>>> = RefCell::new(HashMap::new());
    }

    /// Whether the taskbar is dark (it gets the light icon).
    fn taskbar_is_dark() -> bool {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
            .and_then(|key| key.get_value::<u32, _>("SystemUsesLightTheme"))
            .map(|light| light == 0)
            .unwrap_or(true)
    }

    fn icon() -> Option<Icon> {
        let bytes = if taskbar_is_dark() {
            TRAY_ICON
        } else {
            TRAY_ICON_DARK
        };
        let image = image::load_from_memory(bytes).ok()?.into_rgba8();
        let (width, height) = image.dimensions();
        Icon::from_rgba(image.into_raw(), width, height).ok()
    }

    /// The menu draws game icons at 16px; 32px stays sharp up to 200%.
    const ICON_PX: u32 = 32;

    /// Game icons by URL (None: it failed to load), kept for later menus.
    static ICONS: LazyLock<Mutex<HashMap<String, Option<RgbaImage>>>> =
        LazyLock::new(Default::default);

    /// A game's icon at ICON_PX, through the image cache. Blocking: call it
    /// from a loader thread.
    fn game_icon(http: &reqwest::blocking::Client, url: &str) -> Option<RgbaImage> {
        if let Some(icon) = ICONS.lock().unwrap_or_else(|e| e.into_inner()).get(url) {
            return icon.clone();
        }
        let source: hydra_media::images::Source = match url.strip_prefix("local:") {
            Some(path) => std::path::PathBuf::from(path).into(),
            None if url.starts_with("http") => url.to_string().into(),
            None => std::path::PathBuf::from(url).into(),
        };
        let icon = hydra_media::images::fetch(http, &source)
            .and_then(|bytes| hydra_media::images::open_bytes(&bytes))
            .map(|img| {
                img.resize_to_fill(ICON_PX, ICON_PX, image::imageops::FilterType::Lanczos3)
                    .into_rgba8()
            });
        ICONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.to_string(), icon.clone());
        icon
    }

    pub fn init() {
        // no native menu: a right-click opens the app's own (tray_menu.rs)
        let tray = TrayIconBuilder::new()
            .with_tooltip("Hydra Launcher")
            .with_menu_on_left_click(false);
        let tray = match icon() {
            Some(icon) => tray.with_icon(icon),
            None => tray,
        };
        match tray.build() {
            Ok(tray) => TRAY.with(|t| *t.borrow_mut() = Some(tray)),
            Err(error) => {
                log::error!("Failed to create the tray icon: {error}");
                return;
            }
        }
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| match event {
            // double-click: show the window
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => crate::ui_thread::invoke(crate::services::deeplink::show_main_window),
            // right-click: the menu at the pointer
            TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                position,
                ..
            } => {
                let at = (position.x, position.y);
                crate::ui_thread::invoke(move |cx| {
                    let games =
                        GAMES.with(|g| g.borrow().iter().map(|(game, _)| game.clone()).collect());
                    tray_menu::show(at, games, cx);
                });
            }
            _ => {}
        }));
        refresh();
    }

    /// The latest refresh: an older one that finishes after it is dropped.
    static REFRESHES: AtomicU64 = AtomicU64::new(0);

    /// Read the recent games again, off the UI thread: every library the
    /// shell applies refreshes them, and reading every game record there
    /// stalls frames.
    /// The games show at once with the icons already loaded; the others
    /// load on their own and join them, so a slow icon host never holds the
    /// list back.
    pub fn refresh() {
        if !available() {
            return;
        }
        let asked = REFRESHES.fetch_add(1, Ordering::Relaxed) + 1;
        let db = app::db();
        crate::ui_thread::spawn(
            "tray-games",
            move || super::recent_games(&db),
            move |games, _| {
                if REFRESHES.load(Ordering::Relaxed) != asked {
                    return;
                }
                let games: Vec<(MenuGame, Option<String>)> = games
                    .into_iter()
                    .map(|game| {
                        let icon = game
                            .icon_url
                            .as_ref()
                            .and_then(|url| RENDERED.with(|r| r.borrow().get(url).cloned()));
                        let entry = MenuGame {
                            label: game.label.into(),
                            executable: game.executable,
                            icon,
                        };
                        (entry, game.icon_url)
                    })
                    .collect();
                let missing: HashSet<String> = games
                    .iter()
                    .filter(|(game, _)| game.icon.is_none())
                    .filter_map(|(_, url)| url.clone())
                    // one that failed isn't tried again
                    .filter(|url| {
                        !ICONS
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains_key(url)
                    })
                    .collect();
                GAMES.with(|g| *g.borrow_mut() = games);
                for url in missing {
                    load_icon(url);
                }
            },
        );
    }

    /// Loads one game icon and puts it on the menu's games that show it.
    fn load_icon(url: String) {
        app::loader().run(move |http| {
            let Some(icon) = game_icon(http, &url) else {
                return;
            };
            crate::ui_thread::invoke(move |cx| {
                let icon = crate::images::render_image(icon);
                RENDERED.with(|r| r.borrow_mut().insert(url.clone(), icon.clone()));
                let mut executables = Vec::new();
                GAMES.with(|g| {
                    for (game, game_url) in g.borrow_mut().iter_mut() {
                        if game_url.as_deref() == Some(url.as_str()) {
                            game.icon = Some(icon.clone());
                            executables.push(game.executable.clone());
                        }
                    }
                });
                // an open menu shows it too
                tray_menu::set_icon(&executables, icon, cx);
            });
        });
    }

    pub fn available() -> bool {
        TRAY.with(|t| t.borrow().is_some())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use hydra_db::Db;
    use inotify::{Inotify, WatchMask};
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::StandardItem;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedValue, Value};

    use super::Action;
    use crate::app;

    /// The light icon, and the dark one on a light Plasma panel.
    static TRAY_ICON: &[u8] = include_bytes!("../../../../resources/tray-icon.png");
    static TRAY_ICON_DARK: &[u8] = include_bytes!("../../../../resources/tray-icon-dark.png");

    /// Registered with a StatusNotifierWatcher, so a host can show the icon.
    static ONLINE: AtomicBool = AtomicBool::new(false);
    static HANDLE: Mutex<Option<Handle<HydraTray>>> = Mutex::new(None);

    struct HydraTray {
        db: Arc<Db>,
        open: String,
        quit: String,
        games: Vec<super::RecentGame>,
        icons: Vec<ksni::Icon>,
    }

    /// The icon as ARGB32 (network byte order) at a few sizes, so hosts don't
    /// have to shrink the 256px original to panel size themselves.
    fn icons(light_panel: bool) -> Vec<ksni::Icon> {
        let bytes = if light_panel {
            TRAY_ICON_DARK
        } else {
            TRAY_ICON
        };
        let Ok(image) = image::load_from_memory(bytes) else {
            return Vec::new();
        };
        [256u32, 64, 32]
            .into_iter()
            .map(|size| {
                let scaled = if image.width() == size {
                    image.to_rgba8()
                } else {
                    image
                        .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
                        .into_rgba8()
                };
                let mut data = scaled.into_raw();
                for pixel in data.chunks_exact_mut(4) {
                    pixel.rotate_right(1); // RGBA -> ARGB
                }
                ksni::Icon {
                    width: size as i32,
                    height: size as i32,
                    data,
                }
            })
            .collect()
    }

    /// dbusmenu labels treat "_" as the access key marker; literal
    /// underscores are escaped, so titles show as they are.
    fn escape(label: &str) -> String {
        label.replace('_', "__")
    }

    fn item(
        label: &str,
        action: impl Fn() -> Action + Send + 'static,
    ) -> ksni::MenuItem<HydraTray> {
        StandardItem {
            label: escape(label),
            activate: Box::new(move |_: &mut HydraTray| {
                let action = action();
                crate::ui_thread::invoke(move |cx| super::run(action, cx));
            }),
            ..Default::default()
        }
        .into()
    }

    impl ksni::Tray for HydraTray {
        fn id(&self) -> String {
            "hydralauncher".into()
        }

        fn title(&self) -> String {
            "Hydra Launcher".into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icons.clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "Hydra Launcher".into(),
                ..Default::default()
            }
        }

        // click: show the main window
        fn activate(&mut self, _x: i32, _y: i32) {
            crate::ui_thread::invoke(|cx| super::run(Action::Open, cx));
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            let mut menu = vec![item(&self.open, || Action::Open), ksni::MenuItem::Separator];
            for game in &self.games {
                let executable = game.executable.clone();
                menu.push(item(&game.label, move || Action::Game(executable.clone())));
            }
            menu.push(ksni::MenuItem::Separator);
            menu.push(item(&self.quit, || Action::Quit));
            menu
        }

        // the menu is rebuilt on every right-click
        fn menu_about_to_show(&mut self) {
            self.games = super::recent_games(&self.db);
        }

        fn watcher_online(&self) {
            ONLINE.store(true, Ordering::Release);
        }

        fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
            ONLINE.store(false, Ordering::Release);
            log::info!("tray: no StatusNotifierWatcher ({reason:?}); waiting for one");
            // keep serving: the item registers again when a watcher appears
            true
        }
    }

    /// The portal's color-scheme value for a light preference.
    const COLOR_SCHEME_PREFER_LIGHT: u32 = 2;
    /// The file with the Plasma style, in the config folder and in the
    /// folder for the global theme's defaults.
    const PLASMA_CONFIG: &str = "plasmarc";
    const PLASMA_DEFAULTS_DIR: &str = "kdedefaults";

    /// The tray icon's color on Plasma's panel.
    struct Panel {
        handle: Handle<HydraTray>,
        prefers_light: AtomicBool,
        /// The dark icon is up.
        light: Mutex<bool>,
    }

    impl Panel {
        fn refresh(&self) {
            // locked first: both watchers call this, and the last one to get
            // the lock must read the newest style and scheme
            let mut shown = self.light.lock().unwrap_or_else(|e| e.into_inner());
            // A Plasma style with its own colors (Breeze Dark under a light
            // color scheme is Breeze Twilight) wins over the scheme.
            let light = match plasma_style().as_deref() {
                Some(style) if style.contains("dark") => false,
                Some(style) if style.contains("light") => true,
                _ => self.prefers_light.load(Ordering::Acquire),
            };
            if *shown != light {
                *shown = light;
                self.handle
                    .update(move |tray: &mut HydraTray| tray.icons = icons(light));
            }
        }
    }

    /// Plasma's panel follows its style and the color scheme, so the icon
    /// does too. Not on other desktops, where a light scheme says nothing
    /// about the panel (GNOME's top bar stays black).
    fn follow_panel(handle: Handle<HydraTray>) {
        let plasma = std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|desktops| desktops.split(':').any(|d| d == "KDE"));
        if !plasma {
            return;
        }
        let panel = Arc::new(Panel {
            handle,
            prefers_light: AtomicBool::new(false),
            light: Mutex::new(false),
        });
        let style = panel.clone();
        std::thread::spawn(move || {
            if let Err(error) = watch_plasma_style(&style) {
                log::info!("tray: can't watch the Plasma style: {error}");
            }
        });
        std::thread::spawn(move || {
            if let Err(error) = watch_color_scheme(&panel) {
                log::info!("tray: the color scheme is unknown: {error}");
            }
        });
    }

    /// The portal's color scheme, now and whenever it changes (the thread
    /// sleeps on the bus in between).
    fn watch_color_scheme(panel: &Panel) -> zbus::Result<()> {
        const SETTING: (&str, &str) = ("org.freedesktop.appearance", "color-scheme");
        fn prefers_light(scheme: &Value) -> bool {
            match scheme {
                Value::U32(scheme) => *scheme == COLOR_SCHEME_PREFER_LIGHT,
                Value::Value(inner) => prefers_light(inner),
                _ => false,
            }
        }
        let show = |scheme: &Value| {
            panel
                .prefers_light
                .store(prefers_light(scheme), Ordering::Release);
            panel.refresh();
        };
        let connection = Connection::session()?;
        let settings = Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )?;
        let changes = settings
            .receive_signal_with_args("SettingChanged", &[(0, SETTING.0), (1, SETTING.1)])?;
        // ReadOne is version 2 of the portal; Read wraps the value once more
        let scheme: OwnedValue = settings
            .call("ReadOne", &SETTING)
            .or_else(|_| settings.call("Read", &SETTING))?;
        show(&scheme);
        for change in changes {
            let (_, _, scheme): (String, String, OwnedValue) = change.body().deserialize()?;
            show(&scheme);
        }
        Ok(())
    }

    /// The Plasma style, now and whenever its file changes (the thread sleeps
    /// in between). The folders are watched, as KDE replaces the file.
    fn watch_plasma_style(panel: &Panel) -> std::io::Result<()> {
        let Some(config) = config_dir() else {
            return Ok(());
        };
        let changes = WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::DELETE;
        let mut inotify = Inotify::init()?;
        inotify.watches().add(&config, changes)?;
        // there once a global theme has been applied
        let _ = inotify
            .watches()
            .add(config.join(PLASMA_DEFAULTS_DIR), changes);
        panel.refresh();
        let mut buffer = [0; 4096];
        loop {
            let mut changed = false;
            for event in inotify.read_events_blocking(&mut buffer)? {
                changed |= event.name.is_some_and(|name| name == PLASMA_CONFIG);
            }
            if changed {
                panel.refresh();
            }
        }
    }

    fn config_dir() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))
    }

    /// plasmarc's `[Theme] name`: the user's, else the global theme's.
    fn plasma_style() -> Option<String> {
        let config = config_dir()?;
        [
            config.join(PLASMA_CONFIG),
            config.join(PLASMA_DEFAULTS_DIR).join(PLASMA_CONFIG),
        ]
        .into_iter()
        .find_map(|file| {
            let text = std::fs::read_to_string(file).ok()?;
            let mut lines = text.lines().map(str::trim);
            lines.find(|line| *line == "[Theme]")?;
            lines
                .take_while(|line| !line.starts_with('['))
                .find_map(|line| line.strip_prefix("name="))
                .map(str::to_lowercase)
        })
    }

    fn labels() -> (String, String) {
        let t = |key: &str| app::tr(&format!("system_tray.{key}")).to_string();
        (t("open"), t("quit"))
    }

    pub fn init() {
        let db = app::db();
        let (open, quit) = labels();
        let tray = HydraTray {
            games: super::recent_games(&db),
            db,
            open,
            quit,
            icons: icons(false),
        };
        // Online until the registration says otherwise (watcher_offline runs
        // inside spawn when there is no watcher yet).
        ONLINE.store(true, Ordering::Release);
        match tray.assume_sni_available(true).spawn() {
            Ok(handle) => {
                *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
                follow_panel(handle);
            }
            Err(error) => {
                ONLINE.store(false, Ordering::Release);
                log::error!("Failed to create the tray icon: {error}");
            }
        }
    }

    /// The library changed: new recent games (and the current language).
    pub fn refresh() {
        let Some(handle) = HANDLE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let (open, quit) = labels();
        // Handle::update waits for the D-Bus service; keep it off the UI thread.
        std::thread::spawn(move || {
            handle.update(move |tray: &mut HydraTray| {
                tray.games = super::recent_games(&tray.db);
                tray.open = open;
                tray.quit = quit;
            });
        });
    }

    /// A host can show the icon, so closing the window can hide it there.
    pub fn available() -> bool {
        ONLINE.load(Ordering::Acquire)
            && HANDLE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|h| !h.is_closed())
    }
}

// The macOS menu-item ids and their pure id -> action resolution. Kept at the
// top level (not inside `mod imp`) so the mapping is unit-testable without a
// running status item, and shared by the macOS backend and the tests.
//
// A generation counter prefixes every game id, so a menu event from an
// already-replaced menu never resolves to a game from a later refresh: the
// stale id's generation won't match the current one.
#[cfg(any(target_os = "macos", test))]
const OPEN_ID: &str = "hydra:open";
#[cfg(any(target_os = "macos", test))]
const QUIT_ID: &str = "hydra:quit";

#[cfg(any(target_os = "macos", test))]
fn game_id(generation: u64, index: usize) -> String {
    format!("hydra:game:{generation}:{index}")
}

/// Resolve a menu event id to the action it should run, against the games of
/// one refresh generation. Pure, so it is unit-tested without a tray.
#[cfg(any(target_os = "macos", test))]
fn resolve(generation: u64, id: &str, games: &[RecentGame]) -> Option<Action> {
    match id {
        OPEN_ID => Some(Action::Open),
        QUIT_ID => Some(Action::Quit),
        _ => {
            let prefix = format!("hydra:game:{generation}:");
            let index = id.strip_prefix(&prefix)?.parse::<usize>().ok()?;
            games.get(index).map(|g| Action::Game(g.executable.clone()))
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tray_icon::menu::{IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    use super::{Action, OPEN_ID, QUIT_ID, RecentGame, game_id, resolve};
    use crate::app;

    /// The black-on-transparent icon: macOS renders template icons (black
    /// pixels + alpha) in the menu bar's own color for both light and dark
    /// appearance. `tray-icon.png` is the light logo (white glyphs, for a
    /// dark taskbar) and would render as an opaque white blob as a template.
    static TRAY_ICON_TEMPLATE: &[u8] = include_bytes!("../../../../resources/tray-icon-dark.png");

    /// The tray icon, alive while the status item is up.
    thread_local! {
        static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
    }

    /// The menu event handler resolves ids against the current menu's games.
    /// Replaced atomically on every refresh, so a stale event never reads a
    /// game from a different (newer or older) refresh.
    static CURRENT: Mutex<Option<(u64, Arc<Vec<RecentGame>>)>> = Mutex::new(None);

    /// The latest refresh: an older one that finishes after it is dropped.
    static REFRESHES: AtomicU64 = AtomicU64::new(0);

    /// The template icon decoded once, as an RGBA buffer for `Icon::from_rgba`.
    fn icon() -> Option<Icon> {
        let image = image::load_from_memory(TRAY_ICON_TEMPLATE)
            .ok()?
            .into_rgba8();
        let (width, height) = image.dimensions();
        Icon::from_rgba(image.into_raw(), width, height).ok()
    }

    pub fn init() {
        // A menu is set on the first refresh. Both left and right click open
        // it (the default on macOS), matching the native menu-bar behavior.
        let mut builder = TrayIconBuilder::new()
            .with_tooltip("Hydra Launcher")
            .with_icon_as_template(true);
        if let Some(icon) = icon() {
            builder = builder.with_icon(icon);
        }
        let tray = match builder.build() {
            Ok(tray) => tray,
            Err(error) => {
                log::error!("Failed to create the macOS tray icon: {error}");
                return;
            }
        };
        // A menu event (an AppKit menu item action) arrives on the main
        // thread; route it through the UI thread's queue like every other
        // tray backend does, then run the action on the app.
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            let id = event.id().0.clone();
            let action = CURRENT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|(generation, games)| resolve(*generation, &id, games));
            if let Some(action) = action {
                crate::ui_thread::invoke(move |cx| super::run(action, cx));
            }
        }));
        TRAY.with(|t| *t.borrow_mut() = Some(tray));
        refresh();
    }

    fn open_label() -> String {
        app::tr("system_tray.open").to_string()
    }

    fn quit_label() -> String {
        app::tr("system_tray.quit").to_string()
    }

    fn recent_label() -> String {
        app::tr("system_tray.recent_games").to_string()
    }

    /// Build the menu for one refresh and install it, updating the current
    /// generation + games atomically so the handler resolves against it.
    fn build_menu(generation: u64, games: &[RecentGame]) {
        let mut items: Vec<Box<dyn IsMenuItem>> = Vec::new();

        // "Recent games" submenu with the up-to-six games.
        let recent = Submenu::new(recent_label(), !games.is_empty());
        let mut game_refs: Vec<MenuItem> = Vec::new();
        for (index, game) in games.iter().enumerate() {
            let id = game_id(generation, index);
            game_refs.push(MenuItem::with_id(id, game.label.clone(), true, None));
        }
        let refs: Vec<&dyn IsMenuItem> = game_refs.iter().map(|i| i as &dyn IsMenuItem).collect();
        let _ = recent.append_items(&refs);
        items.push(Box::new(recent));

        items.push(Box::new(PredefinedMenuItem::separator()));

        items.push(Box::new(MenuItem::with_id(
            OPEN_ID,
            open_label(),
            true,
            None,
        )));
        items.push(Box::new(MenuItem::with_id(
            QUIT_ID,
            quit_label(),
            true,
            None,
        )));

        let menu = Menu::new();
        let refs: Vec<&dyn IsMenuItem> = items.iter().map(|i| i.as_ref()).collect();
        let _ = menu.append_items(&refs);

        // Publish the new menu's games before the menu, so the handler (which
        // runs later, on the main thread) always resolves against a consistent
        // generation + games pair.
        {
            let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
            *current = Some((generation, Arc::new(games.to_vec())));
        }
        TRAY.with(|t| {
            if let Some(tray) = t.borrow().as_ref() {
                tray.set_menu(Some(Box::new(menu)));
            }
        });
    }

    /// Read the recent games again, off the UI thread (reading every game
    /// record stalls frames), then rebuild the menu and its id mapping.
    pub fn refresh() {
        if !available() {
            return;
        }
        let asked = REFRESHES.fetch_add(1, Ordering::Relaxed) + 1;
        let generation = asked;
        let db = app::db();
        crate::ui_thread::spawn(
            "tray-games",
            move || super::recent_games(&db),
            move |games, _| {
                if REFRESHES.load(Ordering::Relaxed) != asked {
                    return;
                }
                build_menu(generation, &games);
            },
        );
    }

    pub fn available() -> bool {
        TRAY.with(|t| t.borrow().is_some())
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use imp::{available, init, refresh};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn init() {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn refresh() {}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn available() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(label: &str, executable: &str) -> RecentGame {
        RecentGame {
            label: label.to_string(),
            executable: executable.to_string(),
            icon_url: None,
        }
    }

    #[test]
    fn label_cuts_at_32_chars() {
        assert_eq!(label("Short"), "Short");
        // 32 chars stay whole, no ellipsis
        let exact = "a".repeat(32);
        assert_eq!(label(&exact), exact);
        // 33 chars: 32 kept plus an ellipsis
        let over = "b".repeat(33);
        assert_eq!(label(&over), format!("{}…", "b".repeat(32)));
        // chars, not bytes: 32 chars where the last is multibyte stay whole
        let wide = format!("{}é", "c".repeat(31));
        assert_eq!(label(&wide), wide);
        // 33 chars (the last two multibyte) cut to the first 32 chars plus an
        // ellipsis, never splitting a multibyte char: the 32nd char "é" stays
        let wide_over = format!("{}éé", "c".repeat(31));
        let cut = label(&wide_over);
        assert_eq!(cut, format!("{}é…", "c".repeat(31)));
        assert_eq!(cut.chars().count(), 33);
    }

    // The menu id -> action mapping is the pure core of the macOS backend:
    // verify ids resolve to the right action and stale generations never
    // collide with the current one.
    #[test]
    fn resolve_routes_ids_to_actions() {
        let games = vec![game("A", "/a"), game("B", "/b")];
        let generation = 7u64;

        assert_eq!(resolve(generation, OPEN_ID, &games), Some(Action::Open));
        assert_eq!(resolve(generation, QUIT_ID, &games), Some(Action::Quit));
        assert_eq!(
            resolve(generation, &game_id(generation, 0), &games),
            Some(Action::Game("/a".into()))
        );
        assert_eq!(
            resolve(generation, &game_id(generation, 1), &games),
            Some(Action::Game("/b".into()))
        );

        // a stale generation's game id doesn't resolve against the current one
        assert_eq!(
            resolve(generation, &game_id(generation + 1, 0), &games),
            None
        );
        assert_eq!(
            resolve(generation, &game_id(generation - 1, 0), &games),
            None
        );
        // out-of-range index resolves to nothing
        assert_eq!(resolve(generation, &game_id(generation, 99), &games), None);
        // an unknown id resolves to nothing
        assert_eq!(resolve(generation, "not-an-id", &games), None);
    }

    #[test]
    fn resolve_empty_games() {
        let generation = 3u64;
        assert_eq!(resolve(generation, OPEN_ID, &[]), Some(Action::Open));
        assert_eq!(resolve(generation, &game_id(generation, 0), &[]), None);
    }
}
