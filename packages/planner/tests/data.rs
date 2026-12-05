use gdal::raster::{Buffer, RasterCreationOptions};
use gdal::spatial_ref::SpatialRef;
use gdal::{DriverManager, Metadata};
use std::path::Path;
use uav_planner::{Catalog, LonLat, publish_catalog, scan_dem};

fn ll(lon_deg: f64, lat_deg: f64) -> LonLat {
    LonLat { lon_deg, lat_deg }
}

fn elevation_tile(path: &Path, west: f64, north: f64, data: [i16; 4]) {
    let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
    let mut dataset = driver
        .create_with_band_type_with_options::<i16, _>(
            path,
            2,
            2,
            1,
            &RasterCreationOptions::from_iter(["TILED=YES"]),
        )
        .unwrap();
    dataset
        .set_spatial_ref(&SpatialRef::from_epsg(4326).unwrap())
        .unwrap();
    dataset
        .set_geo_transform(&[west, 1.0, 0.0, north, 0.0, -1.0])
        .unwrap();
    let mut band = dataset.rasterband(1).unwrap();
    band.set_no_data_value(Some(-9999.0)).unwrap();
    band.write((0, 0), (2, 2), &mut Buffer::new((2, 2), data.to_vec()))
        .unwrap();
    dataset.close().unwrap();
}

#[test]
fn windows_seams_nodata_and_early_exit() {
    let temp = tempfile::tempdir().unwrap();
    let west = temp.path().join("a.tif");
    let center = temp.path().join("b.tif");
    let east = temp.path().join("c.tif");
    let index = temp.path().join("index.gpkg");
    elevation_tile(&west, 100.0, 40.0, [10, -9999, 30, 40]);
    elevation_tile(&center, 102.0, 40.0, [50, 60, 70, 80]);
    elevation_tile(&east, 105.0, 40.0, [90, 91, 92, 93]);
    publish_catalog(&index, vec![east, center, west.clone()]).unwrap();
    let catalog = Catalog::open(&index).unwrap();
    let endpoints = catalog.endpoints(ll(100.0, 40.0), ll(102.0, 40.0)).unwrap();
    assert_eq!(
        [endpoints[0].elevation_m, endpoints[1].elevation_m],
        [10.0, 50.0]
    );

    let w = catalog.window(ll(101.5, 39.5), 5, 2).unwrap();
    assert_eq!(
        w.values_m,
        [
            None,
            Some(50.0),
            Some(60.0),
            None,
            Some(90.0),
            Some(40.0),
            Some(70.0),
            Some(80.0),
            None,
            Some(92.0),
        ]
    );
    let error = |start, end| catalog.endpoints(start, end).unwrap_err().to_string();
    assert!(error(ll(101.5, 39.5), ll(103.5, 39.5)).starts_with("ENDPOINT_DEM_NODATA"));
    assert!(error(ll(100.0, 38.0), ll(107.0, 40.0)).contains("start="));
    assert!(error(ll(100.0, 38.0), ll(107.0, 40.0)).contains("end="));
    assert!(error(ll(f64::NAN, 40.0), ll(102.0, 40.0)).starts_with("INVALID_COORDINATE"));
    assert!(
        catalog
            .window(ll(100.0, 40.0), usize::MAX, 8)
            .err()
            .unwrap()
            .to_string()
            .starts_with("RESOURCE_LIMIT_EXCEEDED")
    );

    let bad = temp.path().join("new.tif");
    elevation_tile(&bad, 100.0, 40.0, [20, 21, 22, 23]);
    assert!(publish_catalog(&index, vec![west.clone(), bad]).is_err());
    assert_eq!(
        Catalog::open(&index)
            .unwrap()
            .endpoints(ll(100.0, 40.0), ll(102.0, 40.0))
            .unwrap()[0]
            .elevation_m,
        10.0
    );

    let progress = temp.path().join("scan");
    let initial = scan_dem(&index, &progress).unwrap();
    assert_eq!(
        (
            initial.tiles_completed,
            initial.tiles_resumed,
            initial.measured_cells,
            initial.unknown_cells
        ),
        (3, 0, 11, 1)
    );
    // A terminated process can leave all but the current tile checkpoint published.
    std::fs::remove_file(progress.join("3.json")).unwrap();
    let resumed = scan_dem(&index, &progress).unwrap();
    assert_eq!(
        (
            resumed.tiles_completed,
            resumed.tiles_resumed,
            resumed.measured_cells,
            resumed.unknown_cells
        ),
        (3, 2, 11, 1)
    );

    std::fs::remove_file(west).unwrap();
    assert!(error(ll(100.0, 40.0), ll(104.5, 39.5)).starts_with("ENDPOINT_OUTSIDE_DEM: end"));
    assert!(error(ll(100.0, 40.0), ll(102.0, 40.0)).starts_with("DEM_READ_ERROR"));
}

