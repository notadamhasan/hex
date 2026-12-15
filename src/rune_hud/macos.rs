//! The HUD on macOS: placed on the screen with the pointer, below the menu
//! bar, in it, or out of the notch (`hud_placement`), from `NSScreen`'s
//! metrics, and kept on every Space. The main thread's pump hands it the
//! listener's events.

use std::sync::atomic::{AtomicBool, Ordering};

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSEvent, NSScreen, NSStatusBar, NSWindow, NSWindowCollectionBehavior,
};
use objc2_foundation::{NSNumber, NSRect, NSString};
use rune::{DisplayTarget, NativeDisplayId, OverlayHandle, OverlayPlacement};

use super::{Hud, HudEvent, HudSender, LIVE_TEXT_GAP, WINDOW, set_live_text};
use crate::app_settings::IndicatorPosition;
use crate::rune_hud::hud_placement;
use crate::rune_ui::live_text::Spot;

/// `NSStatusWindowLevel`: over other apps' windows, under the menu bar.
const STATUS_LEVEL: isize = 25;

fn pointer_screen_at(
    mtm: MainThreadMarker,
    pointer: (f64, f64),
) -> Option<(hud_placement::Screen, f64, f64, Option<u32>)> {
    let screens = NSScreen::screens(mtm);
    let primary = screens.iter().next()?;
    // The half-open rule Rune resolves `UnderPointer` with (closed at a
    // screen's top, open at its bottom), so the capsule's panel and the
    // notch it hangs from pick the same display where two share an edge.
    // The fallback stays the main screen: Rune's "previous display" would
    // need state the HUD's placement doesn't keep.
    let screen = screens
        .iter()
        .find(|screen| {
            let frame = screen.frame();
            pointer.0 >= frame.origin.x
                && pointer.0 < frame.origin.x + frame.size.width
                && pointer.1 > frame.origin.y
                && pointer.1 <= frame.origin.y + frame.size.height
        })
        .or_else(|| NSScreen::mainScreen(mtm))?;
    Some((
        screen_metrics(&screen),
        primary.frame().origin.y + primary.frame().size.height,
        screen.backingScaleFactor(),
        screen_number(&screen),
    ))
}

/// The screen under the pointer (else the main one) as `hud_placement`
/// reads it, the primary screen's top, which Rune's global space hangs
/// from, the screen's backing scale, and its `NSScreenNumber`, which Rune's
/// `NativeDisplayId::MacOS` pins an overlay to.
pub(crate) fn pointer_screen(
    mtm: MainThreadMarker,
) -> Option<(hud_placement::Screen, f64, f64, Option<u32>)> {
    let pointer = NSEvent::mouseLocation();
    pointer_screen_at(mtm, (pointer.x, pointer.y))
}

fn screen_metrics(screen: &NSScreen) -> hud_placement::Screen {
    let rect = |r: NSRect| hud_placement::Rect {
        x: r.origin.x,
        y: r.origin.y,
        width: r.size.width,
        height: r.size.height,
    };
    hud_placement::Screen {
        frame: rect(screen.frame()),
        visible: rect(screen.visibleFrame()),
        safe_top: screen.safeAreaInsets().top,
        aux_left: screen.auxiliaryTopLeftArea().size.width,
        aux_right: screen.auxiliaryTopRightArea().size.width,
        bar: NSStatusBar::systemStatusBar().thickness(),
    }
}

/// Metrics for the display whose `NSScreenNumber` (`CGDirectDisplayID`) is `id`.
pub(crate) fn screen_by_id(mtm: MainThreadMarker, id: u32) -> Option<hud_placement::Screen> {
    NSScreen::screens(mtm)
        .iter()
        .find(|screen| screen_number(screen) == Some(id))
        .map(|screen| screen_metrics(&screen))
}

/// The screen's `NSScreenNumber` (`CGDirectDisplayID`), the id Rune's
/// `NativeDisplayId::MacOS` matches: winit reports a monitor's native id
/// the same way (`CGDisplayGetDisplayIDFromUUID`), so a measured notch can
/// pin the panel to the display it was read on.
pub(crate) fn screen_number(screen: &NSScreen) -> Option<u32> {
    let description = screen.deviceDescription();
    let key = NSString::from_str("NSScreenNumber");
    let number = description.objectForKey(&key)?;
    Some(number.downcast_ref::<NSNumber>()?.unsignedIntValue())
}

