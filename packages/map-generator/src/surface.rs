use crate::{LOCAL_RESOLUTION, terrain::Terrain};

const HALF_CELL: f64 = LOCAL_RESOLUTION / 2.0;

pub(crate) struct Surface {
    buildings: [Building; 2],
    trees: [Tree; 5],
}

impl Surface {
    pub(crate) fn new(terrain: &Terrain) -> Self {
        let building = |x, y, hx: f64, hy: f64, eave, rise| {
            let base = [-hx, hx]
                .into_iter()
                .flat_map(|dx| [-hy, hy].map(|dy| terrain.height(x + dx, y + dy)))
                .fold(terrain.height(x, y), f64::max);
            Building {
                x,
                y,
                hx,
                hy,
                eave: base + eave,
                rise,
            }
        };
        let tree = |x, y, radius, shoulder, rise| Tree {
            x,
            y,
            radius,
            shoulder: terrain.height(x, y) + shoulder,
            rise,
        };
        let [x, y] = terrain.site;
        Self {
            buildings: [
                building(x + 9.0, y - 12.0, 5.0, 4.0, 59.0, 3.0),
                building(x + 26.0, y - 23.0, 4.0, 3.0, 9.0, 0.0),
            ],
            trees: [
                tree(x - 15.5, y + 7.5, 3.7, 5.0, 7.0),
                tree(x - 22.5, y + 10.5, 4.6, 6.0, 8.0),
                tree(x - 20.0, y + 3.0, 3.4, 4.0, 5.5),
                tree(x - 28.0, y + 7.0, 4.0, 4.0, 6.0),
                tree(x - 25.0, y + 16.0, 4.5, 5.0, 8.0),
            ],
        }
    }

    pub(crate) fn height(&self, x: f64, y: f64, ground: f64) -> f64 {
        self.buildings
            .iter()
            .filter_map(|building| building.height(x, y))
            .chain(self.trees.iter().filter_map(|tree| tree.height(x, y)))
            .fold(ground, f64::max)
    }
}

struct Building {
    x: f64,
    y: f64,
    hx: f64,
    hy: f64,
    eave: f64,
    rise: f64,
}

impl Building {
    fn height(&self, x: f64, y: f64) -> Option<f64> {
        let (dx, dy) = distance_to_cell(self.x, self.y, x, y);
        (dx <= self.hx && dy <= self.hy).then(|| self.eave + self.rise * (1.0 - dy / self.hy))
    }
}

struct Tree {
    x: f64,
    y: f64,
    radius: f64,
    shoulder: f64,
    rise: f64,
}

impl Tree {
    fn height(&self, x: f64, y: f64) -> Option<f64> {
        let (dx, dy) = distance_to_cell(self.x, self.y, x, y);
        let distance_squared = (dx * dx + dy * dy) / (self.radius * self.radius);
        (distance_squared <= 1.0)
            .then(|| self.shoulder + self.rise * (1.0 - distance_squared).sqrt())
    }
}

fn distance_to_cell(object_x: f64, object_y: f64, cell_x: f64, cell_y: f64) -> (f64, f64) {
    // Sample the highest part of a footprint intersecting the cell.
    (
        ((object_x - cell_x).abs() - HALF_CELL).max(0.0),
        ((object_y - cell_y).abs() - HALF_CELL).max(0.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_preserves_the_highest_intersecting_object() {
        let building = Building {
            x: 0.0,
            y: 0.0,
            hx: 2.0,
            hy: 4.0,
            eave: 60.0,
            rise: 8.0,
        };
        let shed = Building {
            eave: 40.0,
            rise: 0.0,
            ..building
        };
        let trees = std::array::from_fn(|_| Tree {
            x: 0.0,
            y: 0.0,
            radius: 3.0,
            shoulder: 58.0,
            rise: 8.0,
        });
        assert_eq!(building.height(2.2, 0.2), Some(68.0));
        assert_eq!(building.height(2.3, 0.0), None);
        let surface = Surface {
            buildings: [building, shed],
            trees,
        };
        assert_eq!(surface.height(0.0, 0.0, 50.0), 68.0);
        assert_eq!(surface.height(0.0, 0.0, 70.0), 70.0);
        assert_eq!(surface.height(0.0, 3.5, 50.0), 61.5);
        assert_eq!(surface.height(5.0, 0.0, 50.0), 50.0);
    }
}
