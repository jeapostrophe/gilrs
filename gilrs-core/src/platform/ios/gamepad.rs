// Copyright 2016-2018 Mateusz Sieczko and other GilRs Developers
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

use std::collections::VecDeque;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::time::{Duration, Instant, SystemTime};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop, NSString};
use objc2_game_controller::{
    GCButtonElement, GCController, GCControllerButtonInput, GCControllerLiveInput, GCDevice,
    GCDevicePhysicalInputState, GCDirectionPadElement, GCExtendedGamepad, GCSystemGestureState,
    GCXboxGamepad,
};
use uuid::Uuid;

use super::FfDevice;
use crate::{AxisInfo, Event, EventType, PlatformError, PowerInfo};

/// Full scale for an axis value handed upward.
///
/// GameController reports `f32` in `[-1, 1]` (sticks) or `[0, 1]` (triggers);
/// gilrs wants an `i32` plus an [`AxisInfo`] range to divide it by. The number
/// itself is arbitrary — it cancels out — but it is **odd-free on purpose**:
/// `gilrs::gamepad::axis_value` adds a correction when `max - min` is odd, and a
/// symmetric `-32767..=32767` avoids ever exercising it.
const AXIS_MAX: i32 = 32767;

/// A stick or trigger reading, in the units [`AXIS_MAX`] defines.
fn scaled(v: f32) -> i32 {
    (v * AXIS_MAX as f32) as i32
}

/// How much an axis must move before it is worth an event.
///
/// GameController re-reports a resting analog stick with tiny float jitter, and
/// this backend polls rather than being edge-driven, so without a floor every
/// poll of an untouched pad would enqueue four `AxisValueChanged` events — which
/// on the station is an idle lock that never fires, since raw input is what the
/// idle timer watches. One count is below what any consumer can resolve
/// (1/32767 of full scale) and still collapses the jitter.
const AXIS_EPSILON: i32 = 1;

/// A button's analog value above which it counts as pressed.
///
/// Apple's own threshold: `GCControllerButtonInput.isPressed` is documented as
/// `value >= 0.0` being released and any positive value pressed, but real pads
/// report small non-zero values at rest on the triggers, so this uses the same
/// half-scale point SDL does rather than trusting `isPressed`.
const PRESS: f32 = 0.5;

/// A change older than this is not the one a poll just saw: a poll comes every frame, so a
/// stale stamp means the change came some other way (a seeded state, a reconnect).
const STALE_RECEIPT: Duration = Duration::from_secs(1);

/// **How long before now an input changed**, from GameController's stamp of the change `at`
/// and its `latency`, the interval from `at` to now as GameController reads it. The headers tie
/// `at` to no clock ("not relative to any specific point in time", `GCPressedStateInput.h`), so
/// only the latency is read as a time; `at` only says whether there was a change at all (zero:
/// none since the pad connected, when the latency reads the whole uptime, as on macOS). `None`
/// too for a latency that is no receipt of a change this poll saw: negative, or
/// [`STALE_RECEIPT`] or more.
fn change_age(at: f64, latency: f64) -> Option<Duration> {
    (at > 0.0 && (0.0..STALE_RECEIPT.as_secs_f64()).contains(&latency))
        .then(|| Duration::from_secs_f64(latency))
}

/// **The age of a button's own change to `is`**, the poll's state of it, from the live input's
/// `pressed` state and its stamps ([`change_age`]): `None` where `pressed` is not `is`, since the
/// stamp is then of some other change. The live input's pressed state is not the poll's: it
/// flips at its own threshold with hysteresis, not at [`PRESS`], and it may not have taken the
/// report the profile shows yet.
fn own_change_age(is: bool, pressed: bool, at: f64, latency: f64) -> Option<Duration> {
    (is == pressed).then(|| change_age(at, latency)).flatten()
}

/// **The time an event is stamped with**: `poll` less the age of the change, the button's own
/// where it has one, else the pad's last event's (which a stick's jitter after the press can
/// make late), else the poll itself.
fn receipt(poll: SystemTime, own: Option<Duration>, pad: Option<Duration>) -> SystemTime {
    own.or(pad)
        .and_then(|age| poll.checked_sub(age))
        .unwrap_or(poll)
}

