//! Turning glyphs as Core Animation layers inside GPUI's `CAMetalLayer`.
//!
//! A root `CALayer` added to the window's Metal layer holds, per glyph, a clip layer
//! (`masksToBounds`, the slot's content mask) and in it a glyph layer: the glyph colour as its
//! background and the SVG, rasterised at the screen's scale, as its mask. A
//! `transform.rotation.z` animation on each glyph layer turns it once every
//! [`TURN_SECONDS`](super::TURN_SECONDS), hinted at 8 frames a second; the render server runs
//! it.
//!
//! Every glyph shares one phase: the root layer's timeline. Stopping sets the root's `speed` to
//! 0 at the current phase; starting moves its `beginTime` so the phase carries on. Layer
//! properties change without implicit animations, and only what changed is touched.

use std::collections::HashMap;

use gpui_kit::{App, Bounds, Hsla, Pixels, SharedString, Window};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_core_foundation::{CFData, CFRetained, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSDictionary, NSNull, NSNumber, NSString};
use objc2_quartz_core::{
    CAAction, CABasicAnimation, CACurrentMediaTime, CAFrameRateRange, CALayer, CAMediaTiming as _,
    CAMetalLayer,
};

use super::{Layers, Phase, Slot, TURN_SECONDS, snap};

/// The root timeline's time at phase 0. Any positive value: the animations begin here.
const T0: f64 = 1.0;
const ANIMATION_KEY: &str = "conn.turning";
/// The turn's frame-rate hint (Nick, 2026-12-07: about 8 a second), and the range the system
/// may pick from.
const FRAME_RATE: f32 = 8.0;
const MIN_FRAME_RATE: f32 = 6.0;
const MAX_FRAME_RATE: f32 = 12.0;

/// Layer property changes that must not animate implicitly.
const STILL_KEYS: [&str; 12] = [
    "bounds",
    "position",
    "hidden",
    "contents",
    "contentsScale",
    "backgroundColor",
    "sublayers",
    "onOrderIn",
    "onOrderOut",
    "transform",
    "anchorPoint",
    "mask",
];

/// One glyph's layers.
struct Glyph {
    clip: Retained<CALayer>,
    glyph: Retained<CALayer>,
    mask: Retained<CALayer>,
    shown: Option<Slot>,
    mask_key: Option<MaskKey>,
    hidden: bool,
}

/// A rasterised glyph: its path, side and scale.
type MaskKey = (SharedString, u32, u32);

/// The Core Animation glyphs of one window; see the module docs.
pub(crate) struct CaLayers {
    host: Retained<CAMetalLayer>,
    root: Retained<CALayer>,
    glyphs: Vec<Glyph>,
    masks: HashMap<MaskKey, CFRetained<CGImage>>,
    no_actions: Retained<NSDictionary<NSString, AnyObject>>,
    phase: Phase,
    root_hidden: bool,
    root_frame: CGRect,
}

