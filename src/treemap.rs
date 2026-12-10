//! Squarified treemap geometry. Sizes are normalized in f64 before coordinates
//! are converted to egui's f32 points, keeping large byte totals finite.

use eframe::egui::{Rect, pos2};

/// Reserved ID used by `layout_limited` for the combined smallest entries.
pub const REMAINDER_ID: usize = usize::MAX;

#[derive(Clone, Copy, Debug)]
pub struct Tile {
    pub id: usize,
    pub rect: Rect,
    pub bytes: u64,
    /// Number of source entries represented by this tile.
    pub items: usize,
}

#[derive(Clone, Copy)]
struct Item {
    id: usize,
    bytes: u64,
    items: usize,
    weight: f64,
}

/// Lay out positive weights in descending order. Input IDs are preserved.
#[cfg(test)]
fn layout(items: &[(usize, u64)], bounds: Rect) -> Vec<Tile> {
    layout_limited(items, bounds, usize::MAX)
}

/// Limit painting cost while preserving each displayed entry's share of the
/// total. When necessary, the last tile combines all remaining small entries.
/// A zero budget returns no tiles. IDs must differ from `REMAINDER_ID` when
/// callers need to distinguish the combined tile.
#[cfg(test)]
pub fn layout_limited(items: &[(usize, u64)], bounds: Rect, max_tiles: usize) -> Vec<Tile> {
    layout_iter_limited(items.iter().copied(), bounds, max_tiles)
}

pub fn layout_iter_limited(
    items: impl IntoIterator<Item = (usize, u64)>,
    bounds: Rect,
    max_tiles: usize,
) -> Vec<Tile> {
    if max_tiles == 0 || !bounds.is_finite() || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return Vec::new();
    }

    let mut sorted: Vec<Item> = items
        .into_iter()
        .filter(|(_, bytes)| *bytes > 0)
        .map(|(id, bytes)| Item {
            id,
            bytes,
            items: 1,
            weight: bytes as f64,
        })
        .collect();
    if sorted.len() > max_tiles {
        // Selection is linear in the directory's entry count. Only the small
        // visible prefix needs sorting when a folder holds millions of files.
        sorted.select_nth_unstable_by(max_tiles - 1, |a, b| {
            b.bytes.cmp(&a.bytes).then(a.id.cmp(&b.id))
        });
        let tail = &sorted[max_tiles - 1..];
        let combined = Item {
            id: REMAINDER_ID,
            bytes: tail
                .iter()
                .fold(0_u64, |sum, item| sum.saturating_add(item.bytes)),
            items: tail.len(),
            // Keep the true floating-point weight even if the public byte
            // counter saturates for synthetic inputs whose sum exceeds u64.
            weight: tail.iter().map(|item| item.weight).sum(),
        };
        sorted.truncate(max_tiles - 1);
        sorted.push(combined);
    }
    sorted.sort_unstable_by(|a, b| b.weight.total_cmp(&a.weight).then(a.id.cmp(&b.id)));

    let total: f64 = sorted.iter().map(|item| item.weight).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let area = f64::from(bounds.width()) * f64::from(bounds.height());
    for item in &mut sorted {
        item.weight = item.weight / total * area;
    }

    let mut result = Vec::with_capacity(sorted.len());
    let mut remaining = bounds;
    let mut start = 0;
    while start < sorted.len() {
        let side = f64::from(remaining.width().min(remaining.height()));
        if side <= 0.0 {
            // Subpixel weights may exhaust f32 coordinates before every item
            // is placed. Preserve their IDs as zero-area rectangles.
            result.extend(sorted[start..].iter().map(|item| Tile {
                id: item.id,
                rect: Rect::from_min_max(bounds.max, bounds.max),
                bytes: item.bytes,
                items: item.items,
            }));
            break;
        }
        let mut end = start + 1;
        let mut sum = sorted[start].weight;
        let mut best = worst_ratio(sum, sorted[start].weight, sorted[start].weight, side);
        while end < sorted.len() {
            let next_sum = sum + sorted[end].weight;
            let next = worst_ratio(next_sum, sorted[start].weight, sorted[end].weight, side);
            if next > best {
                break;
            }
            sum = next_sum;
            best = next;
            end += 1;
        }
        place_row(
            &sorted[start..end],
            sum,
            &mut remaining,
            &mut result,
            end == sorted.len(),
        );
        start = end;
    }
    result
}

fn worst_ratio(sum: f64, largest: f64, smallest: f64, side: f64) -> f64 {
    let side_squared = side * side;
    let sum_squared = sum * sum;
    (side_squared * largest / sum_squared).max(sum_squared / (side_squared * smallest))
}

