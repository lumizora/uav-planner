use super::{MAX_CELLS, MAX_CHECKS, Map, Point, window::Layout};
use crate::{Catalog, FileVersion, Grid, Issue, Result, Window, dsm::DsmSource};
use gdal::spatial_ref::SpatialRef;
use std::{collections::BTreeMap, path::PathBuf};

pub(super) struct AreaLoader<'a> {
    pub(super) dsm: &'a DsmSource,
    pub(super) catalog: &'a Catalog,
    pub(super) utm: &'a SpatialRef,
    pub(super) wgs: &'a SpatialRef,
    pub(super) r: f64,
    pub(super) allow_unknown: bool,
    pub(super) max_agl: Option<f64>,
    pub(super) exclusions: &'a [[f64; 4]],
    pub(super) files: &'a mut BTreeMap<PathBuf, FileVersion>,
    pub(super) remaining_cells: usize,
}

pub(super) struct Area {
    grid: Grid,
    layout: Layout,
    r: f64,
    allow_unknown: bool,
    max_agl: Option<f64>,
    z: Vec<Option<f32>>,
    ground: Option<Vec<Option<f64>>>,
    excluded: Vec<bool>,
}

impl AreaLoader<'_> {
    fn remember(&mut self, versions: Vec<FileVersion>) -> Result<()> {
        for version in versions {
            let recorded = self
                .files
                .entry(version.path.clone())
                .or_insert_with(|| version.clone());
            if *recorded != version {
                return Err(
                    Issue::new("MAP_CHANGED", "a map input changed during planning").into(),
                );
            }
        }
        Ok(())
    }

    pub(super) fn window(&self, a: Point, b: Point, padding: f64) -> (Grid, i64, i64) {
        let grid = self.dsm.grid;
        let [x, dx, _, y, _, dy] = grid.transform;
        let bounds = |a: f64, b: f64, extent: usize| {
            let lo = (a.min(b) - padding).floor() as i64;
            let hi = (a.max(b) + padding).ceil() as i64;
            if self.allow_unknown {
                (lo, hi)
            } else {
                (lo.max(0), hi.min(extent as i64))
            }
        };
        let (col, right) = bounds((a[0] - x) / dx, (b[0] - x) / dx, grid.width);
        let (row, bottom) = bounds((a[1] - y) / dy, (b[1] - y) / dy, grid.height);
        let window = Grid {
            transform: [x + col as f64 * dx, dx, 0.0, y + row as f64 * dy, 0.0, dy],
            width: right.saturating_sub(col).max(0) as usize,
            height: bottom.saturating_sub(row).max(0) as usize,
        };
        (window, col, row)
    }

    pub(super) fn load(&mut self, a: Point, b: Point, padding: f64, compact: bool) -> Result<Area> {
        let (planning_grid, col, row) = self.window(a, b, padding);
        let [x, dx, _, y, _, dy] = planning_grid.transform;
        let Grid { width, height, .. } = planning_grid;
        let to_cell = |p: Point| [(p[0] - x) / dx, (p[1] - y) / dy];
        let layout = Layout::new(width, height, to_cell(a), to_cell(b), padding, compact)?;
        let windows = layout.read_windows();
        let count: usize = windows
            .iter()
            .map(|window| window.width * window.height)
            .sum();
        self.remaining_cells = self
            .remaining_cells
            .checked_sub(count)
            .ok_or_else(|| Issue::new("SEARCH_BUDGET_EXCEEDED", "total raster read limit"))?;
        let grid = self.dsm.grid;
        let mut z = vec![None; layout.len];
        let mut ground_values = self.max_agl.map(|_| vec![None; layout.len]);
        for window in windows {
            let tile_col = col + window.col as i64;
            let tile_row = row + window.row as i64;
            let left = tile_col.max(0);
            let top = tile_row.max(0);
            let right = (tile_col + window.width as i64).min(grid.width as i64);
            let bottom = (tile_row + window.height as i64).min(grid.height as i64);
            if right > left && bottom > top {
                let piece = Window {
                    col: left as usize,
                    row: top as usize,
                    width: (right - left) as usize,
                    height: (bottom - top) as usize,
                };
                let selection = self.dsm.read(piece)?;
                let first_col = (left - col) as usize;
                let first_row = (top - row) as usize;
                for (i, values) in selection.source_z.chunks_exact(piece.width).enumerate() {
                    let span = &layout.rows[first_row + i];
                    let start = span.cols.start.max(first_col);
                    let end = span.cols.end.min(first_col + piece.width);
                    if start < end {
                        let offset = span.offset + start - span.cols.start;
                        z[offset..offset + end - start]
                            .copy_from_slice(&values[start - first_col..end - first_col]);
                    }
                }
                self.remember(selection.files)?;
            }
            if let Some(ground) = ground_values.as_mut() {
                let sampling_grid = Grid {
                    transform: [
                        x + window.col as f64 * dx,
                        dx,
                        0.0,
                        y + window.row as f64 * dy,
                        0.0,
                        dy,
                    ],
                    width: window.width,
                    height: window.height,
                };
                let (values, versions) =
                    self.catalog
                        .ground_for_grid(sampling_grid, self.utm, self.wgs)?;
                self.remember(versions)?;
                for (i, values) in values.chunks_exact(window.width).enumerate() {
                    let span = &layout.rows[window.row + i];
                    ground[span.offset..span.offset + span.cols.len()].copy_from_slice(
                        &values[span.cols.start - window.col..span.cols.end - window.col],
                    );
                }
            }
        }
        let mut excluded = vec![false; layout.len];
        for &[w, s, e, n] in self.exclusions {
            let c0 = (((w - x) / dx - 1e-7).ceil() as usize)
                .saturating_sub(1)
                .min(width);
            let c1 = (((e - x) / dx + 1e-7).floor() + 1.0) as usize;
            let r0 = (((n - y) / dy - 1e-7).ceil() as usize)
                .saturating_sub(1)
                .min(height);
            let r1 = (((s - y) / dy + 1e-7).floor() + 1.0) as usize;
            let first_row = r0.min(height);
            for span in &layout.rows[first_row..r1.min(height).max(first_row)] {
                let first = c0.max(span.cols.start);
                let last = c1.min(span.cols.end);
                if first < last {
                    excluded[span.offset + first - span.cols.start
                        ..span.offset + last - span.cols.start]
                        .fill(true);
                }
            }
        }
        if let Some(values) = ground_values.as_mut() {
            for (ground, surface) in values.iter_mut().zip(&z) {
                if let (Some(ground), Some(surface)) = (ground, surface) {
                    *ground = ground.min(f64::from(*surface));
                }
            }
        }
        Ok(Area {
            grid: planning_grid,
            layout,
            r: self.r,
            allow_unknown: self.allow_unknown,
            max_agl: self.max_agl,
            z,
            ground: ground_values,
            excluded,
        })
    }

    pub(super) fn long_path(
        &mut self,
        a: Point,
        b: Point,
        padding: f64,
        altitude: f64,
        clearance: f64,
    ) -> Result<(&'static str, Vec<Point>)> {
        let [dx, dy] = [b[0] - a[0], b[1] - a[1]];
        let length = dx.hypot(dy).max(f64::MIN_POSITIVE);
        let offset = ((padding - self.r - 2.0) * self.dsm.grid.transform[1]).max(0.0);
        let normal = [-dy / length * offset, dx / length * offset];
        let mut points = vec![a];
        let mut start = a;
        let mut detoured = false;
        for (nominal_start, next) in split(a, b) {
            self.remaining_cells = MAX_CELLS * 2;
            let mut checks = MAX_CHECKS;
            let mut search = MAX_CELLS * 16;
            let direct = self.load(start, next, self.r + 2.0, true)?;
            let line = direct.map(altitude, clearance);
            if line
                .segment(direct.to_cell(start), direct.to_cell(next), &mut checks)?
                .is_ok()
            {
                if start != nominal_start {
                    points.push(next);
                }
                start = next;
                continue;
            }

            detoured = true;
            if points.last() != Some(&start) {
                points.push(start);
            }
            let area = self.load(start, next, padding, true)?;
            let mut failure = None;
            let mut leg = None;
            // Intermediate joins are virtual. Move a join off the center line
            // when it lands on an obstacle or in an unobserved cell.
            let offsets: &[f64] = if next == b || offset == 0.0 {
                &[0.0]
            } else {
                &[0.0, -0.25, 0.25, -0.5, 0.5, -0.8, 0.8]
            };
            for factor in offsets {
                let target = [next[0] + factor * normal[0], next[1] + factor * normal[1]];
                match area.path(start, target, altitude, clearance, &mut checks, &mut search) {
                    Ok((_, waypoints)) => {
                        leg = Some(waypoints);
                        break;
                    }
                    Err(error) if is_budget_error(error.as_ref()) => return Err(error),
                    Err(error) => {
                        // Preserve the nominal failure for the actual endpoint,
                        // or a missing-data reason for compatible retry.
                        if failure.is_none()
                            || error
                                .downcast_ref::<Issue>()
                                .is_some_and(|issue| issue.code == "DATA_INSUFFICIENT")
                        {
                            failure = Some(error);
                        }
                    }
                }
            }
            let leg = leg.ok_or_else(|| failure.expect("at least one seam was attempted"))?;
            start = *leg.last().expect("a planned leg has an endpoint");
            points.extend(leg.into_iter().skip(1));
        }
        if detoured {
            if points.last() != Some(&b) {
                points.push(b);
            }
            Ok(("segmented", points))
        } else {
            Ok(("direct", vec![a, b]))
        }
    }
}

