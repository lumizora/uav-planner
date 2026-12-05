use super::{
    Dataset, FileVersion, Grid, Metadata, Result, Tile, Window, dsm_band, intersecting,
    planner::{VerticalReference, read_vertical},
    publish_raster_catalog, read_dsm_tile,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize)]
pub(crate) struct Manifest {
    pub grid: Grid,
    pub vertical: VerticalReference,
}

pub fn publish_dsm_catalog(output: &Path, root: &Path) -> Result<()> {
    let tiles = if root.is_file() {
        vec![root.to_path_buf()]
    } else if root.join("DSM.tif").try_exists()? {
        vec![root.join("DSM.tif")]
    } else {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(root)? {
            let path = entry?.path();
            if path.is_dir() {
                paths.push(path.join("DSM.tif"));
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tif"))
            {
                paths.push(path);
            }
        }
        paths
    };
    publish_raster_catalog(output, tiles, "dsm", 32650)
}

pub(crate) fn validate_tile(dataset: &Dataset, grid: Grid) -> Result<VerticalReference> {
    if grid.transform[1] != 0.5 || grid.transform[5] != -0.5 {
        return Err("INVALID_DSM: expected 0.5 m tiles".into());
    }
    dsm_band(dataset)?;
    read_vertical(dataset)
}

pub(crate) struct DsmSource {
    path: PathBuf,
    pub grid: Grid,
    indexed: Option<(Dataset, Manifest, FileVersion)>,
}

pub(crate) struct Selection {
    pub source_z: Vec<Option<f32>>,
    pub files: Vec<FileVersion>,
}

impl DsmSource {
    pub fn open(path: &Path) -> Result<Self> {
        let path = if path.is_dir() {
            path.join("DSM.tif")
        } else {
            path.to_path_buf()
        };
        let version = FileVersion::read(&path)?;
        let path = version.path.clone();
        let index = Dataset::open(&path)?;
        if index.driver().short_name() == "GTiff" {
            let grid = Grid::read(&index, 32650)?;
            validate_tile(&index, grid)?;
            return Ok(Self {
                path,
                grid,
                indexed: None,
            });
        }
        let manifest: Manifest = serde_json::from_str(
            &index
                .metadata_item("UAV_DSM", "")
                .ok_or("Not a DSM index")?,
        )?;
        Ok(Self {
            path,
            grid: manifest.grid,
            indexed: Some((index, manifest, version)),
        })
    }

    pub(crate) fn tile_index(&self) -> Option<&Dataset> {
        self.indexed.as_ref().map(|(dataset, _, _)| dataset)
    }

    pub fn vertical(&self) -> Result<(VerticalReference, FileVersion)> {
        if let Some((_, manifest, version)) = &self.indexed {
            return Ok((manifest.vertical.clone(), version.clone()));
        }
        let version = FileVersion::read(&self.path)?;
        Ok((read_vertical(&Dataset::open(&version.path)?)?, version))
    }

    pub fn read(&self, window: Window) -> Result<Selection> {
        let len = window.len()?;
        let right = window
            .col
            .checked_add(window.width)
            .filter(|&v| v <= self.grid.width)
            .ok_or("INVALID_DSM_WINDOW")?;
        let bottom = window
            .row
            .checked_add(window.height)
            .filter(|&v| v <= self.grid.height)
            .ok_or("INVALID_DSM_WINDOW")?;
        let bounds = self.grid.window_bounds(window);
        let mut result = Selection {
            source_z: vec![None; len],
            files: vec![],
        };
        let tiles = if let Some((index, _, _)) = &self.indexed {
            intersecting(index, "dsm", bounds)?
        } else {
            vec![Tile {
                id: 0,
                path: self.path.clone(),
                grid: self.grid,
                col: 0,
                row: 0,
            }]
        };
        for tile in tiles {
            let col = tile.col.max(window.col);
            let row = tile.row.max(window.row);
            let r = right.min(
                tile.col
                    .checked_add(tile.grid.width)
                    .ok_or("Invalid DSM tile bounds")?,
            );
            let b = bottom.min(
                tile.row
                    .checked_add(tile.grid.height)
                    .ok_or("Invalid DSM tile bounds")?,
            );
            if col >= r || row >= b {
                continue;
            }
            let piece = Window {
                col: col - tile.col,
                row: row - tile.row,
                width: r - col,
                height: b - row,
            };
            let elevation_version = FileVersion::read(&tile.path)?;
            let elevation = Dataset::open(&elevation_version.path)?;
            if Grid::read(&elevation, 32650)? != tile.grid {
                return Err("INVALID_DSM: tile grid changed".into());
            }
            let placed = self.grid.window_bounds(Window {
                col: tile.col,
                row: tile.row,
                width: tile.grid.width,
                height: tile.grid.height,
            });
            if placed != tile.grid.bounds() {
                return Err("INVALID_DSM: tile index placement is inconsistent".into());
            }
            if let Some((_, manifest, _)) = &self.indexed {
                if read_vertical(&elevation)?.datum != manifest.vertical.datum {
                    return Err("INVALID_DSM: tile vertical reference changed".into());
                }
            }
            let src = read_dsm_tile(&elevation, piece)?;
            let destination = (row - window.row) * window.width + col - window.col;
            paste(
                &mut result.source_z,
                &src,
                destination,
                window.width,
                piece.width,
            );
            result.files.push(elevation_version);
        }
        Ok(result)
    }
}

pub(crate) fn paste<T: Copy>(dst: &mut [T], src: &[T], offset: usize, stride: usize, width: usize) {
    for (i, row) in src.chunks_exact(width).enumerate() {
        let start = offset + i * stride;
        dst[start..start + width].copy_from_slice(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Catalog, LonLat,
        planner::{AirMission, Mission, plan_air},
        publish_catalog,
    };
    use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};

    const X: f64 = 613720.5;
    const Y: f64 = 3892870.0;

    fn tile(root: &Path, name: &str, x: f64, z: f64) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        crate::test_raster(
            &dir.join("DSM.tif"),
            32650,
            [x, 0.5, 0.0, Y, 0.0, -0.5],
            (12, 12),
            z,
        );
    }

    #[test]
    fn tiled_window_and_plan_cross_seam_but_not_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tiles");
        tile(&root, "west", X, 50.0);
        tile(&root, "east", X + 6.0, 60.0);
        let index = tmp.path().join("dsm.gpkg");
        publish_dsm_catalog(&index, &root).unwrap();
        let ds = DsmSource::open(&index).unwrap();
        let w = Window {
            col: 10,
            row: 5,
            width: 5,
            height: 1,
        };
        let check = ds.read(w).unwrap();
        assert_eq!(
            check.source_z,
            [Some(50.0), Some(50.0), Some(60.0), Some(60.0), Some(60.0)]
        );
        drop(ds);

        let dem = tmp.path().join("dem.gpkg");
        let raster = tmp.path().join("dem.tif");
        crate::test_raster(
            &raster,
            4326,
            [117.0, 1.0, 0.0, 37.0, 0.0, -1.0],
            (3, 3),
            48.0,
        );
        publish_catalog(&dem, vec![raster]).unwrap();
        let utm = SpatialRef::from_epsg(32650).unwrap();
        let mut wgs = SpatialRef::from_epsg(4326).unwrap();
        wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let (mut x, mut y) = ([X + 3.0, X + 9.0], [Y - 3.0, Y - 3.0]);
        CoordTransform::new(&utm, &wgs)
            .unwrap()
            .transform_coords(&mut x, &mut y, &mut [])
            .unwrap();
        let points = [0, 1].map(|i| LonLat {
            lon_deg: x[i],
            lat_deg: y[i],
        });
        Catalog::open(&dem)
            .unwrap()
            .endpoints(points[0], points[1])
            .unwrap();
        let route = || {
            plan_air(
                &dem,
                &index,
                points[0],
                points[1],
                Mission {
                    datum: "EPSG:4979".into(),
                    altitude_m: 90.0,
                    clearance_m: 5.0,
                    horizontal_margin_m: 0.2,
                    search_padding_m: 4.0,
                    exclusion_rectangles: vec![],
                },
                AirMission {
                    endpoint_heights: [None, None],
                    requested_cruise: Some(90.0),
                    max_agl: 120.0,
                    allow_unknown: false,
                },
            )
        };
        let verified = route().unwrap();
        assert_eq!(verified.minimum_map_clearance_m, 30.0);
        assert_eq!(verified.waypoints_utm.len(), 2);
        tile(&root, "east", X + 6.5, 60.0);
        publish_dsm_catalog(&index, &root).unwrap();
        let dsm = DsmSource::open(&index).unwrap();
        assert_eq!(
            dsm.read(w).unwrap().source_z,
            [Some(50.0), Some(50.0), None, Some(60.0), Some(60.0)]
        );
        drop(dsm);
        assert!(
            route()
                .err()
                .unwrap()
                .to_string()
                .starts_with("DATA_INSUFFICIENT")
        );
        tile(&root, "east", X + 5.5, 60.0);
        assert!(
            publish_dsm_catalog(&index, &root)
                .unwrap_err()
                .to_string()
                .contains("overlapping dsm tiles")
        );
    }
}
