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

/// The letter on the front key cap and the one on the back cap.
const FRONT_LETTER: &str = "Z";
const BACK_LETTER: &str = "Я";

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
fn letter(text: &str, x: f64, baseline: f64) {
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
    let text = NSString::from_str(text);
    // SAFETY: the dictionary holds a font and a colour under their own keys.
    unsafe {
        let width = text.sizeWithAttributes(Some(&attributes)).width;
        // The point is the lower left corner of the line; the descender is negative.
        let origin = NSPoint::new(x - width / 2.0, baseline + font.descender());
        text.drawAtPoint_withAttributes(origin, Some(&attributes));
    }
}

/// Draws in a space of `WIDTH` by `HEIGHT` points, origin at the lower left.
fn draw() {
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
    letter(BACK_LETTER, 18.5, 8.0);
    NSGraphicsContext::restoreGraphicsState_class();

    cap(front).stroke();
    letter(FRONT_LETTER, 7.75, 3.8);
}

pub fn key_caps(description: &str) -> Retained<NSImage> {
    let handler = RcBlock::new(|_: NSRect| {
        draw();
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
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSDeviceRGBColorSpace};

    use super::*;

    /// The image at `scale` pixels per point, black on transparent.
    fn bitmap(scale: isize) -> Retained<NSBitmapImageRep> {
        // SAFETY: a null plane pointer lets the representation own its memory.
        let bitmap = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                WIDTH as isize * scale,
                HEIGHT as isize * scale,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                0,
                0,
            )
        }
        .unwrap();
        bitmap.setSize(NSSize::new(WIDTH, HEIGHT));
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap).unwrap();
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        key_caps("icon").drawInRect(rect(0.0, 0.0, WIDTH, HEIGHT));
        NSGraphicsContext::restoreGraphicsState_class();
        bitmap
    }

    fn alpha(bitmap: &NSBitmapImageRep, x: isize, y: isize) -> f64 {
        bitmap.colorAtX_y(x, y).unwrap().alphaComponent()
    }

    #[test]
    fn a_template_image_of_menu_bar_size() {
        let image = key_caps("icon");
        assert!(image.isTemplate());
        assert_eq!(image.size(), NSSize::new(WIDTH, HEIGHT));
        const { assert!(WIDTH <= 24.0 && HEIGHT <= 18.0) };
        let pixels = bitmap(2);
        let inked = (0..pixels.pixelsWide())
            .flat_map(|x| (0..pixels.pixelsHigh()).map(move |y| (x, y)))
            .filter(|&(x, y)| alpha(&pixels, x, y) > 0.5)
            .count();
        assert!(inked > 150 && inked < 900, "{inked}");
        assert_eq!(alpha(&pixels, 0, 0), 0.0);
    }

    /// Writes a preview: enlarged, then at 2x and 1x.
    /// `ICON_PNG=<dir> cargo test --lib preview -- --ignored`
    #[test]
    #[ignore = "writes files"]
    fn preview() {
        let dir = std::env::var("ICON_PNG").expect("ICON_PNG is the target folder");
        for scale in [1, 2, 12] {
            // SAFETY: an empty property dictionary is valid for PNG.
            let data = unsafe {
                bitmap(scale).representationUsingType_properties(
                    NSBitmapImageFileType::PNG,
                    &NSDictionary::new(),
                )
            }
            .unwrap();
            std::fs::write(format!("{dir}/icon-{scale}x.png"), data.to_vec()).unwrap();
        }
    }
}
