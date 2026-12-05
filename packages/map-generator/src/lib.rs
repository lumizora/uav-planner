//! Procedural rasters for offline development and tests.

use gdal::raster::{Buffer, RasterCreationOptions};
use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use gdal::{DriverManager, Metadata};
use std::path::Path;
use surface::Surface;
use terrain::Terrain;

mod surface;
mod terrain;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Grid {
    transform: [f64; 6],
    width: usize,
    height: usize,
}

const BBOX: [f64; 4] = [117.418876, 34.393448, 119.20135, 36.213317];
const NODATA: f64 = -9999.0;
const SITE: [f64; 2] = [118.25013, 35.17223];
const LOCAL_RESOLUTION: f64 = 0.5;
const UNKNOWN_ROWS: usize = 48;

pub fn generate(output: &Path, seed: u64, dsm_size_m: u32) -> Result<()> {
    let cells = dsm_size_m
        .checked_mul(2)
        .and_then(|size| i32::try_from(size).ok())
        .filter(|&size| size > 0)
        .ok_or("DSM side length must give a positive GeoTIFF dimension")? as usize;
    if output.symlink_metadata().is_ok() {
        return Err(format!(
            "{} already exists; move or remove it before regenerating",
            output.display()
        )
        .into());
    }
    let parent = output.parent().ok_or("Missing output parent")?;
    std::fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let mut wgs = SpatialRef::from_epsg(4326)?;
    wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let utm = SpatialRef::from_epsg(32650)?;
    let transform = CoordTransform::new(&wgs, &utm)?;
    let [mut x, mut y] = [[SITE[0]], [SITE[1]]];
    transform.transform_coords(&mut x, &mut y, &mut [])?;
    let terrain = Terrain {
        seed,
        site: [x[0], y[0]],
    };
    regional_dem(&staging.path().join("dem.tif"), &terrain, &transform)?;
    local_dsm(&staging.path().join("dsm.tif"), &terrain, cells)?;
    std::fs::rename(staging.path(), output)?;
    Ok(())
}

fn regional_dem(path: &Path, terrain: &Terrain, transform: &CoordTransform) -> Result<()> {
    let [west, south, east, north] = BBOX;
    let size = 1024;
    let grid = Grid {
        transform: [
            west,
            (east - west) / size as f64,
            0.0,
            north,
            0.0,
            (south - north) / size as f64,
        ],
        width: size,
        height: size,
    };
    let mut longitudes = vec![0.0; grid.width];
    let mut latitudes = vec![0.0; grid.width];
    write_raster(path, &grid, 4326, terrain.seed, |row, values| {
        for (col, lon) in longitudes.iter_mut().enumerate() {
            *lon = grid.x(col);
        }
        latitudes.fill(grid.y(row));
        transform.transform_coords(&mut longitudes, &mut latitudes, &mut [])?;
        for ((value, &x), &y) in values.iter_mut().zip(&longitudes).zip(&latitudes) {
            *value = terrain.height(x, y) as f32;
        }
        Ok(())
    })
}

fn local_dsm(path: &Path, terrain: &Terrain, cells: usize) -> Result<()> {
    let [x, y] = terrain.site;
    let resolution = LOCAL_RESOLUTION;
    let half_span = cells as f64 * resolution / 2.0;
    let grid = Grid {
        transform: [
            (x / resolution).round() * resolution - half_span,
            resolution,
            0.0,
            (y / resolution).round() * resolution + half_span,
            0.0,
            -resolution,
        ],
        width: cells,
        height: cells,
    };
    let surface = Surface::new(terrain);
    let unknown_rows = UNKNOWN_ROWS.min(cells / 4);
    write_raster(path, &grid, 32650, terrain.seed, |row, values| {
        if row < unknown_rows {
            values.fill(NODATA as f32);
            return Ok(());
        }
        let y = grid.y(row);
        for (col, value) in values.iter_mut().enumerate() {
            let x = grid.x(col);
            *value = surface.height(x, y, terrain.height(x, y)) as f32;
        }
        Ok(())
    })
}

impl Grid {
    fn x(&self, col: usize) -> f64 {
        self.transform[0] + (col as f64 + 0.5) * self.transform[1]
    }

    fn y(&self, row: usize) -> f64 {
        self.transform[3] + (row as f64 + 0.5) * self.transform[5]
    }
}

