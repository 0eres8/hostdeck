//! What the built-in remote screen clients (RDP and VNC) have in common: the framebuffer
//! the UI reads, how a session ended, and the geometry of the widget that draws it.

use std::sync::Mutex;

use eframe::egui::{self, ColorImage, Pos2, Rect, TextureHandle, TextureOptions, Vec2};

/// The remote screen as RGBA pixels, with the area changed since the UI last looked.
#[derive(Default)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    /// Changed area as `[x, y, width, height]`.
    pub dirty: Option<[usize; 4]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct End {
    /// The session ended normally (logoff, disconnect) rather than failing.
    pub normal: bool,
    pub headline: String,
    pub detail: Option<String>,
    /// Fingerprint of a server certificate the user can choose to trust.
    pub untrusted_cert: Option<String>,
}

impl End {
    pub fn normal(headline: &str, detail: Option<&str>) -> Self {
        Self { normal: true, headline: headline.into(), detail: detail.map(Into::into), untrusted_cert: None }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self { normal: false, headline: "Connection failed".into(), detail: Some(detail.into()), untrusted_cert: None }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Connecting,
    Connected,
    Ended(End),
}

/// State a session thread shares with the UI.
#[derive(Default)]
pub struct Shared {
    pub phase: Phase,
    pub frame: Frame,
    pub log: Vec<String>,
    /// Text the remote screen copied, waiting to be put on the local clipboard.
    pub remote_clipboard: Option<String>,
}

impl Shared {
    pub fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > 300 {
            self.log.drain(..50);
        }
    }
}

pub fn log(shared: &Mutex<Shared>, line: impl Into<String>) {
    shared.lock().unwrap().log(line);
}

/// Copy the changed part of an RGBA image (or all of it) into the frame the UI reads.
/// `region` is `[left, top, right, bottom]`, inclusive on both ends.
pub fn publish(shared: &Mutex<Shared>, data: &[u8], w: usize, h: usize, region: Option<[usize; 4]>) {
    if w == 0 || h == 0 || data.len() < w * h * 4 {
        return;
    }
    let mut s = shared.lock().unwrap();
    let f = &mut s.frame;
    let full = [0, 0, w - 1, h - 1];
    let [x0, y0, x1, y1] = if f.width != w || f.height != h {
        f.width = w;
        f.height = h;
        f.pixels = vec![0; w * h * 4];
        f.dirty = None;
        full
    } else {
        match region {
            Some([l, t, r, b]) => [l, t, r.min(w - 1), b.min(h - 1)],
            None => full,
        }
    };
    if x0 > x1 || y0 > y1 {
        return;
    }
    for y in y0..=y1 {
        let (start, end) = ((y * w + x0) * 4, (y * w + x1 + 1) * 4);
        let row = &mut f.pixels[start..end];
        row.copy_from_slice(&data[start..end]);
        // Remote screens leave the fourth byte unused; the texture needs it opaque.
        row.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px[3] = 255);
    }
    f.dirty = Some(union(f.dirty, [x0, y0, x1 - x0 + 1, y1 - y0 + 1]));
}

pub fn union(a: Option<[usize; 4]>, b: [usize; 4]) -> [usize; 4] {
    let Some(a) = a else { return b };
    let (x0, y0) = (a[0].min(b[0]), a[1].min(b[1]));
    let (x1, y1) = ((a[0] + a[2]).max(b[0] + b[2]), (a[1] + a[3]).max(b[1] + b[3]));
    [x0, y0, x1 - x0, y1 - y0]
}

/// Upload the frame to the GPU, replacing only the changed area when the size is unchanged.
pub fn update_texture(texture: &mut Option<TextureHandle>, name: &str, frame: &mut Frame, ctx: &egui::Context) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    let options = TextureOptions::LINEAR;
    match texture {
        Some(t) if t.size() == [frame.width, frame.height] => {
            if let Some([x, y, w, h]) = frame.dirty.take() {
                let mut region = Vec::with_capacity(w * h * 4);
                for row in y..y + h {
                    let start = (row * frame.width + x) * 4;
                    region.extend_from_slice(&frame.pixels[start..start + w * 4]);
                }
                t.set_partial([x, y], ColorImage::from_rgba_unmultiplied([w, h], &region), options);
            }
        }
        _ => {
            let image = ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.pixels);
            *texture = Some(ctx.load_texture(name, image, options));
            frame.dirty = None;
        }
    }
}

/// The largest rect with the image's aspect ratio that fits in `outer`, centered and aligned
/// to physical pixels.
pub fn fit(outer: Rect, image: Vec2, ppp: f32) -> Rect {
    let s = (outer.width() / image.x).min(outer.height() / image.y);
    let size = image * s;
    let min = outer.center() - size / 2.0;
    let snap = |v: f32| (v * ppp).round() / ppp;
    Rect::from_min_size(Pos2::new(snap(min.x), snap(min.y)), size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_areas_grow_to_cover_both() {
        assert_eq!(union(None, [5, 5, 10, 10]), [5, 5, 10, 10]);
        assert_eq!(union(Some([0, 0, 4, 4]), [10, 2, 5, 5]), [0, 0, 15, 7]);
    }

    #[test]
    fn publish_copies_only_the_region_and_makes_it_opaque() {
        let shared = Mutex::new(Shared::default());
        let mut data = vec![0u8; 4 * 4 * 4];
        let px = |x: usize, y: usize| (y * 4 + x) * 4;
        data[px(1, 1)] = 9;
        publish(&shared, &data, 4, 4, Some([1, 1, 1, 1]));
        {
            let s = shared.lock().unwrap();
            // The first publish always uploads the whole frame.
            assert_eq!(s.frame.dirty, Some([0, 0, 4, 4]));
            assert_eq!(s.frame.pixels[px(1, 1)], 9);
            assert!(s.frame.pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        }
        shared.lock().unwrap().frame.dirty = None;
        data[px(2, 2)] = 7;
        publish(&shared, &data, 4, 4, Some([2, 2, 2, 2]));
        let s = shared.lock().unwrap();
        assert_eq!(s.frame.dirty, Some([2, 2, 1, 1]));
        assert_eq!(s.frame.pixels[px(2, 2)], 7);
    }

    #[test]
    fn publish_ignores_a_short_buffer_and_an_empty_screen() {
        let shared = Mutex::new(Shared::default());
        publish(&shared, &[0; 4], 4, 4, None);
        publish(&shared, &[], 0, 0, None);
        assert_eq!(shared.lock().unwrap().frame.width, 0);
    }

    #[test]
    fn image_fits_and_keeps_its_shape() {
        let outer = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 500.0));
        let r = fit(outer, Vec2::new(800.0, 600.0), 1.0);
        assert!((r.height() - 500.0).abs() < 0.01);
        assert!((r.width() / r.height() - 800.0 / 600.0).abs() < 0.01);
        assert!((r.center().x - 500.0).abs() < 1.0);
        // Same size as the view: drawn 1:1.
        assert_eq!(fit(outer, Vec2::new(1000.0, 500.0), 1.0), outer);
    }
}
