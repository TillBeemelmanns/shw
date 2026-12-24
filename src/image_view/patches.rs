//! Keep non-overlapping sharp crops in the terminal. At 1:1 direct
//! placements can address individual pixels. Scaled and virtual placements
//! use whole cells so a shared edge always lands on the same screen column.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RectI {
    x: i64,
    y: i64,
    right: i64,
    bottom: i64,
}

impl RectI {
    fn width(self) -> i64 {
        self.right - self.x
    }
    fn height(self) -> i64 {
        self.bottom - self.y
    }
    fn area(self) -> i64 {
        self.width() * self.height()
    }

    fn intersect(self, b: Self) -> Option<Self> {
        let r = Self {
            x: self.x.max(b.x),
            y: self.y.max(b.y),
            right: self.right.min(b.right),
            bottom: self.bottom.min(b.bottom),
        };
        (r.width() > 0 && r.height() > 0).then_some(r)
    }

    fn subtract(self, b: Self, out: &mut Vec<Self>) {
        let Some(i) = self.intersect(b) else {
            out.push(self);
            return;
        };
        for r in [
            Self {
                bottom: i.y,
                ..self
            },
            Self {
                y: i.bottom,
                ..self
            },
            Self {
                x: self.x,
                right: i.x,
                ..i
            },
            Self {
                x: i.right,
                right: self.right,
                ..i
            },
        ] {
            if r.width() > 0 && r.height() > 0 {
                out.push(r);
            }
        }
    }
}

struct Patch {
    id: u32,
    rect: RectI,
    visible: bool,
}

#[derive(Default)]
pub(super) struct Cache {
    zoom: f64,
    origin: Pair,
    patches: Vec<Patch>,
}

impl Cache {
    pub(super) fn clear(&mut self, ctx: &Ctx, out: &mut Vec<u8>) {
        for p in self.patches.drain(..) {
            ctx.kitty.delete(out, p.id);
        }
    }

    pub(super) fn hide(&mut self, ctx: &Ctx, out: &mut Vec<u8>) {
        for p in &mut self.patches {
            if p.visible && !ctx.kitty.placeholders {
                ctx.kitty.cmd(out, &format!("a=d,d=i,i={},q=2", p.id));
            }
            p.visible = false;
        }
    }

    pub(super) fn nudge(&self, ctx: &Ctx, out: &mut Vec<u8>) {
        for p in self.patches.iter().filter(|p| p.visible) {
            ctx.kitty.cmd(
                out,
                &format!(
                    "a=p,U=1,i={},p=1,c={},r={},q=2",
                    p.id,
                    p.rect.width(),
                    p.rect.height()
                ),
            );
        }
    }

    fn missing(&self, view: RectI) -> Vec<RectI> {
        let mut gaps = vec![view];
        for p in &self.patches {
            let mut next = Vec::new();
            for gap in gaps {
                gap.subtract(p.rect, &mut next);
            }
            gaps = next;
        }
        gaps
    }
}

struct PatchView {
    view: RectI,
    unit: Pair,
    pixels: bool,
    aligned: bool,
}

