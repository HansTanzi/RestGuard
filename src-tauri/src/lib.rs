mod about;
mod already_running;
mod away_lock;
mod bypass;
mod config;
mod i18n;
mod idle;
mod lock;
#[cfg(windows)]
mod msix;
mod overlay;
mod phone;
mod settings;
mod sound;
mod timer;
mod tray;

use config::Config;
use std::{
    path::PathBuf,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;
use timer::{Phase, Snapshot, Timer, TimerEvent};

const STATE_EVENT: &str = "timer:state";
/// Payload is the language actually displayed after the switch (see ui_lang); matches LANG_EVENT in src/lib/i18n.ts
const LANG_EVENT: &str = "lang:changed";
/// Payload is whether the overlay is shrunk; matches SHRINK_EVENT in src/routes/overlay/+page.svelte
const SHRINK_EVENT: &str = "overlay:shrunk";
/// Payload is whether autostart is enabled; matches AUTOSTART_EVENT in src/lib/config.ts
const AUTOSTART_EVENT: &str = "autostart:changed";
/// Payload is the new config; matches CONFIG_EVENT in src/lib/config.ts
const CONFIG_EVENT: &str = "config:changed";
/// Passed by the autostart entry, so a launch at login doesn't show the "started" dialog (see already_running)
const AUTOSTART_ARG: &str = "--autostart";
/// Total time the overlay may stay shrunk per break; then it restores itself and can't be shrunk again,
/// so urgent mode can't be used to sit out the whole break
const URGENT_LIMIT: Duration = Duration::from_secs(2 * 60);
/// How often to try opening the overlay again when a break has none, e.g. it started while the displays were asleep
const OVERLAY_RETRY: Duration = Duration::from_secs(5);

struct AppState {
    timer: Mutex<Timer>,
    config: Mutex<Config>,
    config_path: PathBuf,
}

impl AppState {
    /// Fraction of the screen the overlay covers; `urgent` is the fraction in urgent mode (overlay shrunk).
    /// Taken from the timer's profile, since this break was started with that same profile
    fn overlay_coverage(&self, urgent: bool) -> f64 {
        self.timer.lock().unwrap().profile().coverage(urgent)
    }
}

#[tauri::command]
fn get_state(app: AppHandle) -> Snapshot {
    let state = app.state::<AppState>();
    let snap = state.timer.lock().unwrap().snapshot(Instant::now());
    with_urgent(snap)
}

/// Adds the urgent mode state, which lives with the overlays rather than the timer
fn with_urgent(mut snap: Snapshot) -> Snapshot {
    let left = overlay::urgent_left(URGENT_LIMIT);
    snap.can_shrink &= !left.is_zero();
    snap.urgent_left_secs = overlay::is_shrunk().then(|| timer::ceil_secs(left));
    snap
}

/// The UI language actually displayed (never auto); pages pick their text by it
#[tauri::command]
fn ui_lang() -> &'static str {
    i18n::resolved().id()
}

/// The user's language choice (possibly auto), shared by the language selectors in the settings panel and overlay.
/// See i18n::Lang::id for values
#[tauri::command]
fn get_lang() -> &'static str {
    i18n::current().id()
}

#[tauri::command]
fn set_lang(app: AppHandle, lang: String) -> Result<(), String> {
    let lang = i18n::Lang::from_id(&lang).ok_or("Unknown language")?;
    set_language(&app, lang);
    Ok(())
}

#[tauri::command]
fn get_config(app: AppHandle) -> Config {
    let cfg = app.state::<AppState>().config.lock().unwrap().clone();
    cfg
}

/// Settings panel save: writes the config file and applies it immediately, returning the sanitized config in effect.
/// Not allowed during or while postponing a break, so the break can't be dodged by shortening it
#[tauri::command]
fn save_config(app: AppHandle, config: Config) -> Result<Config, String> {
    apply_config(&app, config)
}

/// Switches the enforcement profile from the tray: only level changes, the rest of the config stays
pub(crate) fn set_level(app: &AppHandle, level: &str) {
    let mut config = app.state::<AppState>().config.lock().unwrap().clone();
    config.level = level.to_string();
    if let Err(e) = apply_config(app, config) {
        eprintln!("Failed to switch enforcement profile: {e}");
        // The click already toggled the clicked item's check, so reset to the actual selection
        tray::refresh_levels(app);
    }
}

