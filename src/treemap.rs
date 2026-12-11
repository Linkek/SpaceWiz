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
    let mut ranked: Vec<_> = items
        .iter()
        .copied()
        .filter(|&(_, bytes)| bytes > 0)
        .collect();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let total = ranked.iter().map(|&(_, bytes)| u128::from(bytes)).sum();
    layout_ranked(
        ranked.iter().copied(),
        ranked.len(),
        total,
        bounds,
        max_tiles,
    )
}

/// The caller supplies the largest positive weights in descending order and
/// totals for all positive children. Only the visible prefix is consumed.
pub fn layout_ranked(
    largest: impl IntoIterator<Item = (usize, u64)>,
    count: usize,
    total_bytes: u128,
    bounds: Rect,
    max_tiles: usize,
) -> Vec<Tile> {
    if max_tiles == 0 || !bounds.is_finite() || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return Vec::new();
    }
    let take = if count > max_tiles {
        max_tiles - 1
    } else {
        count
    };
    let mut sorted = Vec::with_capacity(count.min(max_tiles));
    let mut remaining_bytes = total_bytes;
    for (id, bytes) in largest.into_iter().take(take) {
        remaining_bytes -= u128::from(bytes);
        sorted.push(Item {
            id,
            bytes,
            items: 1,
            weight: bytes as f64,
        });
    }
    if count > max_tiles {
        sorted.push(Item {
            id: REMAINDER_ID,
            bytes: remaining_bytes.min(u128::from(u64::MAX)) as u64,
            items: count - take,
            weight: remaining_bytes as f64,
        });
        sorted.sort_unstable_by(|a, b| b.weight.total_cmp(&a.weight).then(a.id.cmp(&b.id)));
    }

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
    fn ranked_layout_reads_only_visible_children_and_preserves_a_wide_tail() {
        let bytes = u64::MAX;
        let largest = [(0, bytes), (1, bytes)]
            .into_iter()
            .chain(std::iter::from_fn(|| {
                panic!("read past the visible prefix")
            }));
        let tiles = layout_ranked(largest, 1_000_002, u128::from(bytes) * 3, bounds(), 3);
        assert_geometry(&tiles, bounds());
        let remainder = tiles.iter().find(|tile| tile.id == REMAINDER_ID).unwrap();
        assert_eq!((remainder.items, remainder.bytes), (1_000_000, bytes));
        assert!((remainder.rect.area() / bounds().area() - 1.0 / 3.0).abs() < 0.00001);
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