impl Viewer<'_> {
    // A unit is either one display pixel or one terminal cell. All
    // rectangles in the cache use the same origin and unit size.
    fn patch_view(&self, ws: WinSize, crop: Rect) -> Option<PatchView> {
        let k = &self.ctx.kitty;
        let z = self.zoom;
        let (cw, ch) = ws.cell();
        let (aw, ah) = self.area(ws);
        if !k.network
            || z >= 4.0
            || cw < z
            || ch < z
            || self.pic.svg.is_some()
            || self.pic.is_animated()
            || (crop.2 * z - aw).abs() > 1e-5
            || (crop.3 * z - ah).abs() > 1e-5
            || cw.fract() != 0.0
            || ch.fract() != 0.0
            || (k.placeholders
                && (ws.cols as usize > DIACRITICS.len() || ws.rows as usize > DIACRITICS.len()))
        {
            return None;
        }
        let pixels = !k.placeholders && z <= 1.0;
        let (ux, uy) = if pixels {
            (1.0 / z, 1.0 / z)
        } else {
            (cw / z, ch / z)
        };
        let (w, h) = if pixels {
            (aw as i64, ah as i64)
        } else {
            (ws.cols as i64, (ah / ch).round() as i64)
        };
        let dx = (crop.0 - self.cache.origin.0) / ux;
        let dy = (crop.1 - self.cache.origin.1) / uy;
        let aligned = self.cache.zoom == z
            && (dx - dx.round()).abs() < 1e-5
            && (dy - dy.round()).abs() < 1e-5;
        let (x, y) = if aligned {
            (dx.round() as i64, dy.round() as i64)
        } else {
            (0, 0)
        };
        let view = RectI {
            x,
            y,
            right: x + w,
            bottom: y + h,
        };
        Some(PatchView {
            view,
            unit: (ux, uy),
            pixels,
            aligned,
        })
    }

    pub(super) fn cached_view(&mut self, ws: WinSize) -> bool {
        if self.cache.patches.is_empty() || self.cache.zoom != self.zoom {
            return false;
        }
        let (crop, _, _) = self.view(ws);
        self.patch_view(ws, crop)
            .is_some_and(|v| v.aligned && self.cache.missing(v.view).is_empty())
    }

    /// Called only after a proxy has taken over the screen. Upload missing
    /// strips separately so input can cancel a transfer without disturbing
    /// that proxy or the completed parts of the cache.
    pub(super) fn refine_patches(&mut self, ws: WinSize, crop: Rect) -> Option<(bool, Vec<Event>)> {
        let PatchView {
            view,
            unit: (ux, uy),
            pixels,
            aligned,
        } = self.patch_view(ws, crop)?;
        let (x, y) = (view.x, view.y);
        let (cw, ch) = ws.cell();
        let k = &self.ctx.kitty;
        let z = self.zoom;
        let cache = &mut self.cache;
        let mut out = Vec::new();
        if !aligned {
            cache.clear(self.ctx, &mut out);
            cache.zoom = z;
            cache.origin = (crop.0, crop.1);
        }
        let mut missing = cache.missing(view);
        // Bound both terminal pixel storage and placement/placeholder overhead.
        // Evict off-screen patches first. Rebuild if the view is fragmented.
        let mut area = cache.patches.iter().map(|p| p.rect.area()).sum::<i64>()
            + missing.iter().map(|r| r.area()).sum::<i64>();
        let mut count = cache.patches.len() + missing.len();
        cache.patches.retain(|p| {
            if (area > 3 * view.area() || count > 24) && p.rect.intersect(view).is_none() {
                area -= p.rect.area();
                count -= 1;
                k.delete(&mut out, p.id);
                false
            } else {
                true
            }
        });
        if count > 24 || area > 3 * view.area() {
            cache.clear(self.ctx, &mut out);
            missing = vec![view];
        }
        // Below 1:1 patches are rendered at display resolution. Otherwise
        // transmit source pixels and let the terminal enlarge them.
        let boundary = |origin: f64, unit: f64, index: i64| {
            if z < 1.0 {
                // Round the origin once so a half-pixel translation cannot
                // change the width of adjacent strips through float error.
                ((origin * z).round() + (unit * z).round() * index as f64) as u32
            } else {
                (origin + unit * index as f64).round() as u32
            }
        };
        let px = |x| boundary(cache.origin.0, ux, x);
        let py = |y| boundary(cache.origin.1, uy, y);
        let mut events = Vec::new();
        for r in missing {
            let id = next_id();
            let (sx, sy) = (px(r.x), py(r.y));
            let (sw, sh) = (px(r.right) - sx, py(r.bottom) - sy);
            let source = if z < 1.0 {
                (
                    cache.origin.0 + r.x as f64 * ux,
                    cache.origin.1 + r.y as f64 * uy,
                    r.width() as f64 * ux,
                    r.height() as f64 * uy,
                )
            } else {
                (sx as f64, sy as f64, sw as f64, sh as f64)
            };
            let mut img = resize_region(
                &self.pic.frames[0].raster,
                source,
                sw,
                sh,
                if z < 1.0 {
                    Filter::Lanczos
                } else {
                    Filter::Nearest
                },
            );
            if let Some(bg) = self.bg.color() {
                if img.ch == 4 {
                    img = img.flatten(bg);
                }
            }
            if compact_preview(self.ctx, &self.pic, z) {
                crate::raster::round_colours(&mut img, 4);
            }
            k.transmit(&mut out, &img, &format!("a=t,i={id}"));
            let (cut, read) = write_interruptible(&out, self.link.as_mut());
            events.extend(read);
            out.clear();
            if cut {
                k.delete(&mut out, id);
                self.ctx.write(&out);
                return Some((true, events));
            }
            cache.patches.push(Patch {
                id,
                rect: r,
                visible: false,
            });
            if events.iter().any(is_input) {
                return Some((true, events));
            }
        }
        out.extend_from_slice(b"\x1b[?2026h");
        for p in &mut cache.patches {
            let Some(i) = p.rect.intersect(view) else {
                continue;
            };
            let id = p.id;
            let (col, row) = (i.x - x, i.y - y);
            let (left, top) = (i.x - p.rect.x, i.y - p.rect.y);
            if k.placeholders {
                k.cmd(
                    &mut out,
                    &format!(
                        "a=p,U=1,i={id},p=1,c={},r={},q=2",
                        p.rect.width(),
                        p.rect.height()
                    ),
                );
                for line in 0..i.height() {
                    out.extend_from_slice(
                        format!(
                            "\x1b[{};{}H{}",
                            row + line + 1,
                            col + 1,
                            placeholder_row_at(
                                id,
                                (top + line) as u32,
                                left as u32,
                                i.width() as u32
                            )
                        )
                        .as_bytes(),
                    );
                }
            } else {
                let (col, row, size) = if pixels {
                    (
                        col / cw as i64,
                        row / ch as i64,
                        format!("X={},Y={}", col % cw as i64, row % ch as i64),
                    )
                } else {
                    (col, row, format!("c={},r={}", i.width(), i.height()))
                };
                out.extend_from_slice(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
                k.cmd(
                    &mut out,
                    &format!(
                        "a=p,i={id},p=1,x={},y={},w={},h={},{size},C=1,{Z_BELOW_BG},q=2",
                        px(i.x) - px(p.rect.x),
                        py(i.y) - py(p.rect.y),
                        px(i.right) - px(i.x),
                        py(i.bottom) - py(i.y)
                    ),
                );
            }
            p.visible = true;
        }
        self.hide_proxy(&mut out);
        self.cells = None;
        out.extend_from_slice(b"\x1b[?2026l");
        self.ctx.write(&out);
        Some((false, events))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pan_only_uploads_newly_visible_pixels() {
        let mut cache = Cache::default();
        for (x, y, expected) in [
            (0, 0, 10000),
            (15, 0, 1500),
            (15, 15, 1500),
            (0, 15, 225),
            (0, 0, 0),
            (-5, -5, 975),
        ] {
            let view = RectI {
                x,
                y,
                right: x + 100,
                bottom: y + 100,
            };
            let missing = cache.missing(view);
            assert_eq!(missing.iter().map(|r| r.area()).sum::<i64>(), expected);
            for rect in missing {
                assert_eq!(rect.intersect(view), Some(rect));
                assert!(cache
                    .patches
                    .iter()
                    .all(|p| p.rect.intersect(rect).is_none()));
                cache.patches.push(Patch {
                    id: 1,
                    rect,
                    visible: false,
                });
            }
            assert!(cache.missing(view).is_empty());
        }
    }

    #[test]
    fn subtract_covers_every_unshared_pixel_once() {
        let view = RectI {
            x: 0,
            y: 0,
            right: 5,
            bottom: 5,
        };
        for x in -3..7 {
            for y in -3..7 {
                let b = RectI {
                    x,
                    y,
                    right: x + 3,
                    bottom: y + 3,
                };
                let mut pieces = Vec::new();
                view.subtract(b, &mut pieces);
                for i in 0..5 {
                    for j in 0..5 {
                        let pixel = RectI {
                            x: i,
                            y: j,
                            right: i + 1,
                            bottom: j + 1,
                        };
                        let count = pieces
                            .iter()
                            .filter(|r| r.intersect(pixel).is_some())
                            .count();
                        assert_eq!(count, usize::from(b.intersect(pixel).is_none()));
                    }
                }
            }
        }
    }
}