/// The HUD's window and widest plate, and how far its island
/// spreads past the notch.
fn content(island_spread: f32) -> hud_placement::Content {
    let (width, height) = WINDOW;
    hud_placement::Content {
        window: (f64::from(width), f64::from(height)),
        plate: (f64::from(width) - 24.0, f64::from(super::plate_height())),
        island_spread: f64::from(island_spread),
    }
}

/// The live text's spot just past `placed`'s plate, in Rune's global space.
fn live_text_beside(
    placed: &hud_placement::Placed,
    screen: &hud_placement::Screen,
    content: hud_placement::Content,
    primary_top: f64,
) -> Spot {
    let (bottom, margin) =
        hud_placement::beside_plate(placed, screen, content, f64::from(LIVE_TEXT_GAP));
    let y = if bottom {
        screen.frame.y + margin
    } else {
        screen.frame.y + screen.frame.height - margin
    };
    Spot::Global {
        x: (placed.top_left.0 + content.window.0 / 2.0 + f64::from(placed.layout.center[0])) as f32,
        y: (primary_top - y) as f32,
        below: !bottom,
    }
}

static ACTIVATION_POLICY_CHANGED: AtomicBool = AtomicBool::new(false);

/// Records that the activation policy changed, so the pump's next tick
/// re-asserts the HUD panel's collection behaviors.
pub(crate) fn activation_policy_changed() {
    ACTIVATION_POLICY_CHANGED.store(true, Ordering::Release);
}

/// The collection behaviors Rune gives the HUD's panel when it makes it
/// (`rune`'s `platform/macos.rs`): on every Space, ordered with it, out of the
/// window cycle, and over another application's full-screen Space too (#75).
fn intended_behavior() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::Stationary
        | NSWindowCollectionBehavior::IgnoresCycle
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        // macOS 13+; earlier versions ignore the bit.
        | NSWindowCollectionBehavior::CanJoinAllApplications
}

/// Clears the panel's behaviors and sets the intended ones again. A read-back
/// of a broken mask can equal the intended one, and AppKit then ignores the
/// write, so the clear makes it a change again.
fn apply_behavior(panel: &NSWindow) {
    panel.setCollectionBehavior(NSWindowCollectionBehavior::Default);
    panel.setCollectionBehavior(intended_behavior());
}

/// The pump's handle on the HUD (main thread).
pub(crate) struct DictationIndicatorUi {
    hud: HudSender,
}

impl DictationIndicatorUi {
    pub(crate) fn new(hud: HudSender) -> Self {
        Self { hud }
    }

    pub(crate) fn handle(&self, event: HudEvent) {
        self.hud.send(event);
    }

    /// Whether the HUD wants the display's frames: the pump ticks every
    /// frame only while it is both shown and animating.
    pub(crate) fn animating(&self) -> bool {
        super::wants_frame(
            self.hud.animating.load(Ordering::Acquire),
            self.hud.shown.load(Ordering::Acquire),
        )
    }

    pub(crate) fn follow_pointer(&self) {
        if !self.animating() {
            return;
        }
        self.hud.overlay.update_if(|hud, _| {
            hud.sync_placement();
            false
        });
    }

    fn panel(&self, mtm: MainThreadMarker) -> Option<(u32, Retained<NSWindow>)> {
        let number = self.hud.overlay.window_number()?;
        let panel = NSApplication::sharedApplication(mtm)
            .windows()
            .iter()
            .find(|window| window.windowNumber() == number as isize)?;
        Some((number, panel))
    }

    /// An activation-policy change can tie a shown panel to one Space while
    /// AppKit still reports every Space (#1725). A hidden HUD has no panel,
    /// and Rune gives the next show's new one its behaviors.
    pub(crate) fn reassert_after_activation_policy_change(&self) {
        if !ACTIVATION_POLICY_CHANGED.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some((number, panel)) = MainThreadMarker::new().and_then(|mtm| self.panel(mtm)) else {
            return;
        };
        // A HUD on its way out stays visible until Rune applies the hide.
        if !self.hud.shown.load(Ordering::Acquire) || !panel.isVisible() {
            return;
        }
        let was_on_active_space = panel.isOnActiveSpace();
        panel.orderOut(None);
        apply_behavior(&panel);
        panel.orderFrontRegardless();
        tracing::info!(
            window = number,
            was_on_active_space,
            "re-asserted the dictation HUD's collection behaviors after a Dock icon change"
        );
    }
}

impl Hud {
    pub(super) fn placed(&self) -> Option<hud_placement::Placed> {
        match self.presence {
            super::HudPresence::Shown { placed } => placed,
            super::HudPresence::Hidden => None,
        }
    }