/// Where the live input keeps a button.
#[derive(Clone, Copy)]
enum Live {
    /// One of `GCDevicePhysicalInputState.buttons`, by its `GCInput` name.
    Button(Option<&'static NSString>),
    /// A direction of the `GCInputDirectionPad` d-pad.
    DPad(fn(&ProtocolObject<dyn GCDirectionPadElement>) -> Retained<AnyObject>),
}

/// One button: its code, its value on the profile ([`Gamepad::read`]), and where the live input
/// keeps its pressed state ([`Gamepad::own_age`]).
struct PadButton {
    code: EvCode,
    value: fn(&GCExtendedGamepad) -> f32,
    live: Live,
}

/// **Every button, in [`native_ev_codes::BUTTONS`]' order**, which a test holds it to: one row
/// a button, so its value and its stamp cannot come from two buttons. A function, as the
/// `GCInput` names are extern statics, which no `static` initializer can read; the `allow` is
/// [`default_mode`]'s.
#[allow(unused_unsafe)]
fn pad_buttons() -> [PadButton; native_ev_codes::BUTTONS.len()] {
    use native_ev_codes::*;
    use objc2_game_controller::*;
    type Value = fn(&GCExtendedGamepad) -> f32;
    fn button(code: EvCode, value: Value, name: Option<&'static NSString>) -> PadButton {
        PadButton {
            code,
            value,
            live: Live::Button(name),
        }
    }
    fn dpad(
        code: EvCode,
        value: Value,
        dir: fn(&ProtocolObject<dyn GCDirectionPadElement>) -> Retained<AnyObject>,
    ) -> PadButton {
        PadButton {
            code,
            value,
            live: Live::DPad(dir),
        }
    }
    fn or0(b: Option<Retained<GCControllerButtonInput>>) -> f32 {
        b.map_or(0.0, |b| unsafe { b.value() })
    }
    unsafe {
        [
            button(BTN_SOUTH, |g| g.buttonA().value(), GCInputButtonA),
            button(BTN_EAST, |g| g.buttonB().value(), GCInputButtonB),
            button(BTN_WEST, |g| g.buttonX().value(), GCInputButtonX),
            button(BTN_NORTH, |g| g.buttonY().value(), GCInputButtonY),
            button(BTN_LT, |g| g.leftShoulder().value(), GCInputLeftShoulder),
            button(BTN_RT, |g| g.rightShoulder().value(), GCInputRightShoulder),
            button(BTN_SELECT, |g| or0(g.buttonOptions()), GCInputButtonOptions),
            button(BTN_START, |g| g.buttonMenu().value(), GCInputButtonMenu),
            button(BTN_MODE, |g| or0(g.buttonHome()), GCInputButtonHome),
            button(
                BTN_LTHUMB,
                |g| or0(g.leftThumbstickButton()),
                GCInputLeftThumbstickButton,
            ),
            button(
                BTN_RTHUMB,
                |g| or0(g.rightThumbstickButton()),
                GCInputRightThumbstickButton,
            ),
            dpad(BTN_DPAD_UP, |g| g.dpad().up().value(), |d| d.up()),
            dpad(BTN_DPAD_DOWN, |g| g.dpad().down().value(), |d| d.down()),
            dpad(BTN_DPAD_LEFT, |g| g.dpad().left().value(), |d| d.left()),
            dpad(BTN_DPAD_RIGHT, |g| g.dpad().right().value(), |d| d.right()),
        ]
    }
}

#[derive(Debug)]
pub struct Gilrs {
    gamepads: Vec<Gamepad>,
    /// Events produced by the last poll and not yet handed out. `next_event`
    /// drains this before doing any work, exactly as the `wasm` backend does.
    queue: VecDeque<Event>,
    /// Set once, after the first controller is seen. See [`Gilrs::poll`].
    background_events_set: bool,
}

impl Gilrs {
    pub(crate) fn new() -> Result<Self, PlatformError> {
        let mut gilrs = Gilrs {
            gamepads: Vec::new(),
            queue: VecDeque::new(),
            background_events_set: false,
        };
        // **The boot touch. Load-bearing on macOS — and on iOS, poison if it
        // happens before `UIApplicationMain`.** GameController initializes lazily
        // on first contact with its API: measured on macOS 15.3.1, a process that
        // pumps the run loop for 1.2s *before* calling anything still sees zero
        // controllers, while one that calls `controllers()` first sees the
        // attached pad after ~3 run-loop turns. So on macOS this call is not the
        // enumeration — it is what makes the enumeration possible. (Same finding
        // as MAME PR #15129, which fixed the identical symptom.)
        //
        // On iPadOS the same call made before `UIApplicationMain` breaks
        // controller input **for the entire life of the process**, and does it
        // silently: `controllers()` returns a fully-populated, correctly-mapped
        // `GCExtendedGamepad` — 49 named elements, the right product category —
        // whose values then never change, whose `valueChangedHandler` is never
        // invoked, and for which `GCControllerDidConnectNotification` is never
        // posted. Measured on iPadOS 26.4.2 against a wired DualShock-4-class
        // stick: 9000 polls at 60 Hz of unbroken zeros. Construct the `Gilrs`
        // after `UIApplicationMain` instead and the first `controllers()` comes
        // back *empty*, the connect notification arrives ~11ms later, and input
        // flows. So on iOS a consumer must not build a `Gilrs` until the app is
        // running, and nothing in this function can enforce that for it.
        let _ = unsafe { GCController::controllers() };
        // Discover synchronously so `last_gamepad_hint` is right before the
        // wrapper's `finish_gamepads_creation` reads it — which is what makes
        // `gilrs/examples/gamepad_info.rs` useful here, unlike on `macos` where
        // discovery is asynchronous and that example prints nothing.
        // GameController answers the boot touch asynchronously — measured at ~3
        // run-loop turns on macOS — so give it a bounded moment before the first
        // enumeration. Discovering synchronously here is what lets
        // `last_gamepad_hint` be right before the wrapper reads it.
        //
        // **Only when nobody else is running this loop**, for the reason
        // [`pump_once`] gives at length and with one addition: this is the
        // *construction* path, so a host that builds its `Gilrs` from inside its
        // own run-loop callback pays the nested-activation abort here rather
        // than at the first poll. winit's iOS backend does exactly that if a
        // consumer constructs from `resumed`, and aborts with `ProcessingRedraws
        // happened unexpectedly`.
        //
        // Skipping the wait costs nothing on a host with a running loop: it will
        // deliver the pad through that loop within a frame or two, and every
        // `poll` re-enumerates. What it buys is that a `Gilrs` built *after*
        // `UIApplicationMain` — which on iPadOS is the only way a pad is ever
        // readable at all — does not take the host down.
        if !host_runs_loop() {
            let deadline = Instant::now() + Duration::from_millis(50);
            while unsafe { GCController::controllers() }.is_empty() && Instant::now() < deadline {
                pump_for(Duration::from_millis(2));
            }
        }
        gilrs.poll();
        Ok(gilrs)
    }