/// "Open config file" in the settings panel: opens it with the system default program for manual editing.
/// Not allowed during or while postponing a break, like save_config
#[tauri::command]
fn open_config_file(app: AppHandle) -> Result<(), String> {
    settings_unlocked(&get_state(app.clone()))?;
    let state = app.state::<AppState>();
    // If the file was deleted, write the current config back first so the editor doesn't open an empty file
    if !state.config_path.exists() {
        let config = state.config.lock().unwrap().clone();
        config
            .save(&state.config_path)
            .map_err(|e| i18n::t(&i18n::text::SAVE_FAILED).replace("{e}", &e.to_string()))?;
    }
    settings::open_file(&state.config_path)
}

/// Re-reads a manually edited config file and applies any changes immediately. Called when the settings panel gains focus.
/// Returns the new config in effect, or None if nothing changed
#[tauri::command]
fn reload_config(app: AppHandle) -> Result<Option<Config>, String> {
    let state = app.state::<AppState>();
    let config = Config::read(&state.config_path)?;
    if *state.config.lock().unwrap() == config {
        return Ok(None);
    }
    // Don't write back to the file: the user may still have it open in an editor
    commit_config(&app, config, false).map(Some)
}

/// Saves the config, applies it immediately and notifies the tray and settings panel. Shared by the settings panel and tray
fn apply_config(app: &AppHandle, config: Config) -> Result<Config, String> {
    commit_config(app, config.sanitized(), true)
}

/// Applies an already sanitized config; `save` controls whether it's written to the config file. Refuses changes during or postponing a break
fn commit_config(app: &AppHandle, config: Config, save: bool) -> Result<Config, String> {
    let state = app.state::<AppState>();
    let snap = {
        let mut timer = state.timer.lock().unwrap();
        let now = Instant::now();
        settings_unlocked(&timer.snapshot(now))?;
        if save {
            config
                .save(&state.config_path)
                .map_err(|e| i18n::t(&i18n::text::SAVE_FAILED).replace("{e}", &e.to_string()))?;
        }
        timer.apply_config(&config, now);
        timer.snapshot(now)
    };
    *state.config.lock().unwrap() = config.clone();
    tray::refresh_levels(app);
    let _ = app.emit(CONFIG_EVENT, &config);
    broadcast(app, &snap);
    Ok(config)
}

/// Settings (including the enforcement profile) can't change during a break, nor while one is postponed
fn settings_unlocked(snap: &Snapshot) -> Result<(), String> {
    if snap.phase != Phase::Working {
        return Err(i18n::t(&i18n::text::SETTINGS_LOCKED).into());
    }
    if snap.postponed {
        return Err(i18n::t(&i18n::text::SETTINGS_LOCKED_POSTPONED).into());
    }
    Ok(())
}

/// "Preview" in the settings panel: plays the sound using the form's unsaved settings, returning a message to the frontend if it can't play.
/// async: it waits for playback to finish and mustn't block the main thread
#[tauri::command]
async fn preview_sound(config: Config) -> Result<(), String> {
    sound::preview(&config.sanitized())
}

/// "Send test" in the settings panel: pushes a notification to the phone using the form's unsaved settings, returning a message to the frontend on failure.
/// async: it waits on a network request and mustn't block the main thread
#[tauri::command]
async fn test_phone_notify(config: Config) -> Result<(), String> {
    phone::test(&config.sanitized())
}

