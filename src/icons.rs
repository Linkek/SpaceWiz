//! Original 24-point line icons shared by navigation and storage content.

use eframe::egui::{self, Color32, Painter, Rect, Response, Sense, Shape, Stroke, Vec2};

use crate::scanner::NodeKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Icon {
    Brand,
    Folder,
    File,
    Image,
    Video,
    Audio,
    Archive,
    Code,
    Application,
    Document,
    Link,
    Search,
    Back,
    Forward,
    Up,
    Refresh,
    Stop,
    Open,
    Copy,
    Drive,
    Network,
    Map,
    List,
    Close,
    ChevronRight,
    Settings,
    Check,
    Warning,
    Trash,
    Cleaner,
}

pub fn for_entry(name: &str, kind: NodeKind) -> Icon {
    match kind {
        NodeKind::Directory => Icon::Folder,
        NodeKind::Symlink => Icon::Link,
        NodeKind::MountPoint => Icon::Drive,
        NodeKind::Unreadable => Icon::Warning,
        NodeKind::Other => Icon::File,
        _ => match std::path::Path::new(name)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "raw" | "tif" | "tiff"
            | "bmp" | "svg" | "avif" => Icon::Image,
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" | "wmv" | "mpeg" | "mpg" => Icon::Video,
            "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "aiff" | "opus" => Icon::Audio,
            "zip" | "7z" | "rar" | "gz" | "tar" | "iso" | "bz2" | "xz" | "zst" | "dmg" => {
                Icon::Archive
            }
            "rs" | "js" | "jsx" | "ts" | "tsx" | "py" | "go" | "cpp" | "c" | "h" | "hpp" | "cs"
            | "java" | "swift" | "kt" | "rb" | "php" | "html" | "css" | "json" | "toml"
            | "yaml" | "yml" | "xml" | "sh" | "ps1" => Icon::Code,
            "exe" | "dll" | "msi" | "msix" | "appx" | "so" | "dylib" | "deb" | "rpm"
            | "appimage" => Icon::Application,
            "pdf" | "doc" | "docx" | "txt" | "md" | "xlsx" | "xls" | "csv" | "ppt" | "pptx"
            | "odt" | "rtf" | "epub" => Icon::Document,
            _ => Icon::File,
        },
    }
}

pub fn content_label(name: &str, kind: NodeKind) -> &'static str {
    if kind == NodeKind::Other {
        return "Special";
    }
    match for_entry(name, kind) {
        Icon::Folder => "Folder",
        Icon::Image => "Image",
        Icon::Video => "Video",
        Icon::Audio => "Audio",
        Icon::Archive => "Archive",
        Icon::Code => "Source & data",
        Icon::Application => "Application",
        Icon::Document => "Document",
        Icon::Link => "Link",
        Icon::Drive => "Volume",
        Icon::Network => "Network drive",
        Icon::Warning => "Unreadable",
        _ => "File",
    }
}

pub fn ui(ui: &mut egui::Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    draw(ui.painter(), rect, icon, color);
    response
}

pub fn button(ui: &mut egui::Ui, icon: Icon, tooltip: &str) -> Response {
    let response = ui.add(egui::Button::new("").min_size(Vec2::splat(32.0)));
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tooltip)
    });
    let color = ui.style().interact(&response).fg_stroke.color;
    draw(
        ui.painter(),
        Rect::from_center_size(response.rect.center(), Vec2::splat(18.0)),
        icon,
        color,
    );
    response.on_hover_text(tooltip)
}