    pub(crate) fn next_event(&mut self) -> Option<Event> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        self.poll();
        self.queue.pop_front()
    }

    pub(crate) fn next_event_blocking(&mut self, timeout: Option<Duration>) -> Option<Event> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(ev) = self.next_event() {
                return Some(ev);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return None;
            }
            // The run loop is where connect/disconnect notifications and fresh
            // input land, so waiting *is* pumping it. `runMode:beforeDate:`
            // returns as soon as it has serviced anything, so this is not a spin.
            pump_for(Duration::from_millis(4));
        }
    }

    pub fn gamepad(&self, id: usize) -> Option<&Gamepad> {
        self.gamepads.get(id)
    }

    pub fn last_gamepad_hint(&self) -> usize {
        self.gamepads.len()
    }

    /// One pass: service the run loop, reconcile the controller list, then diff
    /// every connected pad's inputs against what it read last time.
    fn poll(&mut self) {
        pump_once();
        let controllers = unsafe { GCController::controllers() };

        if !self.background_events_set && !controllers.is_empty() {
            // **macOS only, and it defaults the wrong way for a cabinet.** With
            // it false — the default since macOS 11.3 — every axis and button
            // reads 0 whenever the app is not frontmost, which is
            // indistinguishable from a broken backend. Apple's header says the
            // property is ignored on iOS and tvOS, so this is unconditional.
            //
            // Set *after* a controller exists rather than in `new`: SDL carries a
            // macOS crash fix for setting it before the framework has any.
            unsafe { GCController::setShouldMonitorBackgroundEvents(true) };
            self.background_events_set = true;
        }

        // Mark everything absent, then un-mark what we find. Slots are never
        // removed — a disconnected pad keeps its index so ids stay dense and
        // ascending, which the wrapper's `next_event_priv` requires (it rejects
        // an out-of-order `Connected` id outright).
        let mut seen = vec![false; self.gamepads.len()];
        for controller in controllers.iter() {
            let Some(gamepad) = (unsafe { controller.extendedGamepad() }) else {
                // No extended profile: a remote, a `GCMicroGamepad`, or a racing
                // wheel. gilrs has no vocabulary for those, so it is not a
                // gamepad as far as this backend is concerned.
                continue;
            };
            match self.gamepads.iter().position(|g| g.is(&controller)) {
                Some(id) => {
                    seen[id] = true;
                    if !self.gamepads[id].is_connected {
                        self.gamepads[id].is_connected = true;
                        // Re-claim, because this path does NOT go through
                        // `Gamepad::new`: the framework handed back the *same*
                        // `GCController` instance for a pad that dropped and came
                        // back, so the slot is reused and the claim made at
                        // construction would never be repeated. Whether iOS resets
                        // `preferredSystemGestureState` across a reconnect is not
                        // documented either way, and on an arcade station an
                        // unplug/replug of the stick is routine — so re-assert it
                        // rather than find out by losing Select again. Three objc
                        // message sends, and setting a state that is already set is
                        // a no-op.
                        let pad = &self.gamepads[id];
                        claim_system_gesture_buttons(&pad.profile, &pad.name);
                        self.queue.push_back(Event::new(id, EventType::Connected));
                    }
                }
                None => {
                    let id = self.gamepads.len();
                    self.gamepads
                        .push(Gamepad::new(controller.clone(), gamepad));
                    seen.push(true);
                    self.queue.push_back(Event::new(id, EventType::Connected));
                }
            }
        }
        for (id, present) in seen.iter().enumerate() {
            if !present && self.gamepads[id].is_connected {
                self.gamepads[id].is_connected = false;
                self.queue
                    .push_back(Event::new(id, EventType::Disconnected));
            }
        }

        for id in 0..self.gamepads.len() {
            if self.gamepads[id].is_connected {
                let mut out = Vec::new();
                self.gamepads[id].diff(id, &mut out);
                self.queue.extend(out);
            }
        }
    }
}

/// Service the main run loop once, without blocking.
///
/// GameController delivers everything — device arrival, departure and input —
/// through the run loop, so a poll-based backend has to turn it by hand. This is
/// the whole of this backend's threading model: no worker thread, no callbacks,
/// nothing to synchronize, unlike `platform::macos` which runs an IOKit manager
/// on its own thread and ships events over a channel.
/// `NSDefaultRunLoopMode`, in the one place that has to spell it.
///
/// The `allow` is a per-target difference in the binding, not sloppiness:
/// `objc2-foundation` exposes this as an `unsafe` extern static on macOS and a
/// safe one on iOS, so an `unsafe` block is *required* on one host and *warns*
/// on the other. One wrapper takes the wart instead of two call sites.
#[allow(unused_unsafe)]
fn default_mode() -> &'static objc2_foundation::NSRunLoopMode {
    unsafe { NSDefaultRunLoopMode }
}