/// Picks a sound file for the settings panel and returns its full path; returns None if cancelled.
/// async: the dialog blocks until the user chooses, so it mustn't run on the main thread
#[tauri::command]
async fn pick_sound_file(window: tauri::WebviewWindow) -> Option<String> {
    use tauri_plugin_dialog::DialogExt;
    window
        .dialog()
        .file()
        .set_parent(&window)
        .add_filter(i18n::t(&i18n::text::AUDIO_FILES), sound::EXTENSIONS)
        .blocking_pick_file()?
        .into_path()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> bool {
    tray::autostart_enabled(&app)
}

/// Returns the actual system state after toggling
#[tauri::command]
fn set_autostart(app: AppHandle, on: bool) -> bool {
    apply_autostart(&app, on)
}

#[tauri::command]
fn get_about(app: AppHandle) -> about::AboutInfo {
    about::info(&app)
}

/// Links on the About page: link is "website", "repo", "issues", "discussions", "email" or "privacy".
/// Opening a browser isn't allowed during a break, so it can't be used to dodge the break
#[tauri::command]
fn open_link(app: AppHandle, link: String) -> Result<(), String> {
    let snap = get_state(app);
    if snap.phase != Phase::Working {
        return Err(i18n::t(&i18n::text::LINKS_LOCKED).into());
    }
    about::open_link(&link)
}

#[tauri::command]
fn start_work(app: AppHandle) -> Result<(), String> {
    end_rest(&app, Timer::start_work)
}

#[tauri::command]
fn postpone(app: AppHandle) -> Result<(), String> {
    end_rest(&app, Timer::postpone)
}

/// "I'm in a meeting" on the overlay: the user confirms when meeting software is running but it's unclear whether a meeting is on
#[tauri::command]
fn in_meeting(app: AppHandle) -> Result<(), String> {
    end_rest(&app, Timer::in_meeting)
}

/// "Keep using the computer" on the overlay: leaves a long fixed break once a regular break's length has passed
#[tauri::command]
fn keep_using(app: AppHandle) -> Result<(), String> {
    end_rest(&app, Timer::keep_using)
}

/// "Skip this break" on the overlay; refused when the enforcement level doesn't allow skipping
#[tauri::command]
fn dismiss_break(app: AppHandle) -> Result<(), String> {
    end_rest(&app, Timer::skip)
}

/// The overlay's "shrink" button: shrinks the overlay to deal with something urgent without ending the break; the break starts over and pauses meanwhile.
/// Refused when the current enforcement level doesn't allow urgent mode.
/// async so it runs off the main thread, avoiding a hang while resizing windows on Windows
#[tauri::command]
async fn set_overlay_shrunk(app: AppHandle, shrunk: bool) -> Result<(), String> {
    if shrunk && !get_state(app.clone()).can_shrink {
        return Err("Urgent mode is not allowed now, or its time in this break is used up".into());
    }
    shrink_overlays(&app, shrunk);
    Ok(())
}

fn shrink_overlays(app: &AppHandle, shrunk: bool) {
    let state = app.state::<AppState>();
    // Dealing with something urgent interrupts the break: it starts over and waits until the overlay is restored
    state.timer.lock().unwrap().pause_rest(Instant::now(), shrunk);
    let coverage = state.overlay_coverage(shrunk);
    overlay::set_coverage(app, coverage, shrunk);
    // Notify all overlays (including secondary screens) to update their draggable state
    let _ = app.emit(SHRINK_EVENT, shrunk);
}

/// Seconds left before the away-lock prompt locks the screen; None when it isn't showing
#[tauri::command]
fn lock_prompt_left() -> Option<u64> {
    away_lock::left_secs()
}

/// "Cancel" on the away-lock prompt
#[tauri::command]
fn cancel_lock_prompt(app: AppHandle) {
    away_lock::cancel(&app);
}

/// "Lock now" on the away-lock prompt
#[tauri::command]
fn lock_prompt_now(app: AppHandle) {
    away_lock::lock_now(&app);
}

/// The away-lock prompt's content needs `height` logical pixels; grows that prompt to fit
#[tauri::command]
fn fit_lock_prompt(window: tauri::WebviewWindow, height: f64) {
    away_lock::fit(&window, height);
}

/// Which message the already-running dialog shows, asked for when it loads
#[tauri::command]
fn already_running_kind() -> already_running::Kind {
    already_running::kind()
}

/// "OK" on the already-running dialog, or Esc
#[tauri::command]
fn close_already_running(app: AppHandle) {
    already_running::close(&app);
}

/// "Open settings" on the already-running dialog. Refused during a break, like the tray's "Settings…"
#[tauri::command]
fn already_running_settings(app: AppHandle) -> Result<(), String> {
    if get_state(app.clone()).phase != Phase::Working {
        return Err("Not allowed in the current state".into());
    }
    already_running::close(&app);
    open_settings(&app);
    Ok(())
}

/// The already-running dialog's content needs `height` logical pixels; grows the dialog to fit
#[tauri::command]
fn fit_already_running(window: tauri::WebviewWindow, height: f64) {
    already_running::fit(&window, height);
}

/// Dev builds only: pressing Esc on the overlay ends the break immediately, for debugging
#[tauri::command]
fn dev_skip_rest(app: AppHandle) -> Result<(), String> {
    if !cfg!(debug_assertions) {
        return Err("Only available in dev builds".into());
    }
    end_rest(&app, Timer::skip_rest)
}

fn end_rest(app: &AppHandle, action: fn(&mut Timer, Instant) -> bool) -> Result<(), String> {
    let snap = {
        let state = app.state::<AppState>();
        let mut timer = state.timer.lock().unwrap();
        let now = Instant::now();
        if !action(&mut timer, now) {
            return Err("Not allowed in the current state".into());
        }
        timer.snapshot(now)
    };
    overlay::close_all(app);
    broadcast(app, &snap);
    Ok(())
}

/// Tray status line clicked once the break is over: same as "Start working" on the overlay
pub(crate) fn start_work_now(app: &AppHandle) {
    let _ = end_rest(app, Timer::start_work);
}

pub(crate) fn rest_now(app: &AppHandle) {
    let snap = {
        let state = app.state::<AppState>();
        let mut timer = state.timer.lock().unwrap();
        let now = Instant::now();
        if !timer.rest_now(now) {
            return;
        }
        timer.snapshot(now)
    };
    open_overlays(app);
    broadcast(app, &snap);
}

/// Tray "Pause": no breaks until the given local time; refused when quitting would be
pub(crate) fn pause(app: &AppHandle, until: chrono::NaiveDateTime) {
    update_timer(app, |timer, _| timer.pause(until));
}

/// Tray "Resume": ends a pause early
pub(crate) fn resume(app: &AppHandle) {
    update_timer(app, Timer::resume);
}

fn update_timer(app: &AppHandle, action: impl FnOnce(&mut Timer, Instant) -> bool) {
    let snap = {
        let state = app.state::<AppState>();
        let mut timer = state.timer.lock().unwrap();
        let now = Instant::now();
        if !action(&mut timer, now) {
            return;
        }
        timer.snapshot(now)
    };
    broadcast(app, &snap);
}

pub(crate) fn set_language(app: &AppHandle, lang: i18n::Lang) {
    if let Err(e) = i18n::set(lang) {
        eprintln!("Failed to save language setting: {e}");
    }
    tray::refresh_language(app);
    settings::refresh_language(app);
    about::refresh_language(app);
    let _ = app.emit(LANG_EVENT, i18n::resolved().id());
    let snap = {
        let state = app.state::<AppState>();
        let snap = state.timer.lock().unwrap().snapshot(Instant::now());
        snap
    };
    tray::update(app, &snap);
}

/// Shared by the tray and settings panel; notifies the settings panel to sync the toggle afterward
pub(crate) fn apply_autostart(app: &AppHandle, on: bool) -> bool {
    let actual = tray::set_autostart(app, on);
    let _ = app.emit(AUTOSTART_EVENT, actual);
    actual
}

pub(crate) fn open_settings(app: &AppHandle) {
    let app = app.clone();
    // See overlay::open_all: windows can't be created directly on the event callback thread
    thread::spawn(move || settings::open(&app));
}

pub(crate) fn open_about(app: &AppHandle) {
    let app = app.clone();
    // See overlay::open_all: windows can't be created directly on the event callback thread
    thread::spawn(move || about::open(&app));
}

fn open_overlays(app: &AppHandle) {
    let app = app.clone();
    // See overlay::open_all: windows can't be created directly on the event callback thread
    thread::spawn(move || {
        let state = app.state::<AppState>();
        let working = || state.timer.lock().unwrap().snapshot(Instant::now()).phase == Phase::Working;
        // Serialized so a second call (tray "Rest now" racing the ticker's retry) only skips windows that already exist
        overlay::while_opening(|| {
            // The break may have ended before this thread ran
            if working() {
                return;
            }
            // Use the timer's profile, since this break was started with it
            let profile = state.timer.lock().unwrap().profile().clone();
            overlay::open_all(&app, profile.coverage(false), profile.force_rest, profile.movable);
            // The break may have ended while windows were being created; close_all then missed the ones made after it
            if working() {
                overlay::close_all(&app);
            }
        });
    });
}

fn broadcast(app: &AppHandle, snap: &Snapshot) {
    let snap = &with_urgent(snap.clone());
    let _ = app.emit(STATE_EVENT, snap);
    tray::update(app, snap);
}

fn spawn_ticker(app: AppHandle) {
    // Whether the screen was already locked in this break; the user may unlock and keep resting at the overlay
    let mut locked = false;
    // Last attempt to open the overlay during this break
    let mut opened_at: Option<Instant> = None;
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        // Query before taking the lock: on Linux this spawns an external process
        let idle = idle::idle_time();
        let (event, snap) = {
            let state = app.state::<AppState>();
            let mut timer = state.timer.lock().unwrap();
            let now = Instant::now();
            let local = chrono::Local::now();
            timer.wake(now, local.naive_local());
            if let Some(idle) = idle {
                timer.idle(now, idle);
            }
            timer.defer(now, local.time());
            // Only check the foreground app once a break is due; the enforcement level can disable meeting detection
            let detect = timer.profile().meeting_detection;
            let held = if detect && timer.rest_due(now) {
                bypass::active_app()
            } else {
                None
            };
            timer.hold(held);
            let event = timer.tick(now);
            if detect && event == Some(TimerEvent::RestStarted) {
                timer.set_meeting_app(bypass::running_app());
            }
            (event, timer.snapshot(now))
        };
        match event {
            Some(TimerEvent::RestStarted) => {
                opened_at = Some(Instant::now());
                open_overlays(&app);
            }
            Some(TimerEvent::RestFinished) => {
                let cfg = app.state::<AppState>().config.lock().unwrap().clone();
                sound::announce(&cfg);
                phone::announce(&cfg);
            }
            None => {}
        }
        // A break without an overlay can't be ended, as "Start working" is only on the overlay. Opening fails while
        // displays are asleep (macOS drops sleeping external displays), so keep retrying until one shows
        if snap.phase == Phase::Working {
            opened_at = None;
        } else if !overlay::any_open(&app) && opened_at.is_none_or(|at| at.elapsed() >= OVERLAY_RETRY) {
            opened_at = Some(Instant::now());
            open_overlays(&app);
        }
        // Urgent time used up: restore the overlay; auto-lock below then applies again
        if overlay::is_shrunk() && overlay::urgent_left(URGENT_LIMIT).is_zero() {
            shrink_overlays(&app, false);
        }
        {
            let cfg = app.state::<AppState>().config.lock().unwrap().clone();
            let away = cfg.idle().zip(idle).is_some_and(|(threshold, idle)| idle >= threshold);
            let watch = cfg.idle_lock() && snap.phase == Phase::Working;
            // Listening to a meeting without touching the computer looks like being away.
            // Only check when a prompt is about to open or already showing
            let meeting = watch && (away || away_lock::left_secs().is_some()) && bypass::in_meeting();
            away_lock::tick(&app, watch && !meeting, away);
        }
        if snap.phase != Phase::Resting {
            locked = false;
        } else if !locked && !overlay::is_shrunk() {
            // Never while shrunk for urgent work; once restored, locks right away if the delay has passed
            let delay = app.state::<AppState>().config.lock().unwrap().lock_delay();
            let elapsed = Duration::from_secs(snap.total_secs.saturating_sub(snap.remaining_secs));
            if delay.is_some_and(|d| elapsed >= d) {
                locked = true;
                thread::spawn(lock::lock_screen);
            }
        }
        broadcast(&app, &snap);
    });
}

