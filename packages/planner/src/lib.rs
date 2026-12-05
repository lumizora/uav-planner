use gdal::raster::{GdalDataType, RasterBand};
use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use gdal::vector::{Feature, Geometry, LayerAccess, LayerOptions, OGRFieldType};
use gdal::{Dataset, DriverManager, Metadata};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::path::{Path, PathBuf};

mod coverage;
mod dsm;
pub use dsm::publish_dsm_catalog;
pub mod planner;
pub mod web;

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;
#[derive(Debug)]
pub(crate) struct Issue {
    pub code: &'static str,
    message: String,
}
impl Issue {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl Error for Issue {}

const RESULT_BUDGET: usize = 32 * 1024 * 1024;
const BLOCK_BUDGET: usize = 4 * 1024 * 1024;
const TILE_BUDGET: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grid {
    pub transform: [f64; 6],
    pub width: usize,
    pub height: usize,
}

impl Grid {
    fn read(dataset: &Dataset, epsg: u32) -> Result<Self> {
        let grid = Self {
            transform: dataset.geo_transform()?,
            width: dataset.raster_size().0,
            height: dataset.raster_size().1,
        };
        let [_, dx, rx, _, ry, dy] = grid.transform;
        let mut actual = dataset.spatial_ref()?;
        let mut expected = SpatialRef::from_epsg(epsg)?;
        actual.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        expected.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        if actual != expected
            || !grid.transform.iter().all(|v| v.is_finite())
            || !grid.bounds().iter().all(|v| v.is_finite())
            || dx <= 0.0
            || dy >= 0.0
            || rx != 0.0
            || ry != 0.0
            || grid.width == 0
            || grid.height == 0
            || dataset.raster_count() != 1
        {
            return Err(format!("expected a north-up, single-band EPSG:{epsg} grid").into());
        }
        let band = dataset.rasterband(1)?;
        if band.band_type() == GdalDataType::Unknown {
            return Err("unsupported raster data type".into());
        }
        check_block(&band)?;
        if !band.mask_flags()?.is_all_valid() {
            check_block(&band.open_mask_band()?)?;
        }
        Ok(grid)
    }

    fn bounds(self) -> [f64; 4] {
        self.window_bounds(Window {
            col: 0,
            row: 0,
            width: self.width,
            height: self.height,
        })
    }

    fn window_bounds(self, w: Window) -> [f64; 4] {
        let [x, dx, _, y, _, dy] = self.transform;
        [
            x + w.col as f64 * dx,
            y + (w.row + w.height) as f64 * dy,
            x + (w.col + w.width) as f64 * dx,
            y + w.row as f64 * dy,
        ]
    }