/// Whether some other code is already turning this thread's run loop.
///
/// `currentMode` is `nil` exactly when this thread's run loop is not running,
/// so this is the question "is a host already servicing it" rather than "which
/// OS is this". Both [`Gilrs::new`] and [`pump_once`] ask it, for the same
/// reason and with the same consequence if they get it wrong: pumping inside
/// someone else's run-loop callback starts a nested activation, which on iOS
/// re-fires winit's observers while its `AppState` is mid-callback and aborts
/// through `bug!`.
fn host_runs_loop() -> bool {
    NSRunLoop::currentRunLoop().currentMode().is_some()
}

fn pump_once() {
    // **Only pump a run loop nobody else is running, and this guard is the
    // difference between working and crashing the iOS host.**
    //
    // `currentMode` is `nil` exactly when this thread's run loop is not running.
    // That distinguishes the two situations this backend is polled from:
    //
    // - **Nothing is driving the loop** — a terminal example, or `Gilrs::new`
    //   before the host's event loop starts. GameController delivers device
    //   arrival and input through the run loop, so if we do not turn it, nothing
    //   ever happens. Pump.
    // - **A host is already inside a run-loop callback** — on iOS the frontend
    //   steps the emulator from winit's `about_to_wait`, which is dispatched from
    //   a `kCFRunLoopBeforeWaiting` observer. Pumping *there* starts a nested
    //   activation and re-fires winit's observers (they are registered in
    //   `kCFRunLoopDefaultMode`) while its `AppState` is `InUserCallback` — a
    //   state its `wakeup_transition` has no arm for, so it aborts through
    //   `bug!`. Do not pump; the host's own loop is already servicing
    //   GameController, and this poll only has to *read* what it left behind.
    //
    // A `cfg(target_os)` would get the common cases right and lie about the
    // edges — `Gilrs::new` on iOS runs before `UIApplicationMain`, and the macOS
    // frontend steps outside the winit handler, so on both hosts the answer
    // differs between the two call sites rather than between the platforms. The
    // question is never "which OS" but "is someone else already turning this
    // loop", so that is what this asks.
    if host_runs_loop() {
        return;
    }

    // **Drain, do not tick.** `runMode:beforeDate:` services at most *one* input
    // source per call and returns whether it ran at all, so a single call with a
    // now-date leaves anything queued behind it sitting there — which showed up
    // as `new()` finding zero controllers with a pad plainly attached. Loop until
    // it reports nothing left.
    //
    // The bound is a backstop, not a tuning knob: without it a source that
    // re-arms itself every time it is serviced would spin here forever. Measured
    // cost when this path does run: p50 89us, p99 265us — and note that is the
    // *whole run loop*, not GameController, whose seventeen element reads are
    // p50 1us together. The tail belongs to whatever else is scheduled on the
    // thread, which is a second reason not to run it under a host that has its
    // own loop.
    let rl = NSRunLoop::currentRunLoop();
    for _ in 0..64 {
        let now = NSDate::dateWithTimeIntervalSinceNow(0.0);
        if !rl.runMode_beforeDate(default_mode(), &now) {
            break;
        }
    }
}

/// Wait up to `d` for the run loop to have something to do.
fn pump_for(d: Duration) {
    let rl = NSRunLoop::currentRunLoop();
    let until = NSDate::dateWithTimeIntervalSinceNow(d.as_secs_f64());
    rl.runMode_beforeDate(default_mode(), &until);
}

/// Everything this backend reads off one pad, as of the last poll.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct State {
    buttons: [bool; native_ev_codes::BUTTONS.len()],
    axes: [i32; native_ev_codes::AXES.len()],
}

pub struct Gamepad {
    controller: Retained<GCController>,
    profile: Retained<GCExtendedGamepad>,
    /// The same pad's live input, read for when its inputs changed ([`Gamepad::own_age`]).
    input: Retained<GCControllerLiveInput>,
    name: String,
    is_connected: bool,
    state: State,
}

// SAFETY (and the honest limit of it): `gilrs` asserts `Gilrs: Send` at crate
// level (`const _: () = assert_send::<Gilrs>()`), and `Retained<T>` is `Send`
// only when `T: Send + Sync`, which no `objc2` framework type claims. The same
// obstacle is why `platform::macos` writes `unsafe impl Send/Sync for
// IOHIDDevice`.
//
// It is sound as far as `Send` actually promises — memory safety. These are
// refcounted Objective-C objects whose retain/release is atomic, so moving one
// between threads cannot corrupt anything, and reading element values off the
// main thread was measured to work.
//
// **What it does NOT promise, and what a caller must know**: GameController
// delivers device arrival, departure and input through the *main* run loop
// (`GCDevice.handlerQueue` defaults to main), while `Gilrs::poll` pumps
// `NSRunLoop::currentRunLoop()`. Move a `Gilrs` to another thread and it stays
// memory-safe but goes deaf — it pumps a run loop nothing is scheduled on. So
// this backend must be created and polled on the main thread. That is what the
// frontend does anyway, and it is not a constraint the type system can carry
// while `gilrs` demands `Send`.
unsafe impl Send for Gamepad {}
unsafe impl Sync for Gamepad {}