/// Whether this launch is autostart's at login rather than the user's
fn launched_by_autostart() -> bool {
    #[cfg(windows)]
    if msix::is_packaged() {
        return msix::launched_by_startup_task();
    }
    std::env::args().skip(1).any(|a| a == AUTOSTART_ARG)
}

/// The single-instance plugin makes a second launch exit silently; say why on the console before that happens.
/// Dev builds share the identifier with the release, so this also covers `tauri dev` while an installed RestGuard runs.
fn warn_if_already_running(identifier: &str) {
    if !already_running(identifier) {
        return;
    }
    // Release builds on Windows have no console of their own: attach to the launching terminal's, if any.
    // A double-click has none; the dialog the running instance shows is the cue there.
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    eprintln!(
        "WARNING: another RestGuard ({identifier}) is already running, so this instance will exit. \
         Quit the other one from its tray menu first."
    );
}

/// Probes the named mutex tauri-plugin-single-instance holds on Windows, so it also detects
/// releases that predate this check.
#[cfg(windows)]
fn already_running(identifier: &str) -> bool {
    use windows::{
        core::HSTRING,
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
        },
    };
    let name = HSTRING::from(format!("{identifier}-sim"));
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &name) } {
        Ok(handle) => {
            let _ = unsafe { CloseHandle(handle) };
            true
        }
        Err(_) => false,
    }
}

