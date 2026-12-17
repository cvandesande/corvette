use std::num::NonZeroUsize;

use crate::motion::plane::Plane;

/// The bounding rectangle of one outer blob and twice the area its boundary encloses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contour {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub twice_area: u64,
}

/// Returns the outer contour of every blob open to the background, last discovered first, or `None` to refuse a mask whose padded grid cannot be laid out.
#[must_use]
pub fn external_contours(mask: Plane<'_>) -> Option<Vec<Contour>> {
    let shape = mask.shape();
    let (width, height) = (shape.width(), shape.height());
    if mask.data().is_empty() {
        return Some(Vec::new());
    }
    let stride = NonZeroUsize::new(width.checked_add(2)?)?;
    let rows = height.checked_add(2)?;
    let cells = stride.get().checked_mul(rows)?;
    let mut grid = vec![0u8; cells];
    for (line, padded_row) in mask
        .data()
        .chunks_exact(width)
        .zip(grid.chunks_exact_mut(stride.get()).skip(1).take(height))
    {
        for (cell, &byte) in padded_row.iter_mut().skip(1).zip(line) {
            *cell = u8::from(byte != 0);
        }
    }
    let outside = flood_outside(&grid, cells, stride)?;
    // steps for directions 0 east, 1 north-east, 2 north, 3 north-west, 4 west, 5 south-west, 6 south, 7 south-east
    let steps: [(usize, usize); 8] = [
        (1, 0),
        (1, stride.get()),
        (0, stride.get()),
        (0, stride.get().saturating_add(1)),
        (0, 1),
        (stride.get(), 1),
        (stride.get(), 0),
        (stride.get().saturating_add(1), 0),
    ];
    let mut contours = Vec::new();
    let mut seen = vec![false; cells];
    let walk = Walk {
        grid: &grid,
        outside: &outside,
        steps: &steps,
        stride,
    };
    for row in 1..=height {
        let row_base = row.saturating_mul(stride.get());
        for col in 1..=width {
            let start = row_base.saturating_add(col);
            let (Some(&cell), Some(&visited)) = (grid.get(start), seen.get(start)) else {
                return None;
            };
            if cell == 0 || visited {
                continue;
            }
            let blob = walk.scan(&mut seen, start, row, col)?;
            if !blob.open_to_outside {
                continue;
            }
            let twice_area = trace(&grid, cells, stride, start, &steps)?;
            contours.push(Contour {
                x: blob.min_col.saturating_sub(1),
                y: blob.min_row.saturating_sub(1),
                width: blob.max_col.saturating_sub(blob.min_col).saturating_add(1),
                height: blob.max_row.saturating_sub(blob.min_row).saturating_add(1),
                twice_area,
            });
        }
    }
    contours.reverse();
    Some(contours)
}

struct Blob {
    min_row: usize,
    max_row: usize,
    min_col: usize,
    max_col: usize,
    open_to_outside: bool,
}

/// The padded grid, as carried while blobs are visited.
struct Walk<'a> {
    grid: &'a [u8],
    outside: &'a [bool],
    steps: &'a [(usize, usize); 8],
    stride: NonZeroUsize,
}

impl Walk<'_> {
    /// Marks and visits the whole blob started at `start`; `None` refuses an off-grid read.
    fn scan(&self, seen: &mut [bool], start: usize, row: usize, col: usize) -> Option<Blob> {
        let mut blob = Blob {
            min_row: row,
            max_row: row,
            min_col: col,
            max_col: col,
            open_to_outside: false,
        };
        *seen.get_mut(start)? = true;
        let mut stack = vec![start];
        while let Some(here) = stack.pop() {
            let here_row = here / self.stride;
            let here_col = here % self.stride;
            blob.min_row = blob.min_row.min(here_row);
            blob.max_row = blob.max_row.max(here_row);
            blob.min_col = blob.min_col.min(here_col);
            blob.max_col = blob.max_col.max(here_col);
            for &(add, sub) in self.steps {
                let next = here.saturating_add(add).saturating_sub(sub);
                if self.grid.get(next) == Some(&1) {
                    if let Some(flag) = seen.get_mut(next)
                        && !*flag
                    {
                        *flag = true;
                        stack.push(next);
                    }
                } else if self.outside.get(next) == Some(&true) {
                    blob.open_to_outside = true;
                }
            }
        }
        Some(blob)
    }
}

fn flood_outside(grid: &[u8], cells: usize, stride: NonZeroUsize) -> Option<Vec<bool>> {
    let mut outside = vec![false; cells];
    *outside.first_mut()? = true;
    let mut stack = vec![0usize];
    while let Some(here) = stack.pop() {
        let col = here % stride;
        for candidate in [
            here.checked_sub(stride.get()),
            here.checked_add(stride.get()).filter(|next| *next < cells),
            if col > 0 { here.checked_sub(1) } else { None },
            if col.saturating_add(1) < stride.get() {
                here.checked_add(1)
            } else {
                None
            },
        ] {
            if let Some(next) = candidate
                && grid.get(next) == Some(&0)
                && outside.get(next) == Some(&false)
            {
                *outside.get_mut(next)? = true;
                stack.push(next);
            }
        }
    }
    Some(outside)
}

fn trace(
    grid: &[u8],
    cells: usize,
    stride: NonZeroUsize,
    start: usize,
    steps: &[(usize, usize); 8],
) -> Option<u64> {
    // every direction but west, turning one step at a time from north-west
    let mut first_direction = None;
    for probe in [3usize, 2, 1, 0, 7, 6, 5] {
        let (add, sub) = *steps.get(probe)?;
        let neighbour = start.saturating_add(add).saturating_sub(sub);
        if grid.get(neighbour) == Some(&1) {
            first_direction = Some(probe);
            break;
        }
    }
    let Some(first) = first_direction else {
        return Some(0);
    };
    let (add, sub) = *steps.get(first)?;
    let partner = start.saturating_add(add).saturating_sub(sub);
    let bound = cells
        .checked_mul(8)
        .and_then(|limit| limit.checked_add(64))
        .unwrap_or(usize::MAX);
    let mut here = start;
    let mut direction = first;
    let mut twice: i128 = 0;
    let mut walked = 0usize;
    loop {
        walked = walked.saturating_add(1);
        if walked > bound {
            break;
        }
        let mut search = direction;
        let mut next = here;
        while search < 15 {
            search = search.saturating_add(1);
            let (add, sub) = *steps.get(search & 7)?;
            next = here.saturating_add(add).saturating_sub(sub);
            if grid.get(next) == Some(&1) {
                break;
            }
        }
        direction = search & 7;
        twice = twice.saturating_add(crossing(here, next, stride)?);
        if next == start && here == partner {
            break;
        }
        here = next;
        direction = (direction.saturating_add(4)) & 7;
    }
    Some(u64::try_from(twice.abs()).unwrap_or(u64::MAX))
}

fn crossing(from: usize, to: usize, stride: NonZeroUsize) -> Option<i128> {
    let x1 = i128::try_from(from % stride).ok()?;
    let y1 = i128::try_from(from / stride).ok()?;
    let x2 = i128::try_from(to % stride).ok()?;
    let y2 = i128::try_from(to / stride).ok()?;
    x1.checked_mul(y2)?.checked_sub(x2.checked_mul(y1)?)
}
