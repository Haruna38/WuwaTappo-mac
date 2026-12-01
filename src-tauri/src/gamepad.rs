//! Game controller input through Apple's GameController framework.
//!
//! The frontend counts one click per `gamepad-button-press` event. The
//! Windows build reads XInput pads and (since 1.0.6) DualSense reports; on
//! macOS the system framework already normalises every supported pad
//! (DualSense, DualShock 4, Xbox, Switch Pro, MFi) into one profile, so a
//! single observer covers them all.
//!
//! Everything here runs on the main thread: GameController delivers its
//! callbacks on `GCController.handlerQueue`, which is the main queue.

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSOperationQueue};
use objc2_game_controller::{
    GCController, GCControllerButtonInput, GCControllerDidConnectNotification,
    GCControllerDidDisconnectNotification, GCControllerDirectionPad, GCControllerElement,
    GCDevice, GCExtendedGamepad,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Analog inputs (triggers, sticks) press above this value...
const ANALOG_PRESS: f32 = 0.5;
/// ...and release below this one, so a value hovering at the threshold or a
/// drifting stick does not produce a stream of presses.
const ANALOG_RELEASE: f32 = 0.3;

/// Button names as the Windows build reports them, indexed by bit.
const BUTTONS: [&str; 24] = [
    "dpad-up",
    "dpad-down",
    "dpad-left",
    "dpad-right",
    "start",
    "back",
    "left-stick",
    "right-stick",
    "left-shoulder",
    "right-shoulder",
    "a",
    "b",
    "x",
    "y",
    "left-trigger",
    "right-trigger",
    "left-stick-up",
    "left-stick-right",
    "left-stick-down",
    "left-stick-left",
    "right-stick-up",
    "right-stick-right",
    "right-stick-down",
    "right-stick-left",
];

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ButtonPress {
    device_id: u32,
    button: &'static str,
}

static NEXT_DEVICE_ID: AtomicU32 = AtomicU32::new(1);

/// Start observing controllers. Call once, on the main thread.
pub fn start(app: AppHandle) {
    unsafe {
        // The pet is never the frontmost app; without this the framework
        // only delivers input while our app is active.
        GCController::setShouldMonitorBackgroundEvents(true);

        let center = NSNotificationCenter::defaultCenter();
        let queue = NSOperationQueue::mainQueue();

        let app_connect = app.clone();
        let on_connect = RcBlock::new(move |note: NonNull<NSNotification>| {
            let controller = note
                .as_ref()
                .object()
                .and_then(|o| o.downcast::<GCController>().ok());
            if let Some(controller) = controller {
                attach(&app_connect, &controller);
            }
        });
        // The notification center keeps each observer registered (and its
        // block alive) for the life of the process, which is what we want.
        let _ = center.addObserverForName_object_queue_usingBlock(
            Some(GCControllerDidConnectNotification),
            None,
            Some(&queue),
            &on_connect,
        );

        let on_disconnect = RcBlock::new(move |note: NonNull<NSNotification>| {
            let name = note
                .as_ref()
                .object()
                .and_then(|o| o.downcast::<GCController>().ok())
                .map(|c| describe(&c))
                .unwrap_or_default();
            log::info!("[gamepad] disconnected: {name}");
        });
        let _ = center.addObserverForName_object_queue_usingBlock(
            Some(GCControllerDidDisconnectNotification),
            None,
            Some(&queue),
            &on_disconnect,
        );

        // Controllers that were already paired when the app started.
        for controller in GCController::controllers().iter() {
            attach(&app, &controller);
        }
    }
    log::info!("[gamepad] input observer started");
}

unsafe fn describe(controller: &GCController) -> String {
    let vendor = controller
        .vendorName()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown".into());
    format!("{vendor} ({})", controller.productCategory())
}

/// Install the value-changed handler on a controller. Installing it again
/// (a connect notification for a pad we already saw) just replaces the
/// previous handler.
unsafe fn attach(app: &AppHandle, controller: &Retained<GCController>) {
    let Some(gamepad) = controller.extendedGamepad() else {
        log::info!(
            "[gamepad] ignoring {}: no extended gamepad profile",
            describe(controller)
        );
        return;
    };
    let device_id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    log::info!("[gamepad] connected: {} id={device_id}", describe(controller));

    let app = app.clone();
    // Start from the current state so buttons held during connect do not count.
    let previous = Cell::new(read_state(&gamepad, 0));
    let handler = RcBlock::new(
        move |gamepad: NonNull<GCExtendedGamepad>, _element: NonNull<GCControllerElement>| {
            let state = read_state(gamepad.as_ref(), previous.get());
            let pressed = state & !previous.get();
            previous.set(state);
            for (bit, button) in BUTTONS.iter().enumerate() {
                if pressed & (1 << bit) != 0 {
                    log::debug!("[gamepad] press id={device_id} button={button}");
                    let _ = app.emit(
                        "gamepad-button-press",
                        ButtonPress {
                            device_id,
                            button,
                        },
                    );
                }
            }
        },
    );
    // The property copies the block, so ours can be released afterwards.
    gamepad.setValueChangedHandler(RcBlock::as_ptr(&handler));
}

fn analog(value: f32, was_pressed: bool) -> bool {
    value > if was_pressed { ANALOG_RELEASE } else { ANALOG_PRESS }
}

/// Bitmask of the pressed inputs, in `BUTTONS` order. `previous` supplies
/// the hysteresis state for the analog inputs.
unsafe fn read_state(gamepad: &GCExtendedGamepad, previous: u32) -> u32 {
    let mut state = 0u32;
    let mut bit = 0u32;
    let mut push = |pressed: bool| {
        if pressed {
            state |= 1 << bit;
        }
        bit += 1;
    };
    let digital = |b: &GCControllerButtonInput| b.isPressed();
    let optional = |b: Option<Retained<GCControllerButtonInput>>| b.map_or(false, |b| b.isPressed());
    let was = |index: u32| previous & (1 << index) != 0;

    let dpad = gamepad.dpad();
    push(digital(&dpad.up()));
    push(digital(&dpad.down()));
    push(digital(&dpad.left()));
    push(digital(&dpad.right()));
    push(digital(&gamepad.buttonMenu()));
    push(optional(gamepad.buttonOptions()));
    push(optional(gamepad.leftThumbstickButton()));
    push(optional(gamepad.rightThumbstickButton()));
    push(digital(&gamepad.leftShoulder()));
    push(digital(&gamepad.rightShoulder()));
    push(digital(&gamepad.buttonA()));
    push(digital(&gamepad.buttonB()));
    push(digital(&gamepad.buttonX()));
    push(digital(&gamepad.buttonY()));
    push(analog(gamepad.leftTrigger().value(), was(14)));
    push(analog(gamepad.rightTrigger().value(), was(15)));
    let mut stick = |pad: &GCControllerDirectionPad, first: u32| {
        let x = pad.xAxis().value();
        let y = pad.yAxis().value();
        push(analog(y, was(first)));
        push(analog(x, was(first + 1)));
        push(analog(-y, was(first + 2)));
        push(analog(-x, was(first + 3)));
    };
    stick(&gamepad.leftThumbstick(), 16);
    stick(&gamepad.rightThumbstick(), 20);
    state
}