pub fn draw(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let size = rect.width().min(rect.height());
    let origin = rect.center() - Vec2::splat(size * 0.5);
    let point = |x: f32, y: f32| origin + Vec2::new(x, y) * (size / 24.0);
    let stroke = Stroke::new((size / 14.5).clamp(1.0, 2.2), color);
    let line = |points: &[(f32, f32)]| {
        painter.add(Shape::line(
            points.iter().map(|&(x, y)| point(x, y)).collect(),
            stroke,
        ));
    };
    let box_at = |x: f32, y: f32, w: f32, h: f32, r: f32| {
        painter.rect_stroke(
            Rect::from_min_max(point(x, y), point(x + w, y + h)),
            r * size / 24.0,
            stroke,
            egui::StrokeKind::Middle,
        );
    };
    let circle = |x: f32, y: f32, r: f32| {
        painter.circle_stroke(point(x, y), r * size / 24.0, stroke);
    };
    match icon {
        Icon::Brand => {
            for (x, y, w, h, opacity) in [
                (3.0, 3.0, 8.53, 18.0, 1.0),
                (13.42, 3.0, 7.58, 9.95, 0.82),
                (13.42, 14.84, 7.58, 6.16, 0.58),
            ] {
                painter.rect_filled(
                    Rect::from_min_max(point(x, y), point(x + w, y + h)),
                    size / 16.0,
                    color.gamma_multiply(opacity),
                );
            }
        }
        Icon::Folder => {
            line(&[
                (3.0, 7.0),
                (3.0, 5.0),
                (9.0, 5.0),
                (11.0, 7.5),
                (21.0, 7.5),
                (21.0, 19.0),
                (3.0, 19.0),
                (3.0, 7.0),
                (10.0, 7.0),
            ]);
        }
        Icon::File | Icon::Document => {
            line(&[
                (14.0, 3.0),
                (5.0, 3.0),
                (5.0, 21.0),
                (19.0, 21.0),
                (19.0, 8.0),
                (14.0, 3.0),
                (14.0, 8.0),
                (19.0, 8.0),
            ]);
            if icon == Icon::Document {
                line(&[(8.0, 12.0), (16.0, 12.0)]);
                line(&[(8.0, 16.0), (14.0, 16.0)]);
            }
        }
        Icon::Image => {
            box_at(3.0, 4.0, 18.0, 16.0, 2.0);
            circle(8.0, 9.0, 1.6);
            line(&[
                (4.0, 18.0),
                (11.0, 12.0),
                (15.0, 15.0),
                (18.0, 12.0),
                (21.0, 15.0),
            ]);
        }
        Icon::Video => {
            box_at(3.0, 5.0, 18.0, 14.0, 2.0);
            line(&[(10.0, 9.0), (15.0, 12.0), (10.0, 15.0), (10.0, 9.0)]);
        }
        Icon::Audio => {
            line(&[(10.0, 17.0), (10.0, 5.0), (20.0, 3.0), (20.0, 15.0)]);
            line(&[(10.0, 9.0), (20.0, 7.0)]);
            painter.circle_filled(point(7.0, 17.0), 2.7 * size / 24.0, color);
            painter.circle_filled(point(17.0, 15.0), 2.7 * size / 24.0, color);
        }
        Icon::Archive => {
            box_at(4.0, 7.0, 16.0, 14.0, 1.0);
            box_at(3.0, 3.0, 18.0, 4.0, 1.0);
            line(&[(10.0, 11.0), (14.0, 11.0)]);
        }
        Icon::Application => {
            box_at(3.0, 3.0, 18.0, 18.0, 2.0);
            line(&[(3.0, 8.0), (21.0, 8.0)]);
            line(&[(7.0, 5.5), (7.5, 5.5)]);
            line(&[(8.0, 12.0), (11.0, 15.0), (8.0, 18.0)]);
            line(&[(14.0, 18.0), (17.0, 18.0)]);
        }
        Icon::Code => {
            line(&[(8.0, 6.0), (2.0, 12.0), (8.0, 18.0)]);
            line(&[(16.0, 6.0), (22.0, 12.0), (16.0, 18.0)]);
            line(&[(14.0, 4.0), (10.0, 20.0)]);
        }
        Icon::Link => {
            line(&[(9.0, 15.0), (15.0, 9.0)]);
            line(&[
                (6.0, 13.0),
                (4.5, 14.5),
                (4.0, 17.0),
                (7.0, 20.0),
                (9.5, 19.5),
                (13.0, 16.0),
            ]);
            line(&[
                (11.0, 8.0),
                (14.5, 4.5),
                (17.0, 4.0),
                (20.0, 7.0),
                (19.5, 9.5),
                (18.0, 11.0),
            ]);
        }
        Icon::Search => {
            circle(10.0, 10.0, 6.5);
            line(&[(15.0, 15.0), (21.0, 21.0)]);
        }
        Icon::Back => {
            line(&[(14.0, 5.0), (7.0, 12.0), (14.0, 19.0)]);
        }
        Icon::Forward | Icon::ChevronRight => {
            line(&[(9.0, 5.0), (16.0, 12.0), (9.0, 19.0)]);
        }
        Icon::Up => {
            line(&[(5.0, 11.0), (12.0, 4.0), (19.0, 11.0)]);
            line(&[(12.0, 4.0), (12.0, 21.0)]);
        }
        Icon::Refresh => {
            line(&[
                (19.0, 8.0),
                (16.0, 4.0),
                (10.0, 3.5),
                (5.0, 7.0),
                (3.5, 13.0),
                (6.0, 18.0),
                (11.0, 20.5),
                (17.0, 19.0),
                (20.0, 15.0),
            ]);
            line(&[(19.0, 3.0), (19.0, 9.0), (13.0, 9.0)]);
        }
        Icon::Stop => {
            painter.rect_filled(
                Rect::from_min_max(point(6.0, 6.0), point(18.0, 18.0)),
                size / 12.0,
                color,
            );
        }
        Icon::Open => {
            line(&[
                (10.0, 4.0),
                (4.0, 4.0),
                (4.0, 20.0),
                (20.0, 20.0),
                (20.0, 14.0),
            ]);
            line(&[(13.0, 3.0), (21.0, 3.0), (21.0, 11.0)]);
            line(&[(21.0, 3.0), (10.0, 14.0)]);
        }
        Icon::Copy => {
            box_at(8.0, 8.0, 12.0, 13.0, 2.0);
            line(&[
                (15.0, 5.0),
                (15.0, 3.0),
                (3.0, 3.0),
                (3.0, 16.0),
                (5.0, 16.0),
            ]);
        }
        Icon::Drive => {
            line(&[(3.0, 14.0), (6.0, 4.0), (18.0, 4.0), (21.0, 14.0)]);
            box_at(3.0, 14.0, 18.0, 6.0, 2.0);
            line(&[(7.0, 17.0), (7.5, 17.0)]);
            line(&[(11.0, 17.0), (11.5, 17.0)]);
        }
        Icon::Network => {
            box_at(8.0, 3.0, 8.0, 6.0, 1.0);
            line(&[(12.0, 9.0), (12.0, 14.0)]);
            line(&[(6.0, 16.0), (6.0, 14.0), (18.0, 14.0), (18.0, 16.0)]);
            box_at(3.0, 16.0, 6.0, 5.0, 1.0);
            box_at(15.0, 16.0, 6.0, 5.0, 1.0);
        }
        Icon::Map => {
            box_at(3.0, 3.0, 18.0, 18.0, 2.0);
            line(&[(12.0, 3.0), (12.0, 21.0)]);
            line(&[(12.0, 13.0), (21.0, 13.0)]);
        }
        Icon::List => {
            for y in [6.0, 12.0, 18.0] {
                line(&[(8.0, y), (21.0, y)]);
                line(&[(3.0, y), (4.0, y)]);
            }
        }
        Icon::Close => {
            line(&[(6.0, 6.0), (18.0, 18.0)]);
            line(&[(18.0, 6.0), (6.0, 18.0)]);
        }
        Icon::Settings => {
            for (x, y) in [(7.0, 7.0), (17.0, 16.0)] {
                line(&[(x, 3.0), (x, y - 3.0)]);
                line(&[(x, y + 3.0), (x, 21.0)]);
                circle(x, y, 3.0);
            }
        }
        Icon::Check => {
            line(&[(4.0, 12.0), (9.0, 17.0), (20.0, 6.0)]);
        }
        Icon::Warning => {
            line(&[(12.0, 3.0), (22.0, 21.0), (2.0, 21.0), (12.0, 3.0)]);
            line(&[(12.0, 9.0), (12.0, 14.0)]);
            painter.circle_filled(point(12.0, 17.0), size / 24.0, color);
        }
        Icon::Trash => {
            line(&[(4.0, 6.0), (20.0, 6.0)]);
            line(&[(8.0, 6.0), (8.0, 3.0), (16.0, 3.0), (16.0, 6.0)]);
            line(&[(6.0, 6.0), (7.0, 21.0), (17.0, 21.0), (18.0, 6.0)]);
            line(&[(10.0, 10.0), (10.0, 17.0)]);
            line(&[(14.0, 10.0), (14.0, 17.0)]);
        }
        Icon::Cleaner => {
            line(&[
                (13.0, 5.0),
                (11.0, 11.0),
                (5.0, 13.0),
                (11.0, 15.0),
                (13.0, 21.0),
                (15.0, 15.0),
                (21.0, 13.0),
                (15.0, 11.0),
                (13.0, 5.0),
            ]);
            line(&[(5.0, 2.0), (5.0, 8.0)]);
            line(&[(2.0, 5.0), (8.0, 5.0)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_icons_require_a_real_extension_and_preserve_node_kind() {
        for name in ["rs", "go", "jpg", ".png", "README"] {
            assert_eq!(for_entry(name, NodeKind::File), Icon::File, "{name}");
        }
        assert_eq!(for_entry("photo.PNG", NodeKind::File), Icon::Image);
        assert_eq!(for_entry("photo.PNG", NodeKind::Directory), Icon::Folder);
        assert_eq!(for_entry("photo.PNG", NodeKind::Symlink), Icon::Link);
        assert_eq!(for_entry("photo.PNG", NodeKind::MountPoint), Icon::Drive);
    }
}