    pub(super) fn set_placed(&mut self, next: hud_placement::Placed) {
        if let super::HudPresence::Shown { placed } = &mut self.presence {
            *placed = Some(next);
        }
    }

    /// With the HUD hidden, the live text starts where its plate would sit
    /// under the menu bar.
    pub(super) fn place_live_text_without_hud(&self) {
        let Some((screen, primary_top, _, _)) = MainThreadMarker::new().and_then(pointer_screen)
        else {
            return;
        };
        let content = content(0.0);
        let placed = hud_placement::place(
            Default::default(),
            &screen,
            content,
            false,
            hud_placement::BOTTOM_OFFSET,
        );
        let (top, _) = hud_placement::plate_span(&placed, content);
        set_live_text(Spot::Global {
            x: (screen.frame.x + screen.frame.width / 2.0) as f32,
            y: (primary_top - top) as f32,
            below: true,
        });
    }

    pub(super) fn place_on_pointer_screen(&mut self, overlay: &OverlayHandle<Hud>) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let location = NSEvent::mouseLocation();
        let pointer = (location.x, location.y);
        let Some((mut metrics, primary_top, _, display)) = pointer_screen_at(mtm, pointer) else {
            return;
        };
        let classic = crate::labs::classic_indicator();
        if self.was_classic != classic {
            self.was_classic = classic;
            self.clear_placement();
        }
        let tuning = self.model.tuning();
        if tuning.pretend_notch {
            metrics = metrics.pretending_notch();
        }
        let (width, height) = WINDOW;
        let content = content(tuning.island_spread);
        // Labs' notch indicator takes any shown position on a notched screen;
        // Classic indicator draws its own slim bar below the notch instead.
        let ears = hud_placement::notch_placement(
            !classic && crate::labs::notch_indicator(),
            self.position,
            &metrics,
            content,
        );
        // Labs › Indicator follows mouse takes any shown position, the notch
        // included; Hidden never reaches here. The pump places a shown HUD on
        // every frame, so it follows the pointer while it moves.
        let follow = crate::labs::indicator_follows_mouse()
            .then(|| hud_placement::near_pointer(&metrics, content, pointer));
        let bottom = self.position == IndicatorPosition::Bottom;
        let gap = crate::labs::hud_bottom_gap();
        // Beside the pointer it isn't on an edge; on one, the overlay dock
        // moves it past the meeting capsules and Annotate's surfaces there.
        let placed = match follow {
            Some(placed) => {
                super::dock::release();
                placed
            }
            None => super::dock::clear(
                ears.unwrap_or_else(|| {
                    hud_placement::place(tuning.placement, &metrics, content, bottom, gap)
                }),
                &metrics,
                content,
                display,
                || hud_placement::place(Default::default(), &metrics, content, bottom, gap),
            ),
        };
        set_live_text(live_text_beside(&placed, &metrics, content, primary_top));
        // `placed` carries the display's absolute coordinates, so moving the
        // pointer to another display changes it (a mirrored set is one
        // NSScreen); the pinned display is re-sent with the new rect.
        if self.placed() == Some(placed) {
            return;
        }
        if self.placed().map(|old| old.over_menu_bar) != Some(placed.over_menu_bar) {
            // Above the menu bar and its status items, below their menus.
            overlay.set_macos_level(STATUS_LEVEL + isize::from(placed.over_menu_bar));
        }
        self.set_placed(placed);
        self.layout = placed.layout;
        self.model.set_island(placed.layout.island);
        let (x, top) = placed.top_left;
        match display {
            // Pin the overlay to the screen the placement was measured on,
            // with a rect in that screen's own top-down points. In Rune's
            // AppKit path this resolves to the same frame as the global Primary
            // rect; the pin keeps the request's display explicit.
            Some(id) => {
                let (local_x, local_y) = hud_placement::local_rect(placed.top_left, metrics.frame);
                overlay.set_display(DisplayTarget::Native(NativeDisplayId::MacOS(id)));
                overlay.set_placement(Some(OverlayPlacement::Rect {
                    x: local_x as f32,
                    y: local_y as f32,
                    width,
                    height,
                }));
            }
            // No screen number: keep the old global rect against the primary,
            // the only space Rune documents for a Rect there.
            None => {
                overlay.set_display(DisplayTarget::Primary);
                overlay.set_placement(Some(OverlayPlacement::Rect {
                    x: x as f32,
                    y: (primary_top - top) as f32,
                    width,
                    height,
                }));
            }
        }
    }
}