#[test]
fn fixed_height_planning() {
    use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform};
    use uav_planner::planner::{Mission, plan};
    const N: usize = 13;
    const X: f64 = 613720.5;
    const Y: f64 = 3892870.0;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let index = dir.join("region.gpkg");
    let dem = dir.join("dem.tif");
    elevation_tile(&dem, 118.0, 36.0, [40; 4]);
    publish_catalog(&index, vec![dem]).unwrap();
    let utm = SpatialRef::from_epsg(32650).unwrap();
    let mut wgs = SpatialRef::from_epsg(4326).unwrap();
    wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let transform = CoordTransform::new(&utm, &wgs).unwrap();
    let point = |c: f64, r: f64| {
        let (mut x, mut y) = ([X + c * 0.5], [Y - r * 0.5]);
        transform.transform_coords(&mut x, &mut y, &mut []).unwrap();
        ll(x[0], y[0])
    };
    let a = point(3.5, 6.5);
    let b = point(9.5, 6.5);
    let mission = || Mission {
        datum: "EPSG:4979".into(),
        altitude_m: 25.0,
        clearance_m: 5.0,
        horizontal_margin_m: 0.2,
        search_padding_m: 4.0,
        exclusion_rectangles: vec![],
    };
    let error = |result: uav_planner::Result<_>| result.err().unwrap().to_string();
    assert!(
        error(plan(&index, dir, a, ll(120.0, 35.0), mission())).starts_with("ENDPOINT_OUTSIDE_DEM")
    );
    let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
    let make = |data: Vec<f32>, datum: Option<&str>| {
        let configure = |d: &mut gdal::Dataset| {
            d.set_spatial_ref(&utm).unwrap();
            d.set_geo_transform(&[X, 0.5, 0.0, Y, 0.0, -0.5]).unwrap();
        };
        let mut d = driver
            .create_with_band_type::<f32, _>(dir.join("DSM.tif"), N, N, 1)
            .unwrap();
        configure(&mut d);
        if let Some(datum) = datum {
            d.set_metadata_item("VERTICAL_REFERENCE", datum, "")
                .unwrap();
        }
        let mut band = d.rasterband(1).unwrap();
        band.set_no_data_value(Some(-9999.0)).unwrap();
        band.write((0, 0), (N, N), &mut Buffer::new((N, N), data))
            .unwrap();
        d.close().unwrap();
    };
    make(vec![10.0; N * N], None);
    assert!(error(plan(&index, dir, a, b, mission())).starts_with("VERTICAL_REFERENCE_UNKNOWN"));
    let mut dataset = gdal::Dataset::open_ex(
        dir.join("DSM.tif"),
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )
    .unwrap();
    dataset
        .set_metadata_item("VERTICAL_REFERENCE", "EPSG:4979", "")
        .unwrap();
    dataset.close().unwrap();
    let mut wrong = mission();
    wrong.datum = "EPSG:5773".into();
    assert!(error(plan(&index, dir, a, b, wrong)).starts_with("VERTICAL_REFERENCE_MISMATCH"));
    let route = |m| serde_json::to_value(plan(&index, dir, a, b, m).unwrap()).unwrap();
    assert_eq!(route(mission())["method"], "direct");
    assert_eq!(route(mission())["minimum_map_clearance_m"], 15.0);
    let mut excluded = mission();
    excluded
        .exclusion_rectangles
        .push([X + 3.02, Y - 3.42, X + 3.45, Y - 3.05]);
    assert_eq!(route(excluded)["method"], "grid_astar");
    let mut z = vec![10.0; N * N];
    z[6 * N + 6] = 22.0;
    z[6 * N + 7] = -9999.0;
    make(z, Some("EPSG:4979"));
    assert_eq!(route(mission())["method"], "grid_astar");
    let mut z = vec![10.0; N * N];
    for row in 0..N {
        z[row * N + 6] = 22.0;
    }
    make(z.clone(), Some("EPSG:4979"));
    assert!(error(plan(&index, dir, a, b, mission())).starts_with("NO_ROUTE_WITHIN_WINDOW"));
    for row in 0..N {
        z[row * N + 6] = -9999.0;
    }
    make(z, Some("EPSG:4979"));
    assert!(error(plan(&index, dir, a, b, mission())).starts_with("DATA_INSUFFICIENT"));
}
