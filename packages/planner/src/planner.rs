use super::{Catalog, FileVersion, Grid, LonLat, Result, Sample, dsm::DsmSource};
use area::{AreaLoader, is_budget_error, split};
use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::path::Path;
use window::{Layout, segment_columns};

mod area;

mod window;

const MAX_CELLS: usize = 524_288;
const MAX_CHECKS: usize = 8 * MAX_CELLS;
pub(crate) type Point = [f64; 2];

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct VerticalReference {
    status: String,
    pub(crate) datum: Option<String>,
    unit: Option<String>,
    evidence: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Mission {
    pub datum: String,
    pub altitude_m: f64,
    pub clearance_m: f64,
    pub horizontal_margin_m: f64,
    pub search_padding_m: f64,
    // Closed west/south/east/north rectangles in EPSG:32650 metres.
    #[serde(default)]
    pub exclusion_rectangles: Vec<[f64; 4]>,
}

#[derive(Serialize)]
pub struct Route {
    status: &'static str,
    method: &'static str,
    horizontal_epsg: u32,
    pub(crate) waypoints_utm: Vec<Point>,
    pub(crate) altitude_m: f64,
    pub(crate) minimum_map_clearance_m: f64,
    vertical_reference: VerticalReference,
    mission: Mission,
    planning_grid: Grid,
    map_files: Vec<FileVersion>,
    dem_endpoints: [Sample; 2],
    #[serde(skip)]
    pub(crate) endpoint_heights: Option<[f64; 2]>,
}

pub fn plan(
    index: &Path,
    directory: &Path,
    start: LonLat,
    end: LonLat,
    mission: Mission,
) -> Result<Route> {
    plan_inner(index, directory, start, end, mission, None)
}

pub(crate) struct AirMission {
    pub endpoint_heights: [Option<f64>; 2],
    pub requested_cruise: Option<f64>,
    pub max_agl: f64,
    pub allow_unknown: bool,
}

pub(crate) fn plan_air(
    index: &Path,
    directory: &Path,
    start: LonLat,
    end: LonLat,
    mission: Mission,
    air: AirMission,
) -> Result<Route> {
    plan_inner(index, directory, start, end, mission, Some(air))
}

fn plan_inner(
    index: &Path,
    directory: &Path,
    start: LonLat,
    end: LonLat,
    mut mission: Mission,
    air: Option<AirMission>,
) -> Result<Route> {
    let index_version = FileVersion::read(index)?;
    let catalog = Catalog::open(&index_version.path)?;
    let dem_endpoints = catalog.endpoints(start, end)?;
    if air.is_some() {
        require_dem_datum(&catalog)?;
    }
    let dsm = DsmSource::open(directory)?;
    let (vertical, dsm_version) = dsm.vertical()?;
    if vertical.datum.as_deref() != Some(mission.datum.as_str()) {
        return Err(crate::Issue::new(
            "VERTICAL_REFERENCE_MISMATCH",
            "mission datum differs from DSM",
        )
        .into());
    }
    let code = mission
        .datum
        .strip_prefix("EPSG:")
        .and_then(|s| s.parse::<u32>().ok());
    let crs = code.and_then(|code| SpatialRef::from_epsg(code).ok());
    if !crs
        .is_some_and(|crs| (crs.is_vertical() || code == Some(4979)) && crs.linear_units() == 1.0)
    {
        return Err(crate::Issue::new(
            "INVALID_VERTICAL_REFERENCE",
            "expected a metre vertical EPSG CRS or EPSG:4979",
        )
        .into());
    }
    if !mission.altitude_m.is_finite()
        || [
            mission.clearance_m,
            mission.horizontal_margin_m,
            mission.search_padding_m,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
        || mission.clearance_m == 0.0
        || mission.exclusion_rectangles.len() > 32
        || mission
            .exclusion_rectangles
            .iter()
            .any(|[w, s, e, n]| ![w, s, e, n].iter().all(|v| v.is_finite()) || w >= e || s >= n)
    {
        return Err(crate::Issue::new(
            "INVALID_MISSION",
            "check altitude, margins, search padding and exclusion rectangles",
        )
        .into());
    }
    let mut files = BTreeMap::from([
        (index_version.path.clone(), index_version),
        (dsm_version.path.clone(), dsm_version),
    ]);
    let grid = dsm.grid;
    let [_, dx, _, _, _, dy] = grid.transform;
    if dx != 0.5 || dy != -0.5 {
        return Err(crate::Issue::new("INVALID_DSM", "planner requires a 0.5 m grid").into());
    }
    let mut source = SpatialRef::from_epsg(4326)?;
    let mut target = SpatialRef::from_epsg(32650)?;
    source.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    target.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let mut xs = [start.lon_deg, end.lon_deg];
    let mut ys = [start.lat_deg, end.lat_deg];
    CoordTransform::new(&source, &target)?.transform_coords(&mut xs, &mut ys, &mut [])?;
    if xs.into_iter().chain(ys).any(|value| !value.is_finite()) {
        return Err(crate::Issue::new("INVALID_REQUEST", "endpoints cannot be projected").into());
    }
    let allow_unknown = air.as_ref().is_some_and(|m| m.allow_unknown);
    if !allow_unknown && (0..2).any(|i| grid.pixel(xs[i], ys[i]).is_none()) {
        return Err(
            crate::Issue::new("DATA_INSUFFICIENT", "an endpoint is outside DSM coverage").into(),
        );
    }
    // Outward tolerance accounts for floating-point calculations near a cell boundary.
    let r = mission.horizontal_margin_m / dx + 1e-7;
    let mut loader = AreaLoader {
        dsm: &dsm,
        catalog: &catalog,
        utm: &target,
        wgs: &source,
        r,
        allow_unknown,
        max_agl: air.as_ref().map(|air| air.max_agl),
        exclusions: &mission.exclusion_rectangles,
        files: &mut files,
        remaining_cells: MAX_CELLS * 16,
    };
    let padding = mission.search_padding_m / dx + r + 2.0;
    let [a, b] = [[xs[0], ys[0]], [xs[1], ys[1]]];
    let area = match loader.load(a, b, padding, false) {
        Ok(area) => Some(area),
        Err(error) if is_budget_error(error.as_ref()) => None,
        Err(error) => return Err(error),
    };
    let endpoints = if area.is_none() && air.is_some() {
        Some([
            loader.load(a, a, r + 2.0, false)?,
            loader.load(b, b, r + 2.0, false)?,
        ])
    } else {
        None
    };
    let endpoint_area = |i| {
        area.as_ref()
            .or_else(|| endpoints.as_ref().map(|areas| &areas[i]))
            .expect("air planning always loads endpoint footprints")
    };
    let planning_grid = loader.window(a, b, padding).0;
    let mut budget = MAX_CHECKS;
    let endpoint_heights = if let Some(air) = &air {
        let mut heights = [None; 2];
        for (i, p) in [a, b].into_iter().enumerate() {
            // The minimum gap at zero altitude is the negated maximum DSM height.
            let site = endpoint_area(i);
            let surface = Map {
                ground: None,
                ..site.map(0.0, f64::NEG_INFINITY)
            };
            let cell = site.to_cell(p);
            let high = -surface
                .segment(cell, cell, &mut budget)?
                .map_err(Constraint::issue)?;
            heights[i] = air.endpoint_heights[i].or_else(|| {
                high.is_finite()
                    .then(|| (high + mission.clearance_m).next_up())
            });
            if heights[i].is_some_and(|height| {
                !height.is_finite()
                    || height - high < mission.clearance_m && air.endpoint_heights[i].is_some()
            }) {
                let code = if i == 0 {
                    "START_CLEARANCE_INSUFFICIENT"
                } else {
                    "HOVER_CLEARANCE_INSUFFICIENT"
                };
                return Err(
                    crate::Issue::new(code, "Endpoint is below requested DSM clearance").into(),
                );
            }
        }
        let base = heights
            .into_iter()
            .flatten()
            .fold(f64::NEG_INFINITY, f64::max);
        if air.requested_cruise.is_some_and(|height| height < base) {
            return Err(crate::Issue::new(
                "CRUISE_HEIGHT_CONFLICT",
                "Fixed cruise is below an endpoint height",
            )
            .into());
        }
        Some(heights)
    } else {
        None
    };
    let floor = endpoint_heights.map_or(mission.altitude_m, |z| {
        z.into_iter().flatten().fold(f64::NEG_INFINITY, f64::max)
    });
    let initial = air
        .as_ref()
        .and_then(|m| m.requested_cruise)
        .unwrap_or_else(|| mission.altitude_m.max(floor));
    // Explicit cruise is exact. Automatic mode can also try a lower or higher fixed layer.
    let candidates = if air.as_ref().is_some_and(|m| m.requested_cruise.is_none()) {
        vec![initial, floor, initial + 10.0, initial + 20.0]
    } else {
        vec![initial]
    };
    let mut checked = Vec::new();
    let mut search_budget = MAX_CELLS * 16;
    let mut best = None;
    let mut failure: Option<Box<dyn std::error::Error>> = None;
    for altitude in candidates {
        if !altitude.is_finite() || checked.contains(&altitude) {
            continue;
        }
        checked.push(altitude);
        let result = if let Some(area) = &area {
            area.path(
                a,
                b,
                altitude,
                mission.clearance_m,
                &mut budget,
                &mut search_budget,
            )
        } else {
            loader.long_path(a, b, padding, altitude, mission.clearance_m)
        };
        match result {
            Ok((method, points)) => {
                let distance: f64 = points
                    .windows(2)
                    .map(|p| (p[0][0] - p[1][0]).hypot(p[0][1] - p[1][1]))
                    .sum();
                let cost = distance
                    + if floor.is_finite() {
                        altitude - floor
                    } else {
                        (altitude - initial).abs()
                    };
                if best.as_ref().is_none_or(|(old, _, _, _)| cost < *old) {
                    best = Some((cost, altitude, method, points));
                }
            }
            Err(e) => {
                if is_budget_error(e.as_ref()) {
                    if best.is_some() {
                        break;
                    } else {
                        return Err(e);
                    }
                }
                if failure.as_deref().is_none_or(|previous| {
                    previous
                        .downcast_ref::<crate::Issue>()
                        .is_none_or(|issue| issue.code != "DATA_INSUFFICIENT")
                }) {
                    failure = Some(e);
                }
            }
        }
    }
    let (_, altitude, method, points) = best.ok_or_else(|| {
        failure.unwrap_or_else(|| {
            crate::Issue::new("NO_ROUTE_WITHIN_WINDOW", "No cruise candidate").into()
        })
    })?;
    mission.altitude_m = altitude;
    let mut verification = MAX_CHECKS;
    // At endpoint coordinates the lower height controls clearance, and the
    // already-checked cruise height controls maximum AGL.
    if let Some(heights) = endpoint_heights {
        for (i, p) in [a, b].into_iter().enumerate() {
            let site = endpoint_area(i);
            let cell = site.to_cell(p);
            site.map(heights[i].unwrap_or(altitude), mission.clearance_m)
                .segment(cell, cell, &mut verification)?
                .map_err(Constraint::issue)?;
        }
    }
    let waypoints_utm = points;
    let mut minimum = f64::INFINITY;
    for edge in waypoints_utm.windows(2) {
        let [a, b] = [edge[0], edge[1]];
        if let Some(area) = &area {
            minimum =
                minimum.min(area.verify(a, b, altitude, mission.clearance_m, &mut verification)?);
        } else {
            for (start, end) in split(a, b) {
                loader.remaining_cells = MAX_CELLS * 2;
                let mut verification = MAX_CHECKS;
                let small = loader.load(start, end, r + 2.0, true)?;
                minimum = minimum.min(small.verify(
                    start,
                    end,
                    altitude,
                    mission.clearance_m,
                    &mut verification,
                )?);
            }
        }
    }
    for file in files.values() {
        if FileVersion::read(&file.path)? != *file {
            return Err(
                crate::Issue::new("MAP_CHANGED", "a map input changed during planning").into(),
            );
        }
    }
    Ok(Route {
        status: "offline_map_validated",
        method,
        horizontal_epsg: 32650,
        waypoints_utm,
        altitude_m: mission.altitude_m,
        minimum_map_clearance_m: minimum,
        vertical_reference: vertical,
        mission,
        planning_grid,
        map_files: files.into_values().collect(),
        dem_endpoints,
        endpoint_heights: endpoint_heights.map(|z| z.map(|h| h.unwrap_or(altitude))),
    })
}

pub(crate) fn read_vertical(dataset: &gdal::Dataset) -> Result<VerticalReference> {
    use gdal::Metadata;
    let datum = dataset
        .metadata_item("VERTICAL_REFERENCE", "")
        .ok_or_else(|| {
            crate::Issue::new(
                "VERTICAL_REFERENCE_UNKNOWN",
                "Declare the DSM vertical CRS in the GeoTIFF",
            )
        })?;
    Ok(VerticalReference {
        status: "confirmed".into(),
        datum: Some(datum),
        unit: Some("metre".into()),
        evidence: Some("GeoTIFF VERTICAL_REFERENCE".into()),
    })
}

fn require_dem_datum(catalog: &Catalog) -> Result<()> {
    if catalog.vertical_reference().as_deref() != Some("EPSG:4979") {
        return Err(crate::Issue::new(
            "VERTICAL_REFERENCE_MISMATCH",
            "DEM must use WGS 84 ellipsoidal heights",
        )
        .into());
    }
    Ok(())
}

pub(crate) fn web_data_ready(dem: &Path, dsm: &Path) -> Result<()> {
    require_dem_datum(&Catalog::open(dem)?)?;
    if DsmSource::open(dsm)?.vertical()?.0.datum.as_deref() != Some("EPSG:4979") {
        return Err("DSM vertical reference is not EPSG:4979".into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Map<'a> {
    width: usize,
    height: usize,
    layout: &'a Layout,
    r: f64,
    altitude: f64,
    clearance: f64,
    z: &'a [Option<f32>],
    allow_unknown: bool,
    excluded: &'a [bool],
    ground: Option<(&'a [Option<f64>], f64)>,
}

#[derive(Clone, Copy, Debug)]
enum Constraint {
    Unknown,
    Ceiling,
    Blocked,
}

impl Constraint {
    fn issue(self) -> crate::Issue {
        match self {
            Self::Unknown => {
                crate::Issue::new("DATA_INSUFFICIENT", "Corridor touches unobserved cells")
            }
            Self::Ceiling => crate::Issue::new(
                "ALTITUDE_LIMIT_EXCEEDED",
                "Route exceeds verified AGL ceiling",
            ),
            Self::Blocked => crate::Issue::new(
                "NO_ROUTE_WITHIN_WINDOW",
                "Corridor intersects an obstacle or restriction",
            ),
        }
    }
}

impl Map<'_> {
    fn cell(&self, i: usize) -> std::result::Result<f64, Constraint> {
        if self.excluded[i] {
            return Err(Constraint::Blocked);
        }
        let mut unknown = self.z[i].is_none();
        if let Some((ground, limit)) = self.ground {
            if let Some(ground) = ground[i] {
                if self.altitude - ground > limit {
                    return Err(Constraint::Ceiling);
                }
            } else {
                unknown = true;
            }
        }
        let gap = self.z[i].map_or(f64::INFINITY, |z| self.altitude - f64::from(z));
        if self.z[i].is_some() && (!gap.is_finite() || gap < self.clearance) {
            return Err(Constraint::Blocked);
        }
        if unknown && !self.allow_unknown {
            return Err(Constraint::Unknown);
        }
        Ok(gap)
    }

    fn path(
        &self,
        a: Point,
        b: Point,
        budget: &mut usize,
        search_budget: &mut usize,
    ) -> Result<(&'static str, Vec<Point>)> {
        if self.segment(a, b, budget)?.is_ok() {
            return Ok(("direct", vec![a, b]));
        }
        for p in [a, b] {
            self.segment(p, p, budget)?.map_err(Constraint::issue)?;
        }
        let mut route = self.search(a, b, search_budget)?;
        if self.layout.is_compact() {
            route = self.simplify(&route, budget);
        }
        Ok(("grid_astar", route))
    }

    fn simplify(&self, points: &[Point], budget: &mut usize) -> Vec<Point> {
        let allowance = *budget / 4;
        let mut remaining = allowance;
        let mut anchor = 0;
        let mut route = vec![points[0]];
        'route: while anchor + 1 < points.len() {
            let mut next = anchor + 1;
            let mut limit = points.len();
            while next + 1 < limit {
                let far = if next == anchor + 1 && limit == points.len() {
                    limit - 1
                } else {
                    next + (limit - next) / 2
                };
                match self.segment(points[anchor], points[far], &mut remaining) {
                    Ok(Ok(_)) => next = far,
                    Ok(Err(_)) => limit = far,
                    Err(_) => {
                        // Keep the original remaining legs for final verification.
                        route.extend_from_slice(&points[next..]);
                        break 'route;
                    }
                }
            }
            anchor = next;
            route.push(points[anchor]);
        }
        *budget -= allowance - remaining;
        route
    }

    fn segment(
        &self,
        a: Point,
        b: Point,
        budget: &mut usize,
    ) -> Result<std::result::Result<f64, Constraint>> {
        let min = [a[0].min(b[0]) - self.r, a[1].min(b[1]) - self.r];
        let max = [a[0].max(b[0]) + self.r, a[1].max(b[1]) + self.r];
        if min[0] <= 0.0
            || min[1] <= 0.0
            || max[0] >= self.width as f64
            || max[1] >= self.height as f64
        {
            return Ok(Err(Constraint::Unknown));
        }
        let mut gap = f64::INFINITY;
        for j in (min[1].ceil() as usize - 1)..=max[1].floor() as usize {
            let Some(cols) = segment_columns(a, b, self.r, j) else {
                continue;
            };
            for i in cols {
                spend(budget, "corridor validation limit")?;
                if touches(
                    a,
                    b,
                    [i as f64 - self.r, j as f64 - self.r],
                    [i as f64 + 1.0 + self.r, j as f64 + 1.0 + self.r],
                ) {
                    let Some(cell) = self.layout.cell(i, j) else {
                        return Ok(Err(Constraint::Blocked));
                    };
                    match self.cell(cell) {
                        Ok(v) => gap = gap.min(v),
                        Err(e) => return Ok(Err(e)),
                    }
                }
            }
        }
        Ok(Ok(gap))
    }

    // shortcut: four-neighbor grid search can miss narrow passages; revisit if field data warrants it.
    fn search(&self, a: Point, b: Point, budget: &mut usize) -> Result<Vec<Point>> {
        // Prefix counts keep each row of the padded footprint a constant-time check.
        let mut sums = Vec::with_capacity(self.layout.len + self.height);
        for span in &self.layout.rows {
            let mut counts = [0u32; 2];
            sums.push(counts);
            for cell in span.offset..span.offset + span.cols.len() {
                match self.cell(cell) {
                    Err(Constraint::Unknown) => counts[1] += 1,
                    Err(_) => counts[0] += 1,
                    Ok(_) => {}
                }
                sums.push(counts);
            }
        }
        let pad = self.r.ceil() as usize;
        let state = |[x, y]: [usize; 2], budget: &mut usize| -> Result<u8> {
            if pad > x.min(y).min(self.width - 1 - x).min(self.height - 1 - y) {
                return Ok(2);
            }
            let (left, right) = (x - pad, x + pad + 1);
            let mut unknown = false;
            for row in y - pad..=y + pad {
                spend(budget, "A* footprint limit")?;
                let span = &self.layout.rows[row];
                if left < span.cols.start || right > span.cols.end {
                    return Ok(2);
                }
                let offset = span.offset + row;
                let left = offset + left - span.cols.start;
                let right = offset + right - span.cols.start;
                if sums[right][0] > sums[left][0] {
                    return Ok(2);
                }
                unknown |= sums[right][1] > sums[left][1];
            }
            Ok(u8::from(unknown))
        };
        let point = |p: Point| [p[0] as usize, p[1] as usize];
        let start_pos = point(a);
        let end_pos = point(b);
        let end = self
            .layout
            .cell(end_pos[0], end_pos[1])
            .ok_or_else(|| Constraint::Blocked.issue())?;
        let start = self
            .layout
            .cell(start_pos[0], start_pos[1])
            .ok_or_else(|| Constraint::Blocked.issue())?;
        let heuristic = |[x, y]: [usize; 2]| x.abs_diff(end_pos[0]) + y.abs_diff(end_pos[1]);
        let mut distance = vec![usize::MAX; self.layout.len];
        let mut previous = vec![[0, 0]; self.layout.len];
        let mut queue = BinaryHeap::new();
        let mut unknown = false;

        for pos in [start_pos, end_pos] {
            match state(pos, budget)? {
                1 => {
                    return Err(crate::Issue::new(
                        "DATA_INSUFFICIENT",
                        "a padded endpoint cell lacks observations",
                    )
                    .into());
                }
                2 => {
                    return Err(crate::Issue::new(
                        "NO_ROUTE_WITHIN_WINDOW",
                        "a padded endpoint cell intersects a constraint",
                    )
                    .into());
                }
                _ => (),
            }
        }
        distance[start] = 0;
        queue.push(Reverse((
            heuristic(start_pos),
            Reverse(0),
            start_pos,
            start,
        )));
        while let Some(Reverse((_, Reverse(d), [x, y], i))) = queue.pop() {
            spend(budget, "A* queue limit")?;
            if d != distance[i] {
                continue;
            }
            if i == end {
                break;
            }
            for pos in [
                x.checked_sub(1).map(|col| [col, y]),
                Some([x + 1, y]),
                y.checked_sub(1).map(|row| [x, row]),
                Some([x, y + 1]),
            ]
            .into_iter()
            .flatten()
            {
                let Some(j) = self.layout.cell(pos[0], pos[1]) else {
                    continue;
                };
                if d + 1 >= distance[j] {
                    continue;
                }
                match state(pos, budget)? {
                    1 => {
                        unknown = true;
                        continue;
                    }
                    2 => continue,
                    _ => (),
                }
                distance[j] = d + 1;
                previous[j] = [x, y];
                queue.push(Reverse((d + 1 + heuristic(pos), Reverse(d + 1), pos, j)));
            }
        }
        if distance[end] == usize::MAX {
            return Err(if unknown {
                Constraint::Unknown.issue()
            } else {
                Constraint::Blocked.issue()
            }
            .into());
        }
        let center = |[x, y]: [usize; 2]| [x as f64 + 0.5, y as f64 + 0.5];
        let mut reverse = vec![b, center(end_pos)];
        let mut pos = end_pos;
        let mut i = end;
        let mut last = None;
        while i != start {
            let p = previous[i];
            let direction = [p[0] as i64 - pos[0] as i64, p[1] as i64 - pos[1] as i64];
            if last.is_some_and(|v| v != direction) {
                reverse.push(center(pos));
            }
            last = Some(direction);
            pos = p;
            i = self
                .layout
                .cell(pos[0], pos[1])
                .expect("parent was visited");
        }
        reverse.extend([center(start_pos), a]);
        reverse.reverse();
        reverse.dedup();
        Ok(reverse)
    }
}

fn spend(budget: &mut usize, detail: &'static str) -> Result<()> {
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| crate::Issue::new("SEARCH_BUDGET_EXCEEDED", detail))?;
    Ok(())
}

fn touches(a: Point, b: Point, min: Point, max: Point) -> bool {
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for k in 0..2 {
        let d = b[k] - a[k];
        if d == 0.0 {
            if a[k] < min[k] || a[k] > max[k] {
                return false;
            }
        } else {
            let l = (min[k] - a[k]) / d;
            let r = (max[k] - a[k]) / d;
            lo = lo.max(l.min(r));
            hi = hi.min(l.max(r));
            if lo > hi {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_diagonal_checks_the_direct_route_and_can_detour() -> Result<()> {
        use gdal::raster::Buffer;
        use gdal::{Dataset, DatasetOptions, GdalOpenFlags};

        let temp = tempfile::tempdir()?;
        let dem = temp.path().join("dem.tif");
        let dsm = temp.path().join("dsm.tif");
        let [west, north] = [613720.5, 3892870.0];
        crate::test_raster(&dem, 4326, [117.0, 1.0, 0.0, 37.0, 0.0, -1.0], (3, 3), 30.0);
        crate::test_raster(
            &dsm,
            32650,
            [west, 0.5, 0.0, north, 0.0, -0.5],
            (1024, 1024),
            50.0,
        );
        let mut wgs = SpatialRef::from_epsg(4326)?;
        wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let utm = SpatialRef::from_epsg(32650)?;
        let (mut x, mut y) = ([west + 60.0, west + 445.0], [north - 80.0, north - 465.0]);
        CoordTransform::new(&utm, &wgs)?.transform_coords(&mut x, &mut y, &mut [])?;
        let [start, end] = [0, 1].map(|i| LonLat {
            lon_deg: x[i],
            lat_deg: y[i],
        });
        let route = |start, end| {
            plan_air(
                &dem,
                &dsm,
                start,
                end,
                Mission {
                    datum: "EPSG:4979".into(),
                    altitude_m: 90.0,
                    clearance_m: 5.0,
                    horizontal_margin_m: 1.0,
                    search_padding_m: 30.0,
                    exclusion_rectangles: vec![],
                },
                AirMission {
                    endpoint_heights: [Some(90.0); 2],
                    requested_cruise: Some(90.0),
                    max_agl: 120.0,
                    allow_unknown: false,
                },
            )
        };
        let direct = route(start, end)?;
        assert!(direct.planning_grid.width * direct.planning_grid.height > MAX_CELLS);
        assert_eq!(direct.method, "direct");

        let dataset = Dataset::open_ex(
            &dsm,
            DatasetOptions {
                open_flags: GdalOpenFlags::GDAL_OF_UPDATE,
                ..Default::default()
            },
        )?;
        dataset.rasterband(1)?.write(
            (480, 520),
            (48, 48),
            &mut Buffer::new((48, 48), vec![120.0_f32; 48 * 48]),
        )?;
        dataset.close()?;
        let detour = route(end, start)?;
        assert_eq!(detour.method, "grid_astar");
        assert!((3..=20).contains(&detour.waypoints_utm.len()));
        assert!(detour.minimum_map_clearance_m >= 5.0);
        Ok(())
    }

    #[test]
    fn long_route_checks_each_leg_and_can_move_a_blocked_join() -> Result<()> {
        use gdal::raster::Buffer;
        use gdal::{Dataset, DatasetOptions, GdalOpenFlags};

        let temp = tempfile::tempdir()?;
        let dem = temp.path().join("dem.tif");
        let dsm = temp.path().join("dsm.tif");
        let [west, north] = [613720.5, 3892870.0];
        crate::test_raster(&dem, 4326, [117.0, 1.0, 0.0, 37.0, 0.0, -1.0], (3, 3), 30.0);
        crate::test_raster(
            &dsm,
            32650,
            [west, 0.5, 0.0, north, 0.0, -0.5],
            (6000, 256),
            50.0,
        );
        let mut wgs = SpatialRef::from_epsg(4326)?;
        wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let utm = SpatialRef::from_epsg(32650)?;
        let (mut x, mut y) = ([west + 100.0, west + 2600.0], [north - 64.0; 2]);
        CoordTransform::new(&utm, &wgs)?.transform_coords(&mut x, &mut y, &mut [])?;
        let [start, end] = [0, 1].map(|i| LonLat {
            lon_deg: x[i],
            lat_deg: y[i],
        });
        let route = || {
            plan_air(
                &dem,
                &dsm,
                start,
                end,
                Mission {
                    datum: "EPSG:4979".into(),
                    altitude_m: 90.0,
                    clearance_m: 5.0,
                    horizontal_margin_m: 1.0,
                    search_padding_m: 30.0,
                    exclusion_rectangles: vec![],
                },
                AirMission {
                    endpoint_heights: [Some(90.0); 2],
                    requested_cruise: Some(90.0),
                    max_agl: 120.0,
                    allow_unknown: false,
                },
            )
        };
        assert_eq!(route()?.waypoints_utm.len(), 2);

        let update = |height| -> Result<()> {
            let dataset = Dataset::open_ex(
                &dsm,
                DatasetOptions {
                    open_flags: GdalOpenFlags::GDAL_OF_UPDATE,
                    ..Default::default()
                },
            )?;
            // This spans the sixth nominal join, at approximately 1254 m.
            dataset.rasterband(1)?.write(
                (2496, 115),
                (24, 26),
                &mut Buffer::new((24, 26), vec![height; 24 * 26]),
            )?;
            dataset.close()?;
            Ok(())
        };
        update(120.0_f32)?;
        let detour = route()?;
        assert_eq!(detour.method, "segmented");
        assert!((3..=20).contains(&detour.waypoints_utm.len()));
        assert!(detour.minimum_map_clearance_m >= 5.0);
        Ok(())
    }

    #[test]
    fn compatible_cells_still_reject_known_constraints() {
        let map = Map {
            layout: &Layout::rectangle(2, 1),
            width: 2,
            height: 1,
            r: 0.0,
            altitude: 100.0,
            clearance: 1.0,
            z: &[None, Some(100.0)],
            allow_unknown: true,
            excluded: &[false; 2],
            ground: Some((&[Some(40.0), None], 50.0)),
        };
        assert!(matches!(map.cell(0), Err(Constraint::Ceiling)));
        assert!(matches!(map.cell(1), Err(Constraint::Blocked)));
    }

    #[test]
    fn validation_covers_corner_touches_and_margin() {
        let mut z = vec![Some(10.0); 25];
        z[7] = None;
        let mut map = Map {
            layout: &Layout::rectangle(5, 5),
            width: 5,
            height: 5,
            r: 1e-7,
            altitude: 20.0,
            clearance: 5.0,
            z: &z,
            allow_unknown: false,
            excluded: &[false; 25],
            ground: None,
        };
        assert!(
            map.segment([1.5, 1.5], [3.5, 3.5], &mut 100)
                .unwrap()
                .is_err()
        );
        assert!(
            map.segment([1.5, 2.2], [3.5, 2.2], &mut 100)
                .unwrap()
                .is_ok()
        );
        map.r = 0.21;
        assert!(
            map.segment([1.5, 2.2], [3.5, 2.2], &mut 100)
                .unwrap()
                .is_err()
        );
        assert!(map.segment([1.5, 2.2], [3.5, 2.2], &mut 0).is_err());
    }
}