impl CaLayers {
    /// Adds the root layer to `window`'s Metal layer; `None` where the window has none.
    pub(crate) fn attach(window: &Window) -> Option<Self> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: `ns_view` is the window's live NSView, used on the main thread for this
        // synchronous call.
        let view: &AnyObject = unsafe { handle.ns_view.cast::<AnyObject>().as_ref() };
        // SAFETY: `-[NSView layer]` takes no arguments and returns a `CALayer` or nil.
        let layer: Option<Retained<AnyObject>> = unsafe { objc2::msg_send![view, layer] };
        let host = layer?.downcast::<CAMetalLayer>().ok()?;
        Some(Self::on_host(host))
    }

    /// Adds the root layer to `host`.
    fn on_host(host: Retained<CAMetalLayer>) -> Self {
        let keys: Vec<Retained<NSString>> =
            STILL_KEYS.iter().map(|k| NSString::from_str(k)).collect();
        let null = NSNull::null();
        let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
        let null_obj: &AnyObject = &null;
        let values: Vec<&AnyObject> = keys.iter().map(|_| null_obj).collect();
        let no_actions = NSDictionary::from_slices(&key_refs, &values);

        let root = CALayer::new();
        set_still(&root, &no_actions);
        // Put the root's origin at the top left, like GPUI's: the host's contents are flipped
        // when AppKit gives the view flipped geometry, and the root then needs no flip itself.
        root.setGeometryFlipped(!host.contentsAreFlipped());
        root.setZPosition(1000.0);
        host.addSublayer(&root);
        // The Metal frame and the layer changes of the same frame commit together.
        host.setPresentsWithTransaction(true);
        let layers = Self {
            host,
            root,
            glyphs: Vec::new(),
            masks: HashMap::new(),
            no_actions,
            phase: Phase::default(),
            root_hidden: false,
            root_frame: CGRect::default(),
        };
        layers.apply_phase();
        layers
    }

    /// The root layer's timing now: `(speed, timeOffset, the turn its local time shows)`.
    #[cfg(any(test, feature = "badge-bench"))]
    pub(crate) fn root_timing(&self) -> (f32, f64, f64) {
        let local = self.root.convertTime_fromLayer(CACurrentMediaTime(), None);
        let turns = ((local - T0) / f64::from(TURN_SECONDS)).rem_euclid(1.0);
        (self.root.speed(), self.root.timeOffset(), turns)
    }

    /// Maps the phase onto the root's timing: running, its local time reads
    /// `T0 + turns * TURN_SECONDS`; stopped, its speed is 0 at that time.
    fn apply_phase(&self) {
        let turn = f64::from(TURN_SECONDS);
        match self.phase.since {
            Some(since) => {
                let parent_since = self.host.convertTime_fromLayer(since, None);
                self.root.setSpeed(1.0);
                self.root.setTimeOffset(0.0);
                self.root
                    .setBeginTime(parent_since - (T0 + self.phase.turns * turn));
            }
            None => {
                self.root.setSpeed(0.0);
                self.root.setBeginTime(0.0);
                self.root.setTimeOffset(T0 + self.phase.turns * turn);
            }
        }
    }

    fn new_glyph(&self) -> Glyph {
        let clip = CALayer::new();
        let glyph = CALayer::new();
        let mask = CALayer::new();
        for layer in [&clip, &glyph, &mask] {
            set_still(layer, &self.no_actions);
        }
        clip.setMasksToBounds(true);
        // SAFETY: the mask is a fresh layer with no superlayer.
        unsafe { glyph.setMask(Some(&mask)) };
        let turn = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str(
            "transform.rotation.z",
        )));
        // SAFETY: `NSNumber`s are valid from and to values for a scalar key path.
        unsafe {
            turn.setFromValue(Some(&NSNumber::new_f64(0.0)));
            turn.setToValue(Some(&NSNumber::new_f64(std::f64::consts::TAU)));
        }
        turn.setDuration(f64::from(TURN_SECONDS));
        turn.setRepeatCount(f32::INFINITY);
        turn.setBeginTime(T0);
        turn.setRemovedOnCompletion(false);
        // A slow turn needs few frames: at 8 Hz the glyph turns 5.6° a frame, under half a
        // pixel at a 10 pt glyph's rim.
        turn.setPreferredFrameRateRange(CAFrameRateRange::new(
            MIN_FRAME_RATE,
            MAX_FRAME_RATE,
            FRAME_RATE,
        ));
        glyph.addAnimation_forKey(&turn, Some(&NSString::from_str(ANIMATION_KEY)));
        clip.addSublayer(&glyph);
        clip.setHidden(true);
        self.root.addSublayer(&clip);
        Glyph {
            clip,
            glyph,
            mask,
            shown: None,
            mask_key: None,
            hidden: true,
        }
    }

    /// The glyph's alpha, rasterised `side` points square at `scale`, made once per key.
    fn mask_image(
        &mut self,
        path: &SharedString,
        side: f32,
        scale: f32,
        cx: &App,
    ) -> Option<CFRetained<CGImage>> {
        let key = (path.clone(), side.to_bits(), scale.to_bits());
        if let Some(image) = self.masks.get(&key) {
            return Some(image.clone());
        }
        let bytes = cx.asset_source().load(path).ok().flatten()?;
        // Draw the drawing at the glyph's size, as GPUI's `paint_svg` does.
        let text = String::from_utf8_lossy(&bytes).replacen(
            "<svg ",
            &format!("<svg width=\"{side}\" height=\"{side}\" "),
            1,
        );
        let render = cx
            .svg_renderer()
            .render_single_frame(text.as_bytes(), scale)
            .ok()?;
        let size = render.size(0);
        let width = usize::try_from(size.width.0).ok()?;
        let height = usize::try_from(size.height.0).ok()?;
        let data = CFData::from_bytes(render.as_bytes(0)?);
        let provider = CGDataProvider::with_cf_data(Some(&data))?;
        // SAFETY: `kCGColorSpaceSRGB` is an immutable Core Graphics constant.
        let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
        // GPUI's renderer hands BGRA, premultiplied: 32-bit little-endian, alpha first.
        let info = CGBitmapInfo(
            CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0,
        );
        // SAFETY: the buffer holds `width * height` 4-byte pixels; `decode` may be null.
        let image = unsafe {
            CGImage::new(
                width,
                height,
                8,
                32,
                width * 4,
                Some(&space),
                info,
                Some(&provider),
                std::ptr::null(),
                true,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }?;
        self.masks.insert(key, image.clone());
        Some(image)
    }
}

