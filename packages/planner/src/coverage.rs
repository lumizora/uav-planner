use crate::{Dataset, Grid, Issue, Result, dsm::DsmSource, field};
use gdal::{
    spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef},
    vector::LayerAccess,
};
use serde::Serialize;
use std::path::Path;
use utoipa::ToSchema;

const MAX_OUTLINES: usize = 256;
type Bounds = [f64; 4];
type Ring = Vec<[f64; 2]>;

#[derive(Serialize, ToSchema)]
pub(crate) struct Coverage {
    /// 区域 DEM 的瓦片覆盖。
    dem: LayerCoverage,
    /// 障碍物 DSM 的瓦片覆盖。
    dsm: LayerCoverage,
}

#[derive(Serialize, ToSchema)]
struct LayerCoverage {
    /// 图层总外框，依次为西、南、东、北（WGS 84 十进制度）；不代表整个外框都有数据。
    #[schema(value_type = Vec<f64>, min_items = 4, max_items = 4)]
    extent: Bounds,
    /// 命中瓦片的封闭外轮廓，经度在前。轮廓不表示每个像元都有效。
    #[schema(value_type = Vec<Vec<Vec<f64>>>)]
    outlines: Vec<Ring>,
    /// 达到单层轮廓数量上限时为 true；放大后可加载局部轮廓。
    truncated: bool,
}

pub(crate) fn parse_bounds(input: &str) -> Result<Bounds> {
    let invalid = || {
        Issue::new(
            "INVALID_REQUEST",
            "覆盖范围必须是西、南、东、北四个合法坐标",
        )
    };
    let coordinates = input
        .split(',')
        .take(5)
        .map(str::parse::<f64>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    let [w, s, e, n]: Bounds = coordinates.try_into().map_err(|_| invalid())?;
    if !(-180.0..=180.0).contains(&w)
        || !(-180.0..=180.0).contains(&e)
        || !(-90.0..=90.0).contains(&s)
        || !(-90.0..=90.0).contains(&n)
        || w >= e
        || s >= n
    {
        return Err(invalid().into());
    }
    Ok([w, s, e, n])
}

pub(crate) fn load(dem: &Path, dsm: &Path, bounds: Option<Bounds>) -> Result<Coverage> {
    let dem = Dataset::open(dem)?;
    let dsm = DsmSource::open(dsm)?;
    let mut wgs = SpatialRef::from_epsg(4326)?;
    let mut utm = SpatialRef::from_epsg(32650)?;
    wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    utm.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let to_wgs = CoordTransform::new(&utm, &wgs)?;
    let extent = to_wgs.transform_bounds(&dsm.grid.bounds(), 21)?;
    let dem = if dem.driver().short_name() == "GTiff" {
        let extent = Grid::read(&dem, 4326)?.bounds();
        let [w, s, e, n] = extent;
        let visible = bounds.is_none_or(|[west, south, east, north]| {
            w <= east && west <= e && s <= north && south <= n
        });
        LayerCoverage {
            extent,
            outlines: if visible {
                vec![outline(extent, None)?]
            } else {
                vec![]
            },
            truncated: false,
        }
    } else {
        indexed(&dem, "dem", bounds, None)?
    };
    // Clip global views to the dataset extent before projecting the query into UTM.
    let filter = match bounds {
        Some([w, s, e, n]) => {
            let clip = [
                w.max(extent[0]),
                s.max(extent[1]),
                e.min(extent[2]),
                n.min(extent[3]),
            ];
            if clip[0] >= clip[2] || clip[1] >= clip[3] {
                return Ok(Coverage {
                    dem,
                    dsm: LayerCoverage {
                        extent,
                        outlines: vec![],
                        truncated: false,
                    },
                });
            }
            Some(CoordTransform::new(&wgs, &utm)?.transform_bounds(&clip, 21)?)
        }
        None => None,
    };
    let dsm = if let Some(index) = dsm.tile_index() {
        indexed(index, "dsm", filter, Some((&to_wgs, extent)))?
    } else {
        LayerCoverage {
            extent,
            outlines: vec![outline(dsm.grid.bounds(), Some(&to_wgs))?],
            truncated: false,
        }
    };
    Ok(Coverage { dem, dsm })
}

fn indexed(
    index: &Dataset,
    name: &str,
    bounds: Option<Bounds>,
    projected: Option<(&CoordTransform, Bounds)>,
) -> Result<LayerCoverage> {
    let mut layer = index.layer_by_name(name)?;
    let extent = if let Some((_, extent)) = projected {
        extent
    } else {
        let e = layer
            .try_get_extent()?
            .ok_or("Coverage index has no saved extent")?;
        [e.MinX, e.MinY, e.MaxX, e.MaxY]
    };
    if let Some([w, s, e, n]) = bounds {
        layer.set_spatial_filter_rect(w, s, e, n);
    }
    let mut features = layer.features();
    let mut outlines = Vec::new();
    for feature in features.by_ref().take(MAX_OUTLINES) {
        let grid: Grid = serde_json::from_str(&field(&feature, "grid")?)?;
        outlines.push(outline(grid.bounds(), projected.map(|(ct, _)| ct))?);
    }
    Ok(LayerCoverage {
        extent,
        outlines,
        truncated: features.next().is_some(),
    })
}

fn outline([w, s, e, n]: Bounds, projected: Option<&CoordTransform>) -> Result<Ring> {
    let corners = [[w, s], [e, s], [e, n], [w, n], [w, s]];
    let edges = if projected.is_some() { 8 } else { 1 };
    let mut ring: Ring = corners
        .windows(2)
        .flat_map(|p| {
            (0..edges).map(move |i| {
                let f = i as f64 / edges as f64;
                [
                    p[0][0] + (p[1][0] - p[0][0]) * f,
                    p[0][1] + (p[1][1] - p[0][1]) * f,
                ]
            })
        })
        .collect();
    ring.push(corners[0]);
    if let Some(ct) = projected {
        let (mut xs, mut ys): (Vec<_>, Vec<_>) = ring.into_iter().map(|[x, y]| (x, y)).unzip();
        ct.transform_coords(&mut xs, &mut ys, &mut [])?;
        ring = xs.into_iter().zip(ys).map(|(x, y)| [x, y]).collect();
    }
    Ok(ring)
}

#[cfg(test)]
mod tests {
    #[test]
    fn viewport_bounds_are_validated() {
        assert!(super::parse_bounds("118,35,119,36").is_ok());
        for bounds in ["119,35,118,36", "118,NaN,119,36", "1,2,3,4,5", "1,-91,3,4"] {
            assert!(super::parse_bounds(bounds).is_err());
        }
    }
}
