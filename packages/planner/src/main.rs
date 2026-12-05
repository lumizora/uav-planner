use clap::{Parser, Subcommand};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use uav_planner::{Catalog, LonLat, Result};

#[derive(Parser)]
#[command(about = "Bounded local queries and validation for DEM and DSM rasters")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the route API with the supplied DEM and DSM.
    Serve {
        #[arg(long)]
        dem: PathBuf,
        #[arg(long)]
        dsm: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: std::net::SocketAddr,
        #[arg(long, default_value_t = 100.0)]
        default_cruise: f64,
        #[arg(long, default_value_t = 120.0)]
        max_cruise_height: f64,
        #[arg(long, default_value_t = 1.0)]
        horizontal_margin: f64,
        #[arg(long, default_value_t = 30.0)]
        search_padding: f64,
    },
    /// Validate both endpoints before sampling either elevation.
    Endpoints {
        #[arg(long)]
        dem: PathBuf,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        start_lon: f64,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        start_lat: f64,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        end_lon: f64,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        end_lat: f64,
    },
    /// Plan and independently check a fixed-altitude offline route.
    Plan {
        #[arg(long)]
        dem: PathBuf,
        #[arg(long)]
        dsm: PathBuf,
        #[arg(long)]
        mission: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        start_lon: f64,
        #[arg(long, allow_hyphen_values = true)]
        start_lat: f64,
        #[arg(long, allow_hyphen_values = true)]
        end_lon: f64,
        #[arg(long, allow_hyphen_values = true)]
        end_lat: f64,
    },
    /// Read a native-resolution window beginning at the pixel containing lon/lat.
    Window {
        #[arg(long)]
        dem: PathBuf,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        lon: f64,
        #[arg(long, allow_hyphen_values = true, value_parser = coordinate)]
        lat: f64,
        #[arg(long)]
        width: usize,
        #[arg(long)]
        height: usize,
    },
}

fn coordinate(value: &str) -> std::result::Result<f64, String> {
    value
        .parse()
        .map_err(|_| format!("INVALID_COORDINATE: {value}"))
}

fn json(value: impl serde::Serialize) -> Result<()> {
    let mut output = BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer(&mut output, &value)?;
    writeln!(output)?;
    Ok(())
}

fn run() -> Result<()> {
    let Cli { command } = Cli::parse();
    gdal::config::set_config_option("GDAL_CACHEMAX", "128")?;
    gdal::config::set_config_option("GDAL_NUM_THREADS", "1")?;
    match command {
        Command::Serve {
            dem,
            dsm,
            bind,
            default_cruise,
            max_cruise_height,
            horizontal_margin,
            search_padding,
        } => uav_planner::web::serve(
            bind,
            uav_planner::web::Settings {
                dem,
                dsm,
                default_cruise,
                max_cruise_height,
                horizontal_margin,
                search_padding,
            },
        ),
        Command::Endpoints {
            dem,
            start_lon,
            start_lat,
            end_lon,
            end_lat,
        } => {
            let catalog = Catalog::open(&dem)?;
            json(serde_json::json!({
                "vertical_reference": catalog.vertical_reference(),
                "samples": catalog.endpoints(
                    LonLat { lon_deg: start_lon, lat_deg: start_lat },
                    LonLat { lon_deg: end_lon, lat_deg: end_lat },
                )?
            }))
        }
        Command::Plan {
            dem,
            dsm,
            mission,
            start_lon,
            start_lat,
            end_lon,
            end_lat,
        } => {
            let file = std::fs::File::open(mission)?;
            if file.metadata()?.len() > 65_536 {
                return Err("INVALID_MISSION: JSON exceeds 64 KiB".into());
            }
            let reader = std::io::Read::take(file, 65_537);
            json(uav_planner::planner::plan(
                &dem,
                &dsm,
                LonLat {
                    lon_deg: start_lon,
                    lat_deg: start_lat,
                },
                LonLat {
                    lon_deg: end_lon,
                    lat_deg: end_lat,
                },
                serde_json::from_reader(reader)?,
            )?)
        }
        Command::Window {
            dem,
            lon,
            lat,
            width,
            height,
        } => json(Catalog::open(&dem)?.window(
            LonLat {
                lon_deg: lon,
                lat_deg: lat,
            },
            width,
            height,
        )?),
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