    fn pixel(self, lon: f64, lat: f64) -> Option<(usize, usize)> {
        let [west, south, east, north] = self.bounds();
        if !(west <= lon && lon < east && south < lat && lat <= north) {
            return None;
        }
        // The world-coordinate check has already excluded exterior points.
        let col = (((lon - west) / self.transform[1]).floor() as usize).min(self.width - 1);
        let row = (((lat - north) / self.transform[5]).floor() as usize).min(self.height - 1);
        Some((col, row))
    }
}

fn check_block(band: &RasterBand<'_>) -> Result<()> {
    let (width, height) = band.block_size();
    if width
        .saturating_mul(height)
        .saturating_mul(band.band_type().bytes() as usize)
        > BLOCK_BUDGET
    {
        return Err("RESOURCE_LIMIT_EXCEEDED: source block exceeds 4 MiB; retile offline".into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Window {
    pub col: usize,
    pub row: usize,
    pub width: usize,
    pub height: usize,
}

impl Window {
    fn len(self) -> Result<usize> {
        match self.width.checked_mul(self.height) {
            Some(n) if n > 0 && n <= RESULT_BUDGET / size_of::<Option<f64>>() => Ok(n),
            _ => Err("RESOURCE_LIMIT_EXCEEDED: window is empty or exceeds 32 MiB".into()),
        }
    }
}

#[derive(Clone, Debug)]
struct Tile {
    id: i64,
    path: PathBuf,
    grid: Grid,
    col: usize,
    row: usize,
}

fn field(feature: &Feature<'_>, name: &str) -> Result<String> {
    feature
        .field_as_string(feature.field_index(name)?)?
        .ok_or_else(|| format!("missing index field {name}").into())
}

fn tile(feature: &Feature<'_>) -> Result<Tile> {
    let id = feature.fid().ok_or("missing tile id")? as i64;
    let origin: [usize; 2] = serde_json::from_str(&field(feature, "origin")?)?;
    Ok(Tile {
        id,
        path: PathBuf::from(field(feature, "path")?),
        grid: serde_json::from_str(&field(feature, "grid")?)?,
        col: origin[0],
        row: origin[1],
    })
}

fn rect_wkt([w, s, e, n]: [f64; 4]) -> String {
    format!("POLYGON (({w} {s}, {e} {s}, {e} {n}, {w} {n}, {w} {s}))")
}

fn offset(value: f64) -> Result<i64> {
    if !value.is_finite()
        || (value - value.round()).abs() > 1e-6
        || value.abs() > i64::MAX as f64 / 2.0
    {
        return Err("INVALID_DEM: tiles are not aligned to a common pixel lattice".into());
    }
    Ok(value.round() as i64)
}

pub fn publish_catalog(output: &Path, inputs: Vec<PathBuf>) -> Result<()> {
    publish_raster_catalog(output, inputs, "dem", 4326)
}

fn publish_raster_catalog(
    output: &Path,
    mut inputs: Vec<PathBuf>,
    name: &str,
    epsg: u32,
) -> Result<()> {
    let is_dsm = name == "dsm";
    if inputs.is_empty() {
        return Err("supply at least one raster asset".into());
    }
    for path in &mut inputs {
        *path = path.canonicalize()?;
    }
    inputs.sort();
    inputs.dedup();
    if output
        .canonicalize()
        .ok()
        .is_some_and(|existing| inputs.contains(&existing))
    {
        return Err("output index must differ from the source GeoTIFFs".into());
    }
    if output.extension().and_then(|v| v.to_str()) != Some("gpkg") {
        return Err("index output must have a .gpkg extension".into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = tempfile::tempdir_in(parent)?;
    let unpublished = staging.path().join("catalog.gpkg");
    let mut dataset =
        DriverManager::get_driver_by_name("GPKG")?.create_vector_only(&unpublished)?;
    let reference = SpatialRef::from_epsg(epsg)?;
    let layer = dataset.create_layer(LayerOptions {
        name,
        srs: Some(&reference),
        ty: gdal::vector::OGRwkbGeometryType::wkbPolygon,
        ..Default::default()
    })?;
    layer.create_defn_fields(&[
        ("path", OGRFieldType::OFTString),
        ("grid", OGRFieldType::OFTString),
        ("origin", OGRFieldType::OFTString),
    ])?;

    let mut west = f64::INFINITY;
    let mut north = f64::NEG_INFINITY;
    let mut grids = Vec::with_capacity(inputs.len());
    let mut vertical = None;
    let mut dem_datum = None;
    let [mut east, mut south] = [f64::NEG_INFINITY, f64::INFINITY];
    for path in inputs {
        let ds = Dataset::open(&path)?;
        if ds.driver().short_name() != "GTiff" {
            return Err("INVALID_DEM: GeoTIFF required".into());
        }
        let grid = Grid::read(&ds, epsg)?;
        if is_dsm {
            let tile_vertical = dsm::validate_tile(&ds, grid)?;
            if vertical
                .as_ref()
                .is_some_and(|prior: &planner::VerticalReference| {
                    prior.datum != tile_vertical.datum
                })
            {
                return Err("INVALID_DSM: mixed vertical references".into());
            }
            vertical.get_or_insert(tile_vertical);
            let [_, s, e, _] = grid.bounds();
            east = east.max(e);
            south = south.min(s);
        } else {
            let datum = ds.metadata_item("VERTICAL_REFERENCE", "");
            if dem_datum.as_ref().is_some_and(|prior| *prior != datum) {
                return Err("INVALID_DEM: mixed vertical reference metadata".into());
            }
            dem_datum = Some(datum);
        }
        west = west.min(grid.transform[0]);
        north = north.max(grid.transform[3]);
        grids.push((path, grid));
    }
    let dx = grids[0].1.transform[1];
    let dy = grids[0].1.transform[5];

    // A narrow spatial filter checks already inserted candidates, not every preceding tile.
    let mut layer = layer;
    for (path, grid) in grids {
        let [x, tile_dx, _, y, _, tile_dy] = grid.transform;
        if (tile_dx / dx - 1.0).abs() > 1e-10 || (tile_dy / dy - 1.0).abs() > 1e-10 {
            return Err("INVALID_DEM: tile resolutions differ".into());
        }
        let col = usize::try_from(offset((x - west) / dx)?)?;
        let row = usize::try_from(offset((y - north) / dy)?)?;
        if is_dsm && (x != west + col as f64 * dx || y != north + row as f64 * dy) {
            return Err("INVALID_DSM: tile origin must lie exactly on the common lattice".into());
        }
        let [w, s, e, n] = grid.bounds();
        layer.set_spatial_filter_rect(w - dx, s + dy, e + dx, n - dy);
        for feature in layer.features() {
            let prior = tile(&feature)?;
            let shared_cols = (col + grid.width)
                .min(prior.col + prior.grid.width)
                .saturating_sub(col.max(prior.col));
            let shared_rows = (row + grid.height)
                .min(prior.row + prior.grid.height)
                .saturating_sub(row.max(prior.row));
            let allowed_overlap = usize::from(!is_dsm);
            if shared_cols > allowed_overlap && shared_rows > allowed_overlap {
                return Err(format!(
                    "INVALID_RASTER: overlapping {name} tiles: {} and {}",
                    path.display(),
                    prior.path.display()
                )
                .into());
            }
        }
        layer.clear_spatial_filter();
        let f = layer.defn();
        let mut feature = Feature::new(f)?;
        feature.set_geometry(Geometry::from_wkt(&rect_wkt(grid.bounds()))?)?;
        feature.set_field_string(
            f.field_index("path")?,
            path.to_str().ok_or("asset path is not UTF-8")?,
        )?;
        feature.set_field_string(f.field_index("grid")?, &serde_json::to_string(&grid)?)?;
        feature.set_field_string(
            f.field_index("origin")?,
            &serde_json::to_string(&[col, row])?,
        )?;
        feature.create(&layer)?;
    }
    if let Some(vertical) = vertical {
        let grid = Grid {
            transform: [west, dx, 0.0, north, 0.0, dy],
            width: usize::try_from(offset((east - west) / dx)?)?,
            height: usize::try_from(offset((south - north) / dy)?)?,
        };
        let manifest = dsm::Manifest { grid, vertical };
        dataset.set_metadata_item("UAV_DSM", &serde_json::to_string(&manifest)?, "")?;
    }
    if let Some(Some(datum)) = dem_datum {
        dataset.set_metadata_item("VERTICAL_REFERENCE", &datum, "")?;
    }
    dataset.close()?;
    std::fs::File::open(&unpublished)?.sync_all()?;
    std::fs::rename(unpublished, output)?;
    Ok(())
}

fn intersecting(
    index: &Dataset,
    layer_name: &str,
    [west, south, east, north]: [f64; 4],
) -> Result<Vec<Tile>> {
    let mut layer = index.layer_by_name(layer_name)?;
    layer.set_spatial_filter_rect(west, south, east, north);
    layer
        .features()
        .take(TILE_BUDGET + 1)
        .map(|feature| tile(&feature))
        .collect::<Result<Vec<_>>>()
        .and_then(|tiles| {
            if tiles.len() > TILE_BUDGET {
                Err(Issue::new("SEARCH_BUDGET_EXCEEDED", "too many intersecting tiles").into())
            } else {
                Ok(tiles)
            }
        })
}

pub struct Catalog {
    index: Dataset,
    single: Option<Tile>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct LonLat {
    pub lon_deg: f64,
    pub lat_deg: f64,
}

impl LonLat {
    fn check(self) -> Result<()> {
        if !(-180.0..=180.0).contains(&self.lon_deg) || !(-90.0..=90.0).contains(&self.lat_deg) {
            return Err("INVALID_COORDINATE: expected finite WGS 84 longitude and latitude".into());
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct Sample {
    pub coordinate: LonLat,
    pub tile_id: i64,
    pub row: usize,
    pub col: usize,
    pub elevation_m: f64,
}

#[derive(Serialize)]
pub struct ElevationWindow {
    pub grid: Grid,
    pub vertical_reference: Option<String>,
    pub values_m: Vec<Option<f64>>,
}

impl Catalog {
    pub fn open(path: &Path) -> Result<Self> {
        let index = Dataset::open(path).map_err(|e| format!("INVALID_DEM: {e}"))?;
        let single = if index.driver().short_name() == "GTiff" {
            Some(Tile {
                id: 1,
                path: path.canonicalize()?,
                grid: Grid::read(&index, 4326)?,
                col: 0,
                row: 0,
            })
        } else {
            index.layer_by_name("dem")?;
            None
        };
        Ok(Self { index, single })
    }

    pub fn vertical_reference(&self) -> Option<String> {
        self.index.metadata_item("VERTICAL_REFERENCE", "")
    }

    fn intersecting(&self, [west, south, east, north]: [f64; 4]) -> Result<Vec<Tile>> {
        if let Some(tile) = &self.single {
            let [w, s, e, n] = tile.grid.bounds();
            return Ok((w <= east && west <= e && s <= north && south <= n)
                .then(|| tile.clone())
                .into_iter()
                .collect());
        }
        intersecting(&self.index, "dem", [west, south, east, north])
    }

    fn locate(&self, coordinate: LonLat) -> Result<Option<(Tile, usize, usize)>> {
        let LonLat { lon_deg, lat_deg } = coordinate;
        Ok(self
            .intersecting([lon_deg, lat_deg, lon_deg, lat_deg])?
            .into_iter()
            .filter_map(|tile| {
                tile.grid
                    .pixel(lon_deg, lat_deg)
                    .map(|(col, row)| (tile, col, row))
            })
            .min_by_key(|(tile, _, _)| tile.id))
    }

    pub(crate) fn ground_for_grid(
        &self,
        grid: Grid,
        utm: &SpatialRef,
        wgs: &SpatialRef,
    ) -> Result<(Vec<Option<f64>>, Vec<FileVersion>)> {
        let transform = CoordTransform::new(utm, wgs)?;
        let mut tiles = self.intersecting(transform.transform_bounds(&grid.bounds(), 21)?)?;
        // Shared DEM edges use the same tile precedence as endpoint sampling.
        tiles.sort_unstable_by_key(|tile| std::cmp::Reverse(tile.id));
        let [west, dx, _, north, _, dy] = grid.transform;
        let mut lon = Vec::with_capacity(grid.width * grid.height);
        let mut lat = Vec::with_capacity(lon.capacity());
        for row in 0..grid.height {
            for col in 0..grid.width {
                lon.push(west + (col as f64 + 0.5) * dx);
                lat.push(north + (row as f64 + 0.5) * dy);
            }
        }
        transform.transform_coords(&mut lon, &mut lat, &mut [])?;
        let mut ground = vec![None; lon.len()];
        let mut files = Vec::new();
        const BLOCK: usize = 128;
        for tile in tiles {
            let mut reads = std::collections::BTreeMap::<_, Vec<_>>::new();
            for (i, (&lon, &lat)) in lon.iter().zip(&lat).enumerate() {
                if let Some((col, row)) = tile.grid.pixel(lon, lat) {
                    reads
                        .entry((col / BLOCK * BLOCK, row / BLOCK * BLOCK))
                        .or_default()
                        .push((i, col, row));
                }
            }
            if reads.is_empty() {
                continue;
            }
            files.push(FileVersion::read(&tile.path)?);
            let dataset = open_tile(&tile)?;
            if dataset.metadata_item("VERTICAL_REFERENCE", "").as_deref() != Some("EPSG:4979") {
                return Err(Issue::new(
                    "VERTICAL_REFERENCE_MISMATCH",
                    "DEM tile must use WGS 84 ellipsoidal heights",
                )
                .into());
            }
            let band = dataset.rasterband(1)?;
            for ((col, row), samples) in reads {
                let width = (tile.grid.width - col).min(BLOCK);
                let height = (tile.grid.height - row).min(BLOCK);
                let values = read_dem(
                    &band,
                    Window {
                        col,
                        row,
                        width,
                        height,
                    },
                )?;
                for (i, x, y) in samples {
                    ground[i] = values[(y - row) * width + x - col];
                }
            }
        }
        Ok((ground, files))
    }

    pub fn endpoints(&self, start: LonLat, end: LonLat) -> Result<[Sample; 2]> {
        start.check()?;
        end.check()?;
        let first = self.locate(start)?;
        let second = self.locate(end)?;
        let (first, second) = match (first, second) {
            (Some(first), Some(second)) => (first, second),
            (None, None) => {
                return Err(Issue::new(
                    "ENDPOINT_OUTSIDE_DEM",
                    format!("start={start:?}, end={end:?}"),
                )
                .into());
            }
            (None, _) => {
                return Err(Issue::new("ENDPOINT_OUTSIDE_DEM", format!("start={start:?}")).into());
            }
            (_, None) => {
                return Err(Issue::new("ENDPOINT_OUTSIDE_DEM", format!("end={end:?}")).into());
            }
        };
        Ok([sample(first, start, "start")?, sample(second, end, "end")?])
    }

    pub fn window(&self, top_left: LonLat, width: usize, height: usize) -> Result<ElevationWindow> {
        top_left.check()?;
        let w = Window {
            col: 0,
            row: 0,
            width,
            height,
        };
        let len = w.len()?;
        let (anchor, col, row) = self
            .locate(top_left)?
            .ok_or("ENDPOINT_OUTSIDE_DEM: window origin")?;
        let [x, dx, rx, y, ry, dy] = anchor.grid.transform;
        let grid = Grid {
            transform: [x + col as f64 * dx, dx, rx, y + row as f64 * dy, ry, dy],
            width,
            height,
        };
        let mut output = vec![None; len];
        let mut matches = self.intersecting(grid.bounds())?;
        matches.sort_unstable_by_key(|tile| std::cmp::Reverse(tile.id));
        let first_col = anchor.col + col;
        let first_row = anchor.row + row;
        for tile in matches {
            let col = first_col.max(tile.col);
            let row = first_row.max(tile.row);
            let right = (first_col + width).min(tile.col + tile.grid.width);
            let bottom = (first_row + height).min(tile.row + tile.grid.height);
            if right <= col || bottom <= row {
                continue;
            }
            let dataset = open_tile(&tile)?;
            let band = dataset.rasterband(1)?;
            // Keep read scratch buffers bounded even for a maximal result window.
            for y in (row..bottom).step_by(256) {
                for x in (col..right).step_by(256) {
                    let read = Window {
                        col: x - tile.col,
                        row: y - tile.row,
                        width: (right - x).min(256),
                        height: (bottom - y).min(256),
                    };
                    let values = read_dem(&band, read)?;
                    for (i, chunk) in values.chunks_exact(read.width).enumerate() {
                        let from = (y + i - first_row) * width + x - first_col;
                        output[from..from + read.width].copy_from_slice(chunk);
                    }
                }
            }
        }
        Ok(ElevationWindow {
            grid,
            vertical_reference: self.vertical_reference(),
            values_m: output,
        })
    }
}

fn open_tile(tile: &Tile) -> Result<Dataset> {
    let ds = Dataset::open(&tile.path)
        .map_err(|e| format!("DEM_READ_ERROR: {}: {e}", tile.path.display()))?;
    if Grid::read(&ds, 4326)? != tile.grid {
        return Err(format!(
            "INVALID_DEM: grid changed since indexing {}",
            tile.path.display()
        )
        .into());
    }
    Ok(ds)
}

fn sample(
    (tile, col, row): (Tile, usize, usize),
    coordinate: LonLat,
    name: &str,
) -> Result<Sample> {
    let ds = open_tile(&tile)?;
    let band = ds.rasterband(1)?;
    let elevation_m = read_dem(
        &band,
        Window {
            col,
            row,
            width: 1,
            height: 1,
        },
    )?[0]
        .ok_or_else(|| Issue::new("ENDPOINT_DEM_NODATA", format!("{name}={coordinate:?}")))?;
    Ok(Sample {
        coordinate,
        tile_id: tile.id,
        row,
        col,
        elevation_m,
    })
}

fn read_dem(band: &RasterBand<'_>, window: Window) -> Result<Vec<Option<f64>>> {
    let size = (window.width, window.height);
    let origin = (window.col as isize, window.row as isize);
    let data = band
        .read_as::<f64>(origin, size, size, None)
        .map_err(|e| format!("DEM_READ_ERROR: {e}"))?;
    let mask = if band.mask_flags()?.is_all_valid() {
        None
    } else {
        Some(
            band.open_mask_band()?
                .read_as::<u8>(origin, size, size, None)
                .map_err(|e| format!("DEM_READ_ERROR: {e}"))?,
        )
    };
    let nodata = band.no_data_value();
    Ok(data
        .data()
        .iter()
        .copied()
        .enumerate()
        .map(|(i, z)| {
            (z.is_finite()
                && z != -9999.0
                && Some(z) != nodata
                && mask.as_ref().is_none_or(|m| m.data()[i] != 0))
            .then_some(z)
        })
        .collect())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScanSummary {
    pub tiles_completed: u64,
    pub tiles_resumed: u64,
    pub measured_cells: u64,
    pub unknown_cells: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FileVersion {
    path: PathBuf,
    bytes: u64,
    modified: std::time::SystemTime,
    inode: u64,
    device: u64,
}

impl FileVersion {
    fn read(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let path = path.canonicalize()?;
        let metadata = path.metadata()?;
        Ok(Self {
            path,
            bytes: metadata.len(),
            modified: metadata.modified()?,
            inode: metadata.ino(),
            device: metadata.dev(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct TileScan {
    asset: FileVersion,
    measured_cells: u64,
    unknown_cells: u64,
}

pub fn scan_dem(index: &Path, progress: &Path) -> Result<ScanSummary> {
    use std::io::Write;
    let version = FileVersion::read(index)?;
    let catalog = Catalog::open(index)?;
    if version != FileVersion::read(index)? {
        return Err("INVALID_DEM: index changed while opening; retry the scan".into());
    }
    std::fs::create_dir_all(progress)?;
    let version_file = progress.join("catalog.json");
    if !version_file.exists() {
        let mut tmp = tempfile::NamedTempFile::new_in(progress)?;
        serde_json::to_writer(&mut tmp, &version)?;
        tmp.flush()?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&version_file) {
            Ok(_) => {}
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let saved: FileVersion = serde_json::from_reader(std::fs::File::open(&version_file)?)?;
    if saved != version {
        return Err("INVALID_DEM: scan checkpoint belongs to a different index version".into());
    }

    let mut summary = ScanSummary {
        tiles_completed: 0,
        tiles_resumed: 0,
        measured_cells: 0,
        unknown_cells: 0,
    };
    let mut layer = catalog.index.layer_by_name("dem")?;
    for feature in layer.features() {
        let tile = tile(&feature)?;
        let checkpoint = progress.join(format!("{}.json", tile.id));
        let asset = FileVersion::read(&tile.path)
            .map_err(|e| format!("DEM_READ_ERROR: {}: {e}", tile.path.display()))?;
        let report = if checkpoint.exists() {
            let record: TileScan = serde_json::from_reader(std::fs::File::open(&checkpoint)?)?;
            if record.asset != asset {
                return Err(format!(
                    "INVALID_DEM: scan checkpoint asset changed: {}",
                    tile.path.display()
                )
                .into());
            }
            summary.tiles_resumed += 1;
            record
        } else {
            let dataset = open_tile(&tile)?;
            let band = dataset.rasterband(1)?;
            let (block_width, block_height) = band.block_size();
            let mut measured_cells = 0;
            let mut unknown_cells = 0;
            for row in (0..tile.grid.height).step_by(block_height) {
                for col in (0..tile.grid.width).step_by(block_width) {
                    let read = Window {
                        col,
                        row,
                        width: (tile.grid.width - col).min(block_width),
                        height: (tile.grid.height - row).min(block_height),
                    };
                    let values = read_dem(&band, read)?;
                    let valid = values.iter().filter(|value| value.is_some()).count() as u64;
                    measured_cells += valid;
                    unknown_cells += values.len() as u64 - valid;
                }
            }
            if FileVersion::read(&tile.path)? != asset {
                return Err("INVALID_DEM: raster changed while scanning".into());
            }
            let record = TileScan {
                asset,
                measured_cells,
                unknown_cells,
            };
            let mut tmp = tempfile::NamedTempFile::new_in(progress)?;
            serde_json::to_writer(&mut tmp, &record)?;
            tmp.flush()?;
            tmp.as_file().sync_all()?;
            tmp.persist(&checkpoint)?;
            record
        };
        summary.tiles_completed += 1;
        summary.measured_cells = summary
            .measured_cells
            .checked_add(report.measured_cells)
            .ok_or("measured count overflow")?;
        summary.unknown_cells = summary
            .unknown_cells
            .checked_add(report.unknown_cells)
            .ok_or("unknown count overflow")?;
    }
    Ok(summary)
}

fn read_dsm_tile(elevation: &Dataset, window: Window) -> Result<Vec<Option<f32>>> {
    Ok(read_dem(&dsm_band(elevation)?, window)?
        .into_iter()
        .map(|value| value.map(|z| z as f32))
        .collect())
}

fn dsm_band(elevation: &Dataset) -> Result<RasterBand<'_>> {
    let band = elevation.rasterband(1)?;
    if band.band_type() != GdalDataType::Float32
        || band.scale().unwrap_or(1.0) != 1.0
        || band.offset().unwrap_or(0.0) != 0.0
    {
        return Err("INVALID_DSM: expected unscaled Float32 elevation".into());
    }
    Ok(band)
}

#[cfg(test)]
fn test_raster(path: &Path, epsg: u32, transform: [f64; 6], size: (usize, usize), height: f64) {
    let mut dataset = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type::<f32, _>(path, size.0, size.1, 1)
        .unwrap();
    dataset
        .set_spatial_ref(&SpatialRef::from_epsg(epsg).unwrap())
        .unwrap();
    dataset.set_geo_transform(&transform).unwrap();
    dataset
        .set_metadata_item("VERTICAL_REFERENCE", "EPSG:4979", "")
        .unwrap();
    let mut band = dataset.rasterband(1).unwrap();
    band.set_no_data_value(Some(-9999.0)).unwrap();
    band.fill(height, None).unwrap();
    dataset.close().unwrap();
}