/// The plugin's state isn't reachable from outside on macOS and Linux, so each instance holds an exclusive
/// lock on a per-user file for its whole lifetime; the OS releases it when the process exits, even on a crash.
#[cfg(not(windows))]
fn already_running(identifier: &str) -> bool {
    use std::{
        fs::{File, TryLockError},
        sync::OnceLock,
    };
    static LOCK: OnceLock<File> = OnceLock::new();
    // Per-user on both: XDG_RUNTIME_DIR on Linux (/tmp is shared between users), $TMPDIR on macOS
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let Ok(file) = File::create(dir.join(format!("{identifier}.lock"))) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = LOCK.set(file);
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    warn_if_already_running(&context.config().identifier);
    tauri::Builder::default()
        // Must be registered first: a second launch exits the new process immediately, and the running
        // instance shows a message so the user sees that RestGuard is already running
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            already_running::show(app, already_running::Kind::AlreadyRunning);
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_dialog::init())
        // The default macOS menu has Cmd+Q, which would quit the app during a break; setup installs an Edit-only menu instead
        .enable_macos_default_menu(false)
        .setup(|app| {
            // On macOS, show only a menu bar icon, not a Dock icon
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            // Text fields only get Cmd+C/V/X/A/Z through the key equivalents of an Edit menu; it stays hidden under the Accessory policy
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{Menu, PredefinedMenuItem, Submenu};
                let edit = Submenu::with_items(
                    app,
                    "Edit",
                    true,
                    &[
                        &PredefinedMenuItem::undo(app, None)?,
                        &PredefinedMenuItem::redo(app, None)?,
                        &PredefinedMenuItem::separator(app)?,
                        &PredefinedMenuItem::cut(app, None)?,
                        &PredefinedMenuItem::copy(app, None)?,
                        &PredefinedMenuItem::paste(app, None)?,
                        &PredefinedMenuItem::select_all(app, None)?,
                    ],
                )?;
                app.set_menu(Menu::with_items(app, &[&edit])?)?;
            }
            let dir = app.path().app_config_dir()?;
            // Dev builds use separate config and language files so debugging doesn't affect the installed release
            let (lang_name, cfg_name) = if cfg!(debug_assertions) {
                ("language.dev", "config.dev.toml")
            } else {
                ("language", "config.toml")
            };
            // Resolve the language first: the comments in the config file generated on first run depend on it
            i18n::init(&dir.join(lang_name));
            let config_path = dir.join(cfg_name);
            let cfg = Config::load_or_create(&config_path);
            app.manage(AppState {
                timer: Mutex::new(Timer::new(&cfg, Instant::now())),
                config: Mutex::new(cfg),
                config_path,
            });
            tray::init(app.handle())?;
            tray::refresh_autostart_entry(app.handle());
            spawn_ticker(app.handle().clone());
            // Launched by hand, only a tray icon would appear: say RestGuard is running and where its icon is
            if !launched_by_autostart() {
                already_running::show(app.handle(), already_running::Kind::Started);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing an away-lock prompt (e.g. Alt+F4) counts as cancelling it
            if away_lock::is_prompt(window.label()) {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let app = window.app_handle().clone();
                    thread::spawn(move || away_lock::cancel(&app));
                }
                return;
            }
            if !overlay::is_overlay(window.label()) {
                return;
            }
            match event {
                // Intercept system close actions such as Alt+F4; overlays can only be destroyed by the app.
                // When the break isn't forced, closing any overlay skips the break (Timer::dismiss refuses when it is forced)
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let app = window.app_handle().clone();
                    thread::spawn(move || {
                        let _ = end_rest(&app, Timer::dismiss);
                    });
                }
                // Draggable when the enforcement level allows, but can't leave its own screen
                WindowEvent::Moved(pos) => overlay::keep_on_home(window, *pos),
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            ui_lang,
            get_lang,
            set_lang,
            get_config,
            save_config,
            open_config_file,
            reload_config,
            preview_sound,
            test_phone_notify,
            pick_sound_file,
            get_autostart,
            already_running_kind,
            set_autostart,
            get_about,
            open_link,
            start_work,
            postpone,
            in_meeting,
            keep_using,
            dismiss_break,
            set_overlay_shrunk,
            lock_prompt_left,
            cancel_lock_prompt,
            lock_prompt_now,
            fit_lock_prompt,
            close_already_running,
            already_running_settings,
            fit_already_running,
            dev_skip_rest
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|_app, event| {
            // Keep running in the background with no windows; only the tray's "Quit" (with an exit code) really exits
            if let RunEvent::ExitRequested { code: None, api, .. } = event {
                api.prevent_exit();
            }
        });
}