fn write_raster(
    path: &Path,
    grid: &Grid,
    epsg: u32,
    seed: u64,
    mut sample_row: impl FnMut(usize, &mut [f32]) -> Result<()>,
) -> Result<()> {
    let options = RasterCreationOptions::from_iter(["TILED=YES", "COMPRESS=DEFLATE"]);
    let mut dataset = DriverManager::get_driver_by_name("GTiff")?
        .create_with_band_type_with_options::<f32, _>(path, grid.width, grid.height, 1, &options)?;
    dataset.set_spatial_ref(&SpatialRef::from_epsg(epsg)?)?;
    dataset.set_geo_transform(&grid.transform)?;
    dataset.set_metadata_item("DATA_SOURCE", "synthetic", "")?;
    dataset.set_metadata_item("SYNTHETIC_SEED", &seed.to_string(), "")?;
    dataset.set_metadata_item("VERTICAL_REFERENCE", "EPSG:4979", "")?;
    let mut band = dataset.rasterband(1)?;
    band.set_no_data_value(Some(NODATA))?;
    let mut row_buffer = Buffer::new((grid.width, 1), vec![0.0; grid.width]);
    for row in 0..grid.height {
        sample_row(row, row_buffer.data_mut())?;
        band.write((0, row as isize), (grid.width, 1), &mut row_buffer)?;
    }
    dataset.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdal::Dataset;

    #[test]
    fn output_repeats_with_seed_and_ground_matches_the_local_scene() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let seed = 20261204;
        generate(&first, seed, 512)?;
        generate(&second, seed, 512)?;

        let dem = Dataset::open(first.join("dem.tif"))?;
        let dsm = Dataset::open(first.join("dsm.tif"))?;
        let cells = 1024;
        assert_eq!(dsm.raster_size(), (cells, cells));
        for (name, dataset, epsg) in [("dem.tif", &dem, 4326), ("dsm.tif", &dsm, 32650)] {
            let other = Dataset::open(second.join(name))?;
            assert_eq!(dataset.geo_transform()?, other.geo_transform()?);
            assert_eq!(dataset.spatial_ref()?.auth_code()?, epsg);
            assert_eq!(
                dataset.metadata_item("VERTICAL_REFERENCE", "").as_deref(),
                Some("EPSG:4979")
            );
            let band = dataset.rasterband(1)?;
            assert_eq!(band.no_data_value(), Some(NODATA));
            assert_eq!(
                band.read_band_as::<f32>()?.data(),
                other.rasterband(1)?.read_band_as::<f32>()?.data()
            );
        }
        let mut wgs = dem.spatial_ref()?;
        wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let utm = dsm.spatial_ref()?;
        let to_utm = CoordTransform::new(&wgs, &utm)?;
        let to_wgs = CoordTransform::new(&utm, &wgs)?;
        let [mut x, mut y] = [[SITE[0]], [SITE[1]]];
        to_utm.transform_coords(&mut x, &mut y, &mut [])?;
        let terrain = Terrain {
            seed,
            site: [x[0], y[0]],
        };
        let different = Terrain {
            seed: seed + 1,
            site: terrain.site,
        };
        assert_ne!(terrain.height(x[0], y[0]), different.height(x[0], y[0]));
        let [west, dx, _, north, _, dy] = dem.geo_transform()?;
        let [site_west, step_x, _, site_north, _, step_y] = dsm.geo_transform()?;
        assert_eq!((step_x, step_y), (0.5, -0.5));
        let ground = dem.rasterband(1)?.read_band_as::<f32>()?;
        let top = dsm.rasterband(1)?.read_band_as::<f32>()?;
        assert!(
            top.data()[..cells * UNKNOWN_ROWS]
                .iter()
                .all(|z| *z == NODATA as f32)
        );
        let mut largest_delta = 0.0_f64;
        for row in (UNKNOWN_ROWS..cells).step_by(32) {
            for col in (0..cells).step_by(32) {
                let x = site_west + (col as f64 + 0.5) * step_x;
                let y = site_north + (row as f64 + 0.5) * step_y;
                let base = terrain.height(x, y);
                assert!(top.data()[row * cells + col] >= base as f32);
                let (mut lon, mut lat) = ([x], [y]);
                to_wgs.transform_coords(&mut lon, &mut lat, &mut [])?;
                let col = ((lon[0] - west) / dx).floor() as usize;
                let row = ((lat[0] - north) / dy).floor() as usize;
                let sampled = f64::from(ground.data()[row * ground.width() + col]);
                largest_delta = largest_delta.max((sampled - base).abs());
            }
        }
        assert!(
            largest_delta < 2.0,
            "local ground sampling differs by {largest_delta} m"
        );
        Ok(())
    }
}
