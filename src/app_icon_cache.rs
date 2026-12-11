use crate::installed::{self, IconSource};
use eframe::egui::{self, Align2, Color32, ColorImage, FontId, Pos2, Rect, TextureHandle, Vec2};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};

const TEXTURE_LIMIT: usize = 256;

struct IconWorker {
    requests: SyncSender<(String, IconSource)>,
    results: Receiver<(String, Option<PreparedIcon>)>,
}

impl IconWorker {
    fn start(ctx: egui::Context) -> Option<Self> {
        let (requests, jobs) = mpsc::sync_channel::<(String, IconSource)>(32);
        let (results, completed) = mpsc::channel();
        std::thread::Builder::new()
            .name("app-icons".into())
            .spawn(move || {
                for (id, source) in jobs {
                    let icon = installed::load_icon(&source).and_then(PreparedIcon::new);
                    if results.send((id, icon)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            })
            .ok()?;
        Some(Self {
            requests,
            results: completed,
        })
    }
}

struct PreparedIcon {
    image: ColorImage,
    light_backing: bool,
}

impl PreparedIcon {
    fn new(image: ColorImage) -> Option<Self> {
        let [width, height] = image.size;
        let mut left = width;
        let mut top = height;
        let mut right = 0;
        let mut bottom = 0;
        for (index, _) in image
            .pixels
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel.a() != 0)
        {
            let (x, y) = (index % width, index / width);
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
        if right == 0 {
            return None;
        }

        let light_backing = needs_light_backing(&image);
        let artwork_edge = (right - left).max(bottom - top);
        let image = if artwork_edge * 3 <= width.max(height) * 2 {
            // Preserve a small border around the original pixels and avoid magnifying tiny marks excessively.
            let margin = artwork_edge
                .div_ceil(8)
                .max(16usize.saturating_sub(artwork_edge).div_ceil(2));
            let x = left.saturating_sub(margin);
            let y = top.saturating_sub(margin);
            image.region_by_pixels(
                [x, y],
                [
                    (right + margin).min(width) - x,
                    (bottom + margin).min(height) - y,
                ],
            )
        } else {
            image
        };
        Some(Self {
            image,
            light_backing,
        })
    }
}

enum CachedIcon {
    Pending,
    Missing,
    Ready {
        texture: TextureHandle,
        light_backing: bool,
    },
}

#[derive(Default)]
pub(crate) struct AppIconCache {
    worker: Option<IconWorker>,
    entries: HashMap<String, CachedIcon>,
    textures: VecDeque<String>,
}

impl AppIconCache {
    pub(crate) fn reset(&mut self) {
        // Dropping the result channel also discards work from the previous inventory.
        *self = Self::default();
    }

    fn receive(&mut self, ctx: &egui::Context) {
        let Some(worker) = &self.worker else { return };
        while let Ok((id, prepared)) = worker.results.try_recv() {
            let icon = match prepared {
                Some(PreparedIcon {
                    image,
                    light_backing,
                }) => {
                    let texture = ctx.load_texture(
                        format!("installed-icon-{id}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    if self.textures.len() == TEXTURE_LIMIT
                        && let Some(expired) = self.textures.pop_front()
                    {
                        self.entries.remove(&expired);
                    }
                    self.textures.push_back(id.clone());
                    CachedIcon::Ready {
                        texture,
                        light_backing,
                    }
                }
                None => CachedIcon::Missing,
            };
            self.entries.insert(id, icon);
        }
    }

    pub(crate) fn paint(
        &mut self,
        ui: &egui::Ui,
        id: &str,
        name: &str,
        source: Option<&IconSource>,
        rect: Rect,
    ) {
        self.receive(ui.ctx());
        if let Some(CachedIcon::Ready {
            texture,
            light_backing,
        }) = self.entries.get(id)
        {
            let mut slot = rect;
            if *light_backing {
                ui.painter()
                    .rect_filled(rect, 7.0, Color32::from_rgb(223, 229, 234));
                slot = slot.shrink(3.0);
            }
            let size = texture.size_vec2();
            let scale = (slot.width() / size.x).min(slot.height() / size.y);
            ui.painter().image(
                texture.id(),
                Rect::from_center_size(slot.center(), size * scale),
                Rect::from_min_size(Pos2::ZERO, Vec2::splat(1.0)),
                Color32::WHITE,
            );
            return;
        }
        if let Some(source) = source
            && !self.entries.contains_key(id)
        {
            if self.worker.is_none() {
                self.worker = IconWorker::start(ui.ctx().clone());
            }
            if let Some(worker) = &self.worker {
                match worker.requests.try_send((id.to_owned(), source.clone())) {
                    Ok(()) => {
                        self.entries.insert(id.to_owned(), CachedIcon::Pending);
                    }
                    Err(TrySendError::Full(_)) => {} // A completion will wake the UI to retry.
                    Err(TrySendError::Disconnected(_)) => {
                        self.entries.insert(id.to_owned(), CachedIcon::Missing);
                    }
                }
            }
        }
        paint_initial(ui, rect, name);
    }
}

// Some apps supply black line art on a transparent background. Give just these
// marks a light surface so the official artwork is visible on the dark list.
fn needs_light_backing(image: &ColorImage) -> bool {
    let mut transparent = 0;
    let mut ink = 0;
    let mut dark = 0;
    for pixel in &image.pixels {
        if pixel.a() < 32 {
            transparent += 1;
        } else if pixel.a() >= 128 {
            ink += 1;
            let [r, g, b, _] = pixel.to_srgba_unmultiplied();
            if r.max(g).max(b) < 96 {
                dark += 1;
            }
        }
    }
    transparent > image.pixels.len() / 8 && ink > 0 && dark * 4 > ink * 3
}

fn paint_initial(ui: &egui::Ui, rect: Rect, name: &str) {
    let palette = [
        (46, 75, 76),
        (60, 67, 94),
        (79, 63, 83),
        (76, 73, 52),
        (49, 72, 90),
        (68, 61, 93),
    ];
    let hue = name.bytes().fold(0usize, |value, byte| {
        value.wrapping_mul(31).wrapping_add(byte as usize)
    });
    let (r, g, b) = palette[hue % palette.len()];
    ui.painter()
        .rect_filled(rect, 8.0, Color32::from_rgb(r, g, b));
    let letter = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('?')
        .to_uppercase()
        .collect::<String>();
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter,
        FontId::proportional(rect.height() * 0.53),
        Color32::from_rgb(234, 239, 244),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_discards_old_worker_results_and_textures() {
        let (sender, results) = mpsc::channel();
        let mut cache = AppIconCache {
            worker: Some(IconWorker {
                requests: mpsc::sync_channel(1).0,
                results,
            }),
            ..Default::default()
        };
        sender
            .send((
                "ready".into(),
                PreparedIcon::new(ColorImage::filled([4, 4], Color32::BLUE)),
            ))
            .unwrap();
        sender.send(("missing".into(), None)).unwrap();
        cache.receive(&egui::Context::default());
        assert!(matches!(
            cache.entries.get("ready"),
            Some(CachedIcon::Ready { .. })
        ));
        assert!(matches!(
            cache.entries.get("missing"),
            Some(CachedIcon::Missing)
        ));
        cache.reset();
        assert!(cache.entries.is_empty() && cache.textures.is_empty());
        assert!(sender.send(("late".into(), None)).is_err());
    }

    #[test]
    fn large_transparent_borders_shrink_without_changing_the_artwork() {
        let mut padded = ColorImage::filled([48, 48], Color32::TRANSPARENT);
        for x in 14..34 {
            for y in 18..30 {
                padded[(x, y)] = Color32::BLACK;
            }
        }
        let edge = Color32::from_black_alpha(20);
        padded[(13, 18)] = edge;
        let icon = PreparedIcon::new(padded).unwrap();
        assert_eq!(icon.image.size, [27, 18]);
        assert_eq!(icon.image[(0, 0)], Color32::TRANSPARENT);
        assert_eq!(icon.image[(3, 3)], edge);
        assert_eq!(icon.image[(23, 14)], Color32::BLACK);
        assert!(icon.light_backing);
    }

    #[test]
    fn ordinary_framing_stays_intact_and_empty_icons_fall_back() {
        let mut framed = ColorImage::filled([48, 48], Color32::TRANSPARENT);
        for x in 6..42 {
            for y in 6..42 {
                framed[(x, y)] = Color32::BLUE;
            }
        }
        for image in [framed, ColorImage::filled([48, 32], Color32::BLACK)] {
            assert_eq!(PreparedIcon::new(image.clone()).unwrap().image, image);
        }
        assert!(PreparedIcon::new(ColorImage::filled([48, 48], Color32::TRANSPARENT)).is_none());
    }

    #[test]
    fn transparent_dark_marks_get_contrast_without_recoloring_opaque_artwork() {
        let mark = |ink| ColorImage::new([2, 1], vec![Color32::TRANSPARENT, ink]);
        assert!(needs_light_backing(&mark(Color32::BLACK)));
        assert!(!needs_light_backing(&mark(Color32::WHITE)));
        assert!(!needs_light_backing(&ColorImage::filled(
            [2, 2],
            Color32::BLACK
        )));
        assert!(!needs_light_backing(&ColorImage::filled(
            [2, 2],
            Color32::TRANSPARENT
        )));
    }
}
