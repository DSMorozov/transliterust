//! The menu bar icon: two key caps that overlap, with the two characters of one physical key.
//!
//! A template image: only the alpha channel counts, the system tints it for the menu bar.
//! It is drawn by a handler, so it is sharp at every scale.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2_app_kit::{
    NSBezierPath, NSColor, NSFont, NSFontAttributeName, NSFontWeightBold,
    NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSStringDrawing, NSWindingRule,
};
use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize, NSString};

use crate::core::key_caps::Caps;

/// Size of the image in points.
const WIDTH: f64 = 24.0;
const HEIGHT: f64 = 18.0;

const LINE: f64 = 1.4;
const RADIUS: f64 = 3.0;
const FONT_SIZE: f64 = 9.0;

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

fn cap(of: NSRect) -> Retained<NSBezierPath> {
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(of, RADIUS, RADIUS);
    path.setLineWidth(LINE);
    path
}

/// The letter with its middle at `x` and its baseline at `baseline`.
fn letter(ch: char, x: f64, baseline: f64) {
    // SAFETY: the weight and the attribute names are constants of AppKit.
    let (font, keys) = unsafe {
        (
            NSFont::systemFontOfSize_weight(FONT_SIZE, NSFontWeightBold),
            [NSFontAttributeName, NSForegroundColorAttributeName],
        )
    };
    let color = NSColor::blackColor();
    let values: [&AnyObject; 2] = [&font, &color];
    let attributes = NSDictionary::from_slices(&keys, &values);
    let text = NSString::from_str(ch.encode_utf8(&mut [0; 4]));
    // SAFETY: the dictionary holds a font and a colour under their own keys.
    unsafe {
        let width = text.sizeWithAttributes(Some(&attributes)).width;
        // The point is the lower left corner of the line; the descender is negative.
        let origin = NSPoint::new(x - width / 2.0, baseline + font.descender());
        text.drawAtPoint_withAttributes(origin, Some(&attributes));
    }
}

/// Draws in a space of `WIDTH` by `HEIGHT` points, origin at the lower left.
fn draw(caps: Caps) {
    let front = rect(1.0, 1.0, 13.5, 12.0);
    let back = rect(9.5, 5.0, 13.5, 12.0);
    NSColor::blackColor().set();

    // The front cap hides what is behind it: clip it out, with a narrow gap around it.
    NSGraphicsContext::saveGraphicsState_class();
    let outside = NSBezierPath::bezierPathWithRect(rect(0.0, 0.0, WIDTH, HEIGHT));
    let gap = LINE / 2.0 + 0.6;
    outside.appendBezierPath(&cap(rect(
        front.origin.x - gap,
        front.origin.y - gap,
        front.size.width + 2.0 * gap,
        front.size.height + 2.0 * gap,
    )));
    outside.setWindingRule(NSWindingRule::EvenOdd);
    outside.addClip();
    cap(back).stroke();
    letter(caps.back, 18.5, 8.0);
    NSGraphicsContext::restoreGraphicsState_class();

    cap(front).stroke();
    letter(caps.front, 7.75, 3.8);
}

pub fn key_caps(caps: Caps, description: &str) -> Retained<NSImage> {
    let handler = RcBlock::new(move |_: NSRect| {
        draw(caps);
        Bool::YES
    });
    let image =
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(WIDTH, HEIGHT), false, &handler);
    image.setTemplate(true);
    image.setAccessibilityDescription(Some(&NSString::from_str(description)));
    image
}

#[cfg(test)]
mod tests {
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSDeviceRGBColorSpace, NSImageRep,
    };

    use super::*;

    const SWAPPED: Caps = Caps {
        front: 'Я',
        back: 'Z',
    };

    fn canvas(width: isize, height: isize) -> Retained<NSBitmapImageRep> {
        // SAFETY: a null plane pointer lets the representation own its memory.
        unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                width,
                height,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                0,
                0,
            )
        }
        .unwrap()
    }

    fn drawing(on: &NSBitmapImageRep, draw: impl FnOnce()) {
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(on).unwrap();
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        draw();
        NSGraphicsContext::restoreGraphicsState_class();
    }

    /// The image at `scale` pixels per point, black on transparent.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "WIDTH and HEIGHT are small whole numbers"
    )]
    fn bitmap(caps: Caps, scale: isize) -> Retained<NSBitmapImageRep> {
        let bitmap = canvas(WIDTH as isize * scale, HEIGHT as isize * scale);
        bitmap.setSize(NSSize::new(WIDTH, HEIGHT));
        drawing(&bitmap, || {
            key_caps(caps, "icon").drawInRect(rect(0.0, 0.0, WIDTH, HEIGHT));
        });
        bitmap
    }

    fn alpha(bitmap: &NSBitmapImageRep, x: isize, y: isize) -> f64 {
        bitmap.colorAtX_y(x, y).unwrap().alphaComponent()
    }

    fn inked(bitmap: &NSBitmapImageRep) -> Vec<(isize, isize)> {
        (0..bitmap.pixelsWide())
            .flat_map(|x| (0..bitmap.pixelsHigh()).map(move |y| (x, y)))
            .filter(|&(x, y)| alpha(bitmap, x, y) > 0.5)
            .collect()
    }

    #[test]
    fn a_template_image_of_menu_bar_size_that_differs_with_the_front_letter() {
        const { assert!(WIDTH <= 24.0 && HEIGHT <= 18.0) };
        let mut seen = Vec::new();
        for caps in [Caps::default(), SWAPPED] {
            let image = key_caps(caps, "icon");
            assert!(image.isTemplate());
            assert_eq!(image.size(), NSSize::new(WIDTH, HEIGHT));
            let pixels = bitmap(caps, 2);
            let ink = inked(&pixels);
            assert!(ink.len() > 150 && ink.len() < 900, "{}", ink.len());
            assert_eq!(alpha(&pixels, 0, 0), 0.0);
            seen.push(ink);
        }
        assert_ne!(seen[0], seen[1]);
    }

    /// Writes a preview of both variants: enlarged, then at 2x and at 1x, on white.
    /// `ICON_PNG=<dir> cargo test --lib preview -- --ignored`
    #[test]
    #[ignore = "writes files"]
    fn preview() {
        let dir = std::env::var("ICON_PNG").expect("ICON_PNG is the target folder");
        for (name, caps) in [("en", Caps::default()), ("ru", SWAPPED)] {
            let (width, height) = (24 * 12 + 16 + 48 + 16 + 24, 18 * 12);
            let page = canvas(width, height);
            drawing(&page, || {
                NSColor::whiteColor().set();
                NSBezierPath::fillRect(rect(0.0, 0.0, width as f64, height as f64));
                let mut x = 0.0;
                for scale in [12, 2, 1] {
                    let (w, h) = (WIDTH * scale as f64, HEIGHT * scale as f64);
                    let part: Retained<NSImageRep> = Retained::into_super(bitmap(caps, scale));
                    let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(w, h));
                    image.addRepresentation(&part);
                    image.drawInRect(rect(x, height as f64 - h, w, h));
                    x += w + 16.0;
                }
            });
            // SAFETY: an empty property dictionary is valid for PNG.
            let data = unsafe {
                page.representationUsingType_properties(
                    NSBitmapImageFileType::PNG,
                    &NSDictionary::new(),
                )
            }
            .unwrap();
            std::fs::write(format!("{dir}/icon-{name}.png"), data.to_vec()).unwrap();
        }
    }
}