fn place_row(items: &[Item], area: f64, remaining: &mut Rect, result: &mut Vec<Tile>, last: bool) {
    let vertical = remaining.width() >= remaining.height();
    let short_side = if vertical {
        remaining.height()
    } else {
        remaining.width()
    };
    let thickness = (area / f64::from(short_side)) as f32;
    let edge = if vertical {
        if last {
            remaining.right()
        } else {
            (remaining.left() + thickness).min(remaining.right())
        }
    } else if last {
        remaining.bottom()
    } else {
        (remaining.top() + thickness).min(remaining.bottom())
    };
    let mut cursor = if vertical {
        remaining.top()
    } else {
        remaining.left()
    };
    let mut used_area = 0.0;
    for (index, item) in items.iter().enumerate() {
        used_area += item.weight;
        let next = if index + 1 == items.len() {
            if vertical {
                remaining.bottom()
            } else {
                remaining.right()
            }
        } else {
            let fraction = (used_area / area) as f32;
            if vertical {
                remaining.top() + remaining.height() * fraction
            } else {
                remaining.left() + remaining.width() * fraction
            }
        };
        let rect = if vertical {
            Rect::from_min_max(pos2(remaining.left(), cursor), pos2(edge, next))
        } else {
            Rect::from_min_max(pos2(cursor, remaining.top()), pos2(next, edge))
        };
        result.push(Tile {
            id: item.id,
            rect,
            bytes: item.bytes,
            items: item.items,
        });
        cursor = next;
    }
    if vertical {
        remaining.min.x = edge;
    } else {
        remaining.min.y = edge;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Rect {
        Rect::from_min_max(pos2(10.0, 20.0), pos2(1010.0, 620.0))
    }

    fn assert_geometry(tiles: &[Tile], bounds: Rect) {
        let sum: f32 = tiles.iter().map(|tile| tile.rect.area()).sum();
        assert!((sum - bounds.area()).abs() < bounds.area() * 0.00001);
        for (index, tile) in tiles.iter().enumerate() {
            assert!(tile.rect.is_finite());
            assert!(tile.rect.width() >= 0.0 && tile.rect.height() >= 0.0);
            assert!(bounds.contains_rect(tile.rect));
            for other in &tiles[index + 1..] {
                let overlap = tile.rect.intersect(other.rect);
                assert!(overlap.width() <= 0.0 || overlap.height() <= 0.0);
            }
        }
    }

    #[test]
    fn fills_bounds_and_preserves_area_proportions() {
        let items = [(4, 1), (2, 20), (1, 50), (3, 29), (5, 0)];
        let tiles = layout(&items, bounds());
        assert_eq!(tiles.len(), 4);
        assert_geometry(&tiles, bounds());
        for tile in tiles {
            let expected = tile.bytes as f32 / 100.0;
            assert!((tile.rect.area() / bounds().area() - expected).abs() < 0.00001);
        }
    }

    #[test]
    fn handles_extreme_weights_and_narrow_bounds() {
        let items = [(1, u64::MAX), (2, u64::MAX / 2), (3, 1), (4, 0)];
        for bounds in [
            bounds(),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1000.0)),
        ] {
            let tiles = layout(&items, bounds);
            assert_geometry(&tiles, bounds);
        }
    }

    #[test]
    fn limited_layout_preserves_remaining_bytes() {
        let items = [(1, 40), (2, 30), (3, 20), (4, 10)];
        let tiles = layout_limited(&items, bounds(), 3);
        assert_geometry(&tiles, bounds());
        assert_eq!(tiles.len(), 3);
        let remainder = tiles.iter().find(|tile| tile.id == REMAINDER_ID).unwrap();
        assert_eq!((remainder.bytes, remainder.items), (30, 2));
        assert!((remainder.rect.area() / bounds().area() - 0.3).abs() < 0.00001);
    }

    #[test]
    fn empty_and_invalid_layouts_are_empty() {
        assert!(layout(&[], bounds()).is_empty());
        assert!(layout(&[(0, 0)], bounds()).is_empty());
        assert!(layout(&[(0, 1)], Rect::NOTHING).is_empty());
        assert!(layout_limited(&[(0, 1)], bounds(), 0).is_empty());
        let tiles = layout_limited(&[(0, 10), (1, 20)], bounds(), 1);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].rect, bounds());
        assert_eq!(tiles[0].items, 2);
    }

    #[test]
    fn many_uneven_entries_have_no_overlap() {
        let items: Vec<_> = (0..256)
            .map(|id| (id, ((id * 719 + 11) % 1031 + 1) as u64))
            .collect();
        assert_geometry(&layout(&items, bounds()), bounds());
    }
}