impl Layers for CaLayers {
    fn sync(&mut self, slots: &[Slot], scale: f32, reveal: bool, cx: &App) {
        let host_bounds = self.host.bounds();
        if !rect_eq(host_bounds, self.root_frame) {
            self.root_frame = host_bounds;
            self.root.setFrame(host_bounds);
        }
        while self.glyphs.len() < slots.len() {
            let glyph = self.new_glyph();
            self.glyphs.push(glyph);
        }
        for (index, slot) in slots.iter().enumerate() {
            let side = f32::from(slot.bounds.size.width);
            let key = (slot.glyph.clone(), side.to_bits(), scale.to_bits());
            if self.glyphs[index].mask_key.as_ref() != Some(&key)
                && let Some(image) = self.mask_image(&slot.glyph, side, scale, cx)
            {
                let glyph = &mut self.glyphs[index];
                let contents: &AnyObject =
                    // SAFETY: a `CGImage` is a valid `contents` object for a layer, and the
                    // retained image outlives this call.
                    unsafe { &*CFRetained::as_ptr(&image).as_ptr().cast::<AnyObject>() };
                // SAFETY: as above.
                unsafe { glyph.mask.setContents(Some(contents)) };
                glyph.mask.setContentsScale(CGFloat::from(scale));
                glyph.mask_key = Some(key);
            }
            let glyph = &mut self.glyphs[index];
            if glyph.shown.as_ref() != Some(slot) {
                let clip = to_rect(slot.clip);
                let local = Bounds::new(slot.bounds.origin - slot.clip.origin, slot.bounds.size);
                let (x, y) = snap(
                    (
                        f64::from(f32::from(local.origin.x)),
                        f64::from(f32::from(local.origin.y)),
                    ),
                    (clip.origin.x, clip.origin.y),
                    f64::from(scale),
                );
                let frame = CGRect::new(CGPoint::new(x, y), to_rect(local).size);
                let before = glyph.shown.replace(slot.clone());
                if before.as_ref().is_none_or(|b| b.clip != slot.clip) {
                    glyph.clip.setFrame(clip);
                }
                if before
                    .as_ref()
                    .is_none_or(|b| b.bounds != slot.bounds || b.clip != slot.clip)
                {
                    glyph.glyph.setFrame(frame);
                    glyph.mask.setFrame(CGRect::new(CGPoint::ZERO, frame.size));
                }
                if before.as_ref().is_none_or(|b| b.color != slot.color) {
                    glyph.glyph.setBackgroundColor(Some(&srgb(slot.color)));
                }
            }
            if glyph.hidden && reveal {
                glyph.hidden = false;
                glyph.clip.setHidden(false);
            }
        }
        for glyph in self.glyphs.iter_mut().skip(slots.len()) {
            if !glyph.hidden {
                glyph.hidden = true;
                glyph.clip.setHidden(true);
                glyph.shown = None;
            }
        }
    }

