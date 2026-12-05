use super::{MAX_CELLS, Point};
use crate::{Issue, Result, Window};
use std::ops::Range;

pub(super) struct Layout {
    width: usize,
    pub(super) rows: Vec<Row>,
    pub(super) len: usize,
}

pub(super) struct Row {
    pub(super) cols: Range<usize>,
    pub(super) offset: usize,
}

impl Layout {
    pub(super) fn new(
        width: usize,
        height: usize,
        a: Point,
        b: Point,
        padding: f64,
        compact: bool,
    ) -> Result<Self> {
        if width == 0 || height == 0 || width.max(height) > MAX_CELLS {
            return Err(window_limit());
        }
        if !compact && width.saturating_mul(height) <= MAX_CELLS {
            return Ok(Self::rectangle(width, height));
        }
        let mut layout = Self {
            width,
            rows: Vec::new(),
            len: 0,
        };
        for y in 0..height {
            let cols = segment_columns(a, b, padding, y)
                .map_or(0..0, |cols| cols.start.min(width)..cols.end.min(width));
            let offset = layout.len;
            layout.len += cols.len();
            if layout.len > MAX_CELLS {
                return Err(window_limit());
            }
            layout.rows.push(Row { cols, offset });
        }
        Ok(layout)
    }

    pub(super) fn rectangle(width: usize, height: usize) -> Self {
        Self {
            width,
            rows: (0..height)
                .map(|y| Row {
                    cols: 0..width,
                    offset: y * width,
                })
                .collect(),
            len: width * height,
        }
    }

    pub(super) fn cell(&self, x: usize, y: usize) -> Option<usize> {
        let row = self.rows.get(y)?;
        row.cols
            .contains(&x)
            .then(|| row.offset + x - row.cols.start)
    }

    pub(super) fn is_compact(&self) -> bool {
        self.len < self.width.saturating_mul(self.rows.len())
    }

    pub(super) fn read_windows(&self) -> Vec<Window> {
        if !self.is_compact() {
            return vec![Window {
                col: 0,
                row: 0,
                width: self.width,
                height: self.rows.len(),
            }];
        }
        // Group neighboring rows to reuse raster reads while limiting the extra cells
        // fetched from the rectangular corners of each strip.
        let mut windows = Vec::new();
        let mut rows = self.rows.iter().enumerate().peekable();
        while let Some((row, first)) = rows.next() {
            if first.cols.is_empty() {
                continue;
            }
            let mut cols = first.cols.clone();
            let mut height = 1;
            let mut cells = cols.len();
            while let Some((_, next)) = rows.peek() {
                let combined = cols.start.min(next.cols.start)..cols.end.max(next.cols.end);
                let size = combined.len().saturating_mul(height + 1);
                if next.cols.is_empty() || size > MAX_CELLS || size > 2 * (cells + next.cols.len())
                {
                    break;
                }
                cols = combined;
                height += 1;
                cells += next.cols.len();
                rows.next();
            }
            windows.push(Window {
                col: cols.start,
                row,
                width: cols.len(),
                height,
            });
        }
        windows
    }
}

fn window_limit() -> Box<dyn std::error::Error> {
    Issue::new(
        "SEARCH_BUDGET_EXCEEDED",
        "DSM planning corridor exceeds cell limit",
    )
    .into()
}

// Closed-cell coverage in one row, including contact with a grid edge or corner.
pub(super) fn segment_columns(a: Point, b: Point, margin: f64, row: usize) -> Option<Range<usize>> {
    // Round the candidate range outward before the exact intersection check.
    let margin = margin + 1e-9;
    let low = row as f64 - margin;
    let high = row as f64 + 1.0 + margin;
    let dy = b[1] - a[1];
    let (first, last) = if dy == 0.0 {
        if !(low..=high).contains(&a[1]) {
            return None;
        }
        (0.0, 1.0)
    } else {
        let t0 = (low - a[1]) / dy;
        let t1 = (high - a[1]) / dy;
        (t0.min(t1).max(0.0), t0.max(t1).min(1.0))
    };
    if first > last {
        return None;
    }
    let dx = b[0] - a[0];
    let x0 = a[0] + first * dx;
    let x1 = a[0] + last * dx;
    let left = (x0.min(x1) - margin).ceil() as usize;
    let right = (x0.max(x1) + margin).floor() as usize;
    Some(left.saturating_sub(1)..right.saturating_add(1))
}