impl std::fmt::Debug for Gamepad {
    /// Hand-written because `Retained<GCController>` is not `Debug`, and
    /// `crate::Gamepad` derives it.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Gamepad")
            .field("name", &self.name)
            .field("is_connected", &self.is_connected)
            .finish_non_exhaustive()
    }
}

/// Take the menu-class buttons back from iOS, so the app — not the system —
/// gets them.
///
/// **The bug this fixes.** `GCControllerElement.preferredSystemGestureState`
/// governs what happens to a button the system has bound to a *system gesture*:
/// at the default `Enabled` the OS gesture recognizer runs **first**, and if it
/// claims the press the app never learns the button was touched at all (Apple's
/// `GCControllerElement.h`, verbatim: "If a long press is detected, input will
/// not be forwarded to your app (your application won't see the Options button
/// was pressed at all)"). On iPadOS 26 the Games overlay is bound this way, and
/// the symptom on the arcade station was exact: the stick's **Select** — a
/// GP2040-CE in PS4 mode, which GameController maps to
/// `GCExtendedGamepad.buttonOptions` — never reached the emulator, so no coin
/// could be inserted, and Settings ▸ General ▸ Game Controllers does not even
/// list the button to turn it off.
///
/// `Disabled` is the right level, not `AlwaysReceive`: `AlwaysReceive` only
/// removes the *delay* and still lets the gesture fire alongside the press, so a
/// held Select would keep summoning the overlay over a running game.
///
/// **What is claimed, and what is deliberately not.**
///
/// - `buttonOptions` (PS4 *Share*, the stick's Select) is claimed: it is the
///   button the symptom was about, and on the iPad the system confirmed it —
///   `isBoundToSystemGesture` came back true for it and for nothing else.
/// - `buttonMenu` (PS4 *Options*, the stick's Start) is claimed too, as
///   insurance rather than on evidence. Apple's header calls it the "primary
///   menu button" and `buttonOptions` the "secondary" one, but it never says the
///   pair is a reserved *class*, and `boundToSystemGesture` "defaults to NO for
///   most elements" — so this is a cheap hedge against the next iPadOS binding a
///   button an arcade stick uses, not a documented requirement.
/// - `buttonShare`, where it exists, is claimed too. It lives on
///   `GCXboxGamepad`, not on `GCExtendedGamepad`, so it needs the downcast
///   below; `GCXboxGamepad.h` says outright that it "is reserved by the system
///   for screenshot and video recording gestures" and names this same property
///   as the way to take it.
/// - **`buttonHome` is claimed as well, at the user's direction.** The first
///   cut left it to the system, reasoning that its binding is the user's way
///   *out* of a full-screen app; Jay ruled otherwise (2026-09-01): "I would
///   claim the Home button, FWIW. I have no use for Apple Games and would want
///   every button available for binding in retro-trainer." Leaving the app is
///   Guided Access's job on the station — the OS gates it behind the user's
///   own passcode, and no controller button is part of that — so the escape
///   hatch this button offered was never the one in use. Apple's header allows
///   it ("If the system does not consume button home events, they will be
///   passed to your application"). Where the profile has no Home button the
///   entry is simply absent.
///
/// The property is documented as *preferred*, "not guaranteed to be respected by
/// the system", so this logs what the OS said each button's binding was before
/// the change — that line is the only evidence available on-device about whether
/// a swallowed button was in fact system-bound.
fn claim_system_gesture_buttons(profile: &GCExtendedGamepad, name: &str) {
    let mut claimed: Vec<&'static str> = Vec::new();
    let mut bound: Vec<&'static str> = Vec::new();
    // `downcast_ref` is safe in objc2 — it reaches `AnyObject::downcast_ref`
    // through `Deref` and checks the class. Only the message sends below need an
    // `unsafe`, and they get one each rather than one wrapped around the whole
    // body, so the bookkeeping and the logging are not sitting inside it.
    let xbox = profile.downcast_ref::<GCXboxGamepad>();
    let candidates: [(&'static str, Option<Retained<GCControllerButtonInput>>); 4] = unsafe {
        [
            ("buttonOptions", profile.buttonOptions()),
            ("buttonMenu", Some(profile.buttonMenu())),
            ("buttonShare", xbox.and_then(|x| x.buttonShare())),
            ("buttonHome", profile.buttonHome()),
        ]
    };
    for (button_name, button) in candidates {
        let Some(button) = button else { continue };
        if unsafe { button.isBoundToSystemGesture() } {
            bound.push(button_name);
        }
        unsafe { button.setPreferredSystemGestureState(GCSystemGestureState::Disabled) };
        claimed.push(button_name);
    }
    log::info!(
        "{name}: claiming {claimed:?} from the system gesture recognizer \
         (the system reported {bound:?} bound to a gesture)"
    );
}

impl Gamepad {
    fn new(controller: Retained<GCController>, profile: Retained<GCExtendedGamepad>) -> Gamepad {
        let name = unsafe { controller.vendorName() }
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Unknown Controller".to_owned());
        let input = unsafe { controller.input() };
        let mut gamepad = Gamepad {
            controller,
            profile,
            input,
            name,
            is_connected: true,
            state: State::default(),
        };
        claim_system_gesture_buttons(&gamepad.profile, &gamepad.name);
        // Seed from the live pad rather than from `State::default`, so a button
        // already held when the app starts does not arrive as a press.
        gamepad.state = gamepad.read();
        gamepad
    }

    /// Whether `other` is the same physical pad as this one.
    ///
    /// Pointer identity on the `GCController`: the framework hands back the same
    /// instance for the lifetime of a connection, and there is nothing better to
    /// key on — `vendorName` is not unique and Apple's header says explicitly it
    /// "should not be used as a key in a dictionary", and the real VID/PID are
    /// masked by GameController (SDL fabricates them from the product category).
    fn is(&self, other: &GCController) -> bool {
        std::ptr::eq(Retained::as_ptr(&self.controller), other)
    }

    /// Every input, right now.
    fn read(&self) -> State {
        let g = &self.profile;
        let mut state = State::default();
        for (slot, b) in state.buttons.iter_mut().zip(pad_buttons()) {
            *slot = (b.value)(g) >= PRESS;
        }
        unsafe {
            let (ls, rs) = (g.leftThumbstick(), g.rightThumbstick());
            state.axes = [
                scaled(ls.xAxis().value()),
                scaled(ls.yAxis().value()),
                scaled(rs.xAxis().value()),
                scaled(rs.yAxis().value()),
                scaled(g.leftTrigger().value()),
                scaled(g.rightTrigger().value()),
            ];
        }
        state
    }

    /// **How long before now button `b` last changed to `is`**, as GameController stamped the
    /// change when it took the pad's report: its `lastPressedStateLatency` on the live input
    /// ([`own_change_age`]). Not the profile's `lastEventTimestamp`, which is wall time, not
    /// uptime. `pressedInput` and the d-pad's directions are typed `AnyObject` in the bindings
    /// (a `GCPressedStateInput` and a `GCLinearInput` at once), so they are read by message.
    #[allow(unused_unsafe)] // [`default_mode`]'s reason
    fn own_age(&self, b: &PadButton, is: bool) -> Option<Duration> {
        let input = &self.input;
        let pressed: Retained<AnyObject> = unsafe {
            match b.live {
                Live::Button(name) => input
                    .buttons()
                    .objectForKeyedSubscript(name?)?
                    .pressedInput(),
                Live::DPad(dir) => {
                    let name = objc2_game_controller::GCInputDirectionPad?;
                    dir(&*input.dpads().objectForKeyedSubscript(name)?)
                }
            }
        };
        let (now, at, latency): (bool, f64, f64) = unsafe {
            (
                msg_send![&*pressed, isPressed],
                msg_send![&*pressed, lastPressedStateTimestamp],
                msg_send![&*pressed, lastPressedStateLatency],
            )
        };
        own_change_age(is, now, at, latency)
    }

    /// How long before now the pad's last event came: the live input's `lastEventLatency`.
    fn pad_age(&self) -> Option<Duration> {
        let input = &self.input;
        unsafe { change_age(input.lastEventTimestamp(), input.lastEventLatency()) }
    }

    /// Read once and append an event for everything that moved, a button stamped by its own
    /// change ([`own_age`](Self::own_age)), an axis by the pad's last event ([`receipt`]).
    fn diff(&mut self, id: usize, out: &mut Vec<Event>) {
        let now = self.read();
        let poll = crate::utils::time_now();
        let was = std::mem::replace(&mut self.state, now);
        let buttons: Vec<usize> = (0..now.buttons.len())
            .filter(|&i| was.buttons[i] != now.buttons[i])
            .collect();
        let axes: Vec<usize> = (0..now.axes.len())
            .filter(|&i| (was.axes[i] - now.axes[i]).abs() > AXIS_EPSILON)
            .collect();
        // Most polls move nothing, and read no stamps.
        if buttons.is_empty() && axes.is_empty() {
            return;
        }
        let pad = self.pad_age();
        let table = pad_buttons();
        for i in buttons {
            let (b, is) = (&table[i], now.buttons[i]);
            let event = if is {
                EventType::ButtonPressed(crate::EvCode(b.code))
            } else {
                EventType::ButtonReleased(crate::EvCode(b.code))
            };
            let time = receipt(poll, self.own_age(b, is), pad);
            out.push(Event { id, event, time });
        }
        for i in axes {
            let event =
                EventType::AxisValueChanged(now.axes[i], crate::EvCode(native_ev_codes::AXES[i]));
            let time = receipt(poll, None, pad);
            out.push(Event { id, event, time });
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// **Deliberately nil**, which forces `gilrs` onto `Mapping::default`.
    ///
    /// That is the whole reason this backend needs no SDL mapping entry: the
    /// codes below *are* `gilrs`'s native numbering, so the default mapping is
    /// already correct, and a lookup that missed is exactly what selects it.
    ///
    /// It also removes a hazard that only appears on the macOS test build. There
    /// `SDL_PLATFORM_NAME` is `"Mac OS X"` and the bundled database is populated,
    /// so a *real* SDL-style UUID could hit an entry — and `parse_sdl_mapping`
    /// resolves that entry's `bN`/`aN` as indices into `buttons()`/`axes()`.
    /// Those entries were authored against IOKit's element order, not this
    /// backend's, so the buttons would come out scrambled on the Mac and correct
    /// on the iPad. Nil on both hosts means one code path on both hosts.
    pub fn uuid(&self) -> Uuid {
        Uuid::nil()
    }

    /// `None`: GameController masks the real identifiers. SDL fabricates values
    /// from the product category rather than reading them, and Chromium
    /// documents the same masking; inventing a number here would be a lie that
    /// downstream mapping code could act on.
    pub fn vendor_id(&self) -> Option<u16> {
        None
    }

    pub fn product_id(&self) -> Option<u16> {
        None
    }

    pub fn power_info(&self) -> PowerInfo {
        // `GCDeviceBattery` exists but is `nil` on plenty of pads and needs
        // another feature of the binding crate; a wired pad — which is what a
        // cabinet uses — reports `isAttachedToDevice` and nothing else useful.
        if unsafe { self.controller.isAttachedToDevice() } {
            PowerInfo::Wired
        } else {
            PowerInfo::Unknown
        }
    }

    pub fn is_ff_supported(&self) -> bool {
        false
    }

    pub fn ff_device(&self) -> Option<FfDevice> {
        Some(FfDevice)
    }

    pub fn buttons(&self) -> &[EvCode] {
        &native_ev_codes::BUTTONS
    }

    pub fn axes(&self) -> &[EvCode] {
        &native_ev_codes::AXES
    }

    /// **Must answer for every code this backend ever emits**, or the wrapper
    /// panics: `next_event_priv` does `axis_info(nec).unwrap()` on every
    /// `AxisValueChanged`.
    ///
    /// The two ranges are different on purpose. A stick is bipolar and goes
    /// through `axis_value`, which maps `min..max` onto `-1.0..1.0`. A trigger is
    /// unipolar and is mapped to `Button::{Left,Right}Trigger2`, so it goes
    /// through `btn_value`, which maps `min..max` onto `0.0..1.0` — giving it
    /// `-AXIS_MAX` as a floor would report a resting trigger as half-pressed.
    pub(crate) fn axis_info(&self, nec: EvCode) -> Option<&AxisInfo> {
        const STICK: AxisInfo = AxisInfo {
            min: -AXIS_MAX,
            max: AXIS_MAX,
            deadzone: None,
        };
        const TRIGGER: AxisInfo = AxisInfo {
            min: 0,
            max: AXIS_MAX,
            deadzone: None,
        };
        match nec {
            native_ev_codes::AXIS_LT2 | native_ev_codes::AXIS_RT2 => Some(&TRIGGER),
            _ if native_ev_codes::AXES.contains(&nec) => Some(&STICK),
            _ => None,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.is_connected
    }
}

#[cfg_attr(
    feature = "serde-serialize",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct EvCode(u8);

impl EvCode {
    pub fn into_u32(self) -> u32 {
        self.0 as u32
    }
}

impl Display for EvCode {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        self.0.fmt(f)
    }
}

/// **The same numbering every pre-mapped backend uses**, and the reason this
/// backend needs no SDL entry: `gilrs::Mapping::default` is built from exactly
/// these constants, so emitting them yields `Button::South`, `RightTrigger`,
/// `Start` and the rest correctly, with `MappingSource::Driver`.
pub mod native_ev_codes {
    use super::EvCode;

    pub const AXIS_LSTICKX: EvCode = EvCode(0);
    pub const AXIS_LSTICKY: EvCode = EvCode(1);
    pub const AXIS_LEFTZ: EvCode = EvCode(2);
    pub const AXIS_RSTICKX: EvCode = EvCode(3);
    pub const AXIS_RSTICKY: EvCode = EvCode(4);
    pub const AXIS_RIGHTZ: EvCode = EvCode(5);
    pub const AXIS_DPADX: EvCode = EvCode(6);
    pub const AXIS_DPADY: EvCode = EvCode(7);
    pub const AXIS_RT: EvCode = EvCode(8);
    pub const AXIS_LT: EvCode = EvCode(9);
    pub const AXIS_RT2: EvCode = EvCode(10);
    pub const AXIS_LT2: EvCode = EvCode(11);

    pub const BTN_SOUTH: EvCode = EvCode(12);
    pub const BTN_EAST: EvCode = EvCode(13);
    pub const BTN_C: EvCode = EvCode(14);
    pub const BTN_NORTH: EvCode = EvCode(15);
    pub const BTN_WEST: EvCode = EvCode(16);
    pub const BTN_Z: EvCode = EvCode(17);
    pub const BTN_LT: EvCode = EvCode(18);
    pub const BTN_RT: EvCode = EvCode(19);
    pub const BTN_LT2: EvCode = EvCode(20);
    pub const BTN_RT2: EvCode = EvCode(21);
    pub const BTN_SELECT: EvCode = EvCode(22);
    pub const BTN_START: EvCode = EvCode(23);
    pub const BTN_MODE: EvCode = EvCode(24);
    pub const BTN_LTHUMB: EvCode = EvCode(25);
    pub const BTN_RTHUMB: EvCode = EvCode(26);

    pub const BTN_DPAD_UP: EvCode = EvCode(27);
    pub const BTN_DPAD_DOWN: EvCode = EvCode(28);
    pub const BTN_DPAD_LEFT: EvCode = EvCode(29);
    pub const BTN_DPAD_RIGHT: EvCode = EvCode(30);

    /// What `gilrs`'s `axis_dpad_to_button` filter keys a hat's d-pad directions by. Here they are
    /// the d-pad buttons' own codes, which no other control can have.
    pub const HAT_DPAD_UP: EvCode = BTN_DPAD_UP;
    pub const HAT_DPAD_DOWN: EvCode = BTN_DPAD_DOWN;
    pub const HAT_DPAD_LEFT: EvCode = BTN_DPAD_LEFT;
    pub const HAT_DPAD_RIGHT: EvCode = BTN_DPAD_RIGHT;

    /// **Order is the contract**: `Gamepad::read` fills its button array in this
    /// order, from `pad_buttons`, which a test holds to it.
    ///
    /// **The D-pad is four buttons, not two axes.** GameController's `dpad` is
    /// four `GCControllerButtonInput`s, and emitting them directly makes
    /// `gilrs`'s `axis_dpad_to_button` filter inert — it only synthesizes
    /// `Button::DPad*` when no D-pad *buttons* are mapped. One representation,
    /// no filter, no chance of both firing.
    ///
    /// **Shoulders are `BTN_LT`/`BTN_RT` and the analog triggers are
    /// `AXIS_LT2`/`AXIS_RT2`, never both.** `Mapping::default` maps `BTN_LT` and
    /// `AXIS_LT` to the *same* `Button::LeftTrigger`, and `Mapping::map_rev` —
    /// which backs `is_pressed(Button::LeftTrigger)` — resolves ties by
    /// `iter().find()`, i.e. hash order. Listing both would make that lookup
    /// nondeterministic. This split is also what `retro-trainer` expects:
    /// `RightTrigger` is its `D`, `RightTrigger2` its `C`.
    pub(super) static BUTTONS: [EvCode; 15] = [
        BTN_SOUTH,
        BTN_EAST,
        BTN_WEST,
        BTN_NORTH,
        BTN_LT,
        BTN_RT,
        BTN_SELECT,
        BTN_START,
        BTN_MODE,
        BTN_LTHUMB,
        BTN_RTHUMB,
        BTN_DPAD_UP,
        BTN_DPAD_DOWN,
        BTN_DPAD_LEFT,
        BTN_DPAD_RIGHT,
    ];

    /// Same rule as [`BUTTONS`]: this order is `Gamepad::read`'s axis order.
    pub(super) static AXES: [EvCode; 6] = [
        AXIS_LSTICKX,
        AXIS_LSTICKY,
        AXIS_RSTICKX,
        AXIS_RSTICKY,
        AXIS_LT2,
        AXIS_RT2,
    ];
}

#[cfg(test)]
mod tests {
    use super::{change_age, native_ev_codes, own_change_age, pad_buttons, receipt, STALE_RECEIPT};
    use std::time::{Duration, SystemTime};

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_press_is_stamped_when_its_button_changed_not_at_the_poll() {
        // The button changed 4 ms before the poll, and the pad reported again 1 ms before it.
        let poll = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let own = change_age(100.0, 0.004);
        let pad = change_age(100.003, 0.001);
        let at = receipt(poll, own, pad);
        assert_eq!(
            poll.duration_since(at).unwrap().as_micros(),
            4_000,
            "the press is stamped 4 ms before the poll, when its button changed"
        );
    }

    #[test]
    fn a_change_with_no_stamp_of_its_own_takes_the_pads_then_the_polls() {
        let poll = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        // Never changed since the pad connected: GameController's latency is then the uptime.
        let own = change_age(0.0, 168_797.0);
        assert_eq!(own, None);
        assert_eq!(
            receipt(poll, own, Some(2 * MS)),
            poll - 2 * MS,
            "the pad's last event"
        );
        assert_eq!(receipt(poll, None, None), poll, "nothing stamped: the poll");
    }

    #[test]
    fn a_button_whose_live_state_is_not_the_polls_has_no_stamp_of_its_own() {
        // Released at the poll, but the live input still reads it pressed: its stamp is the press's.
        assert_eq!(own_change_age(false, true, 100.0, 0.050), None);
        assert_eq!(own_change_age(true, true, 100.0, 0.004), Some(4 * MS));
    }

    #[test]
    fn the_button_table_is_in_the_codes_order() {
        let codes = pad_buttons().map(|b| b.code);
        assert_eq!(codes, native_ev_codes::BUTTONS);
    }

    #[test]
    fn a_latency_that_is_no_receipt_answers_none() {
        let stale = STALE_RECEIPT.as_secs_f64();
        assert_eq!(change_age(100.0, -0.001), None, "a stamp after now");
        assert_eq!(change_age(100.0, stale), None, "as old as STALE_RECEIPT");
        assert!(change_age(100.0, stale - 0.001).is_some());
        assert_eq!(change_age(100.0, 0.0), Some(Duration::ZERO));
    }
}
