//! Keeps the pet on the display, and at the spot, the user put it.
//!
//! When a display goes away (sleep, lock, undocking) macOS moves the overlay
//! to a display that is left, and the page then re-fits it there, pulling the
//! pet inside the smaller screen. Nothing undoes either when the display
//! returns. So the pet's display and position are remembered per arrangement
//! (the set of attached displays), the way macOS remembers window frames, and
//! put back whenever that arrangement is seen again.
//!
//! The position is the page's own: ratios of the room the pet has on its
//! display, which the page keeps in localStorage. `init.js` reports every
//! change of it and can hand one back to the page, which places the pet inside
//! the screen whatever its size.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};

use crate::macos::{self, Display};
use crate::{input, storage, windows};

/// Displays come back one at a time after wake, and the page re-fits the
/// overlay after each change; act once things have been quiet this long.
const SETTLE: Duration = Duration::from_secs(1);

/// Where the pet belongs in one arrangement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Home {
    display: String,
    /// The page's placement JSON, as it stored it.
    #[serde(default)]
    placement: Option<String>,
}

#[derive(Default)]
struct Homes {
    /// Arrangement -> home. Persisted.
    by_arrangement: HashMap<String, Home>,
    /// Arrangement the pet has been settled in; none from the moment the
    /// displays change until the pet has been put back. Until then the page's
    /// placement reports describe the pet squeezed onto another display, and
    /// are ignored.
    settled: Option<String>,
}

static HOMES: LazyLock<Mutex<Homes>> = LazyLock::new(Default::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn arrangement(displays: &[Display]) -> String {
    let mut ids: Vec<&str> = displays.iter().map(|d| d.uuid.as_str()).collect();
    ids.sort_unstable();
    ids.join("+")
}

/// Main thread only.
fn display_of<'a>(win: &WebviewWindow, displays: &'a [Display]) -> Option<&'a Display> {
    let (x, y, w, h) = macos::frame_top_left(win.ns_window().ok()?)?;
    displays.iter().find(|d| d.contains(x + w / 2.0, y + h / 2.0))
}

fn save(app: &AppHandle, homes: &HashMap<String, Home>) {
    if let Err(e) = storage::save_home_displays(app, homes) {
        log::warn!("[display] could not save the pet's display: {e}");
    }
}

/// Load the remembered homes and watch for display changes. Call once, on
/// the main thread.
pub fn start(app: AppHandle) {
    HOMES.lock().unwrap().by_arrangement = storage::load_home_displays(&app);
    macos::observe_screen_changes(move || {
        HOMES.lock().unwrap().settled = None;
        schedule_check(&app, Trigger::DisplaysChanged);
    });
}

/// The user moved the pet to the display under this point (logical,
/// top-left origin).
pub fn remember(app: &AppHandle, x: f64, y: f64) {
    let displays = macos::displays();
    let Some(d) = displays.iter().find(|d| d.contains(x, y)) else {
        return;
    };
    let mut homes = HOMES.lock().unwrap();
    let home = homes.by_arrangement.entry(arrangement(&displays)).or_default();
    if home.display != d.uuid {
        home.display = d.uuid.clone();
        log::info!("[display] pet display set to {} ({} attached)", d.uuid, displays.len());
        save(app, &homes.by_arrangement);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trigger {
    DisplaysChanged,
    /// The page placed or re-fitted the overlay itself.
    PageFit,
}

/// Check, once things settle, that the pet is where it belongs. Calls made
/// while one is pending replace it.
pub fn schedule_check(app: &AppHandle, trigger: Trigger) {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(SETTLE);
        if GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || check(&handle, trigger));
    });
}

/// Main thread only.
fn check(app: &AppHandle, trigger: Trigger) {
    let Some(main) = app.get_webview_window(windows::MAIN) else {
        return;
    };
    let displays = macos::displays();
    if displays.is_empty() {
        return; // lid closed with nothing attached
    }
    let key = arrangement(&displays);
    let current = display_of(&main, &displays);

    let (home, arrived) = {
        let mut homes = HOMES.lock().unwrap();
        let arrived = homes.settled.as_ref() != Some(&key);
        if !homes.by_arrangement.contains_key(&key) {
            // An arrangement not seen before. Adopt the display only once the
            // page has placed the overlay (at launch it restores its own
            // choice); a bare display change says nothing about intent.
            let Some(cur) = current.filter(|_| trigger == Trigger::PageFit) else {
                return;
            };
            let home = Home { display: cur.uuid.clone(), placement: None };
            homes.by_arrangement.insert(key.clone(), home);
            log::info!("[display] pet display is {} ({} attached)", cur.uuid, displays.len());
            save(app, &homes.by_arrangement);
        }
        homes.settled = Some(key.clone());
        (homes.by_arrangement[&key].clone(), arrived)
    };
    let Some(target) = displays.iter().find(|d| d.uuid == home.display) else {
        return;
    };

    let moved = current.is_none_or(|c| c.uuid != target.uuid);
    if moved {
        for label in [windows::MAIN, windows::TOAST] {
            if let Some(ptr) = app.get_webview_window(label).and_then(|w| w.ns_window().ok()) {
                macos::set_frame_top_left(ptr, target.x, target.y, target.w, target.h);
            }
        }
        windows::refresh_main_geometry(app);
        windows::recenter_aux_windows(app, |w| {
            display_of(w, &displays).is_none_or(|d| d.uuid != target.uuid)
        });
        input::reevaluate(app);
        log::info!(
            "[display] pet moved back to its display {} at ({}, {}) {}x{}; was on {}",
            target.uuid,
            target.x,
            target.y,
            target.w,
            target.h,
            current.map_or("no display", |c| c.uuid.as_str()),
        );
    }

    let script = match &home.placement {
        // Back in this arrangement, or back on this display: the page has
        // since squeezed the pet onto another one.
        Some(placement) if moved || arrived => {
            log::info!("[display] restoring the pet's position on {}", target.uuid);
            // The overlay is one point short of the display (see `set_frame_top_left`).
            format!(
                "window.__wuwaPort&&window.__wuwaPort.restorePlacement({},{},{})",
                target.w,
                target.h - 1.0,
                serde_json::Value::from(placement.as_str()),
            )
        }
        Some(_) => return,
        None => "window.__wuwaPort&&window.__wuwaPort.reportPlacement()".into(),
    };
    if let Err(e) = main.eval(script) {
        log::warn!("[display] could not reach the pet page: {e}");
    }
}

/// The page stored a new pet placement (see `init.js`).
#[tauri::command]
pub async fn report_pet_placement(app: AppHandle, placement: String) -> Result<(), String> {
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let Some(main) = handle.get_webview_window(windows::MAIN) else {
            return;
        };
        let displays = macos::displays();
        let key = arrangement(&displays);
        let Some(current) = display_of(&main, &displays) else {
            return;
        };
        let mut homes = HOMES.lock().unwrap();
        if homes.settled.as_ref() != Some(&key) {
            return;
        }
        let Some(home) = homes.by_arrangement.get_mut(&key) else {
            return;
        };
        if home.display == current.uuid && home.placement.as_ref() != Some(&placement) {
            home.placement = Some(placement);
            save(&handle, &homes.by_arrangement);
        }
    })
    .map_err(|e| e.to_string())
}