    fn set_hidden(&mut self, hidden: bool) {
        if hidden != self.root_hidden {
            self.root_hidden = hidden;
            self.root.setHidden(hidden);
        }
    }

    fn set_running(&mut self, run: bool) {
        let phase = self.phase.run(run, CACurrentMediaTime());
        if phase != self.phase {
            self.phase = phase;
            self.apply_phase();
        }
    }

    fn turns(&self) -> f64 {
        self.phase.at(CACurrentMediaTime())
    }

    #[cfg(feature = "badge-bench")]
    fn root_timing(&self) -> Option<(f32, f64, f64)> {
        Some(CaLayers::root_timing(self))
    }
}

impl Drop for CaLayers {
    fn drop(&mut self) {
        self.root.removeFromSuperlayer();
    }
}

fn set_still(layer: &CALayer, no_actions: &NSDictionary<NSString, AnyObject>) {
    // SAFETY: `NSNull` conforms to `CAAction`; a dictionary of them turns those actions off.
    let actions: &NSDictionary<NSString, ProtocolObject<dyn CAAction>> =
        unsafe { &*(std::ptr::from_ref(no_actions).cast()) };
    layer.setActions(Some(actions));
}

fn to_rect(bounds: Bounds<Pixels>) -> CGRect {
    CGRect::new(
        CGPoint::new(
            f64::from(f32::from(bounds.origin.x)),
            f64::from(f32::from(bounds.origin.y)),
        ),
        CGSize::new(
            f64::from(f32::from(bounds.size.width)),
            f64::from(f32::from(bounds.size.height)),
        ),
    )
}

fn rect_eq(a: CGRect, b: CGRect) -> bool {
    a.origin.x == b.origin.x
        && a.origin.y == b.origin.y
        && a.size.width == b.size.width
        && a.size.height == b.size.height
}

fn srgb(color: Hsla) -> CFRetained<CGColor> {
    let rgba = color.to_rgb();
    CGColor::new_srgb(
        f64::from(rgba.r),
        f64::from(rgba.g),
        f64::from(rgba.b),
        f64::from(rgba.a),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The turn as the root layer's own clock shows it, against the phase the app keeps.
    fn shown(layers: &CaLayers) -> f64 {
        layers.root_timing().2
    }

    fn near(a: f64, b: f64) -> bool {
        let d = (a - b).rem_euclid(1.0);
        d.min(1.0 - d) < 0.005
    }

    /// Stopping pauses the root layer (`speed` 0) at the angle it had, it stays there however
    /// long the window is at the back, and starting again carries on from that angle.
    #[test]
    fn the_root_layer_pauses_at_its_angle_and_resumes_from_it() {
        let mut layers = CaLayers::on_host(CAMetalLayer::new());
        let (speed, _, _) = layers.root_timing();
        assert_eq!(
            speed, 0.0,
            "a new window's glyphs stand until it is in front"
        );

        layers.set_running(true);
        assert_eq!(layers.root_timing().0, 1.0, "in front: the root runs");
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            near(shown(&layers), layers.turns()),
            "the layer shows the app's phase while it runs"
        );
        assert!(layers.turns() > 0.04, "it turned: {}", layers.turns());

        layers.set_running(false);
        let paused = layers.turns();
        let (speed, offset, at) = layers.root_timing();
        assert_eq!(speed, 0.0, "at the back: the root is paused");
        assert!(
            (offset - (T0 + paused * f64::from(TURN_SECONDS))).abs() < 1e-6,
            "paused at its angle: timeOffset {offset}"
        );
        assert!(near(at, paused));
        std::thread::sleep(Duration::from_millis(400));
        assert!(near(shown(&layers), paused), "it stands while paused");
        assert!(near(layers.turns(), paused));

        layers.set_running(true);
        assert_eq!(layers.root_timing().0, 1.0);
        assert!(
            near(shown(&layers), paused),
            "it carries on from the same angle: {} vs {paused}",
            shown(&layers)
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(near(shown(&layers), layers.turns()));
        assert!(!near(layers.turns(), paused), "and turns on");
    }
}