impl Area {
    pub(super) fn to_cell(&self, point: Point) -> Point {
        let [x, dx, _, y, _, dy] = self.grid.transform;
        [(point[0] - x) / dx, (point[1] - y) / dy]
    }

    pub(super) fn map(&self, altitude: f64, clearance: f64) -> Map<'_> {
        Map {
            width: self.grid.width,
            height: self.grid.height,
            layout: &self.layout,
            r: self.r,
            altitude,
            clearance,
            z: &self.z,
            allow_unknown: self.allow_unknown,
            excluded: &self.excluded,
            ground: self.ground.as_deref().zip(self.max_agl),
        }
    }

    pub(super) fn path(
        &self,
        a: Point,
        b: Point,
        altitude: f64,
        clearance: f64,
        checks: &mut usize,
        search: &mut usize,
    ) -> Result<(&'static str, Vec<Point>)> {
        let (method, points) =
            self.map(altitude, clearance)
                .path(self.to_cell(a), self.to_cell(b), checks, search)?;
        let [x, dx, _, y, _, dy] = self.grid.transform;
        let mut route: Vec<_> = points
            .into_iter()
            .map(|[col, row]| [x + col * dx, y + row * dy])
            .collect();
        route[0] = a;
        let last = route.len() - 1;
        route[last] = b;
        Ok((method, route))
    }

    pub(super) fn verify(
        &self,
        a: Point,
        b: Point,
        altitude: f64,
        clearance: f64,
        checks: &mut usize,
    ) -> Result<f64> {
        self.map(altitude, clearance)
            .segment(self.to_cell(a), self.to_cell(b), checks)?
            .map_err(|_| Issue::new("INTERNAL_ERROR", "Route validation failed").into())
    }
}

pub(super) fn is_budget_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<Issue>()
        .is_some_and(|issue| issue.code == "SEARCH_BUDGET_EXCEEDED")
}

pub(super) fn split(a: Point, b: Point) -> impl Iterator<Item = (Point, Point)> {
    const LEG_M: f64 = 200.0;
    let [dx, dy] = [b[0] - a[0], b[1] - a[1]];
    let legs = (dx.hypot(dy) / LEG_M).ceil().max(1.0) as usize;
    let point = move |i| {
        if i == legs {
            b
        } else {
            let t = i as f64 / legs as f64;
            [a[0] + t * dx, a[1] + t * dy]
        }
    };
    (0..legs).map(move |i| (point(i), point(i + 1)))
}
