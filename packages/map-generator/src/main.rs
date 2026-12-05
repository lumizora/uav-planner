use clap::Parser;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(about = "Generate synthetic DEM and DSM GeoTIFFs offline")]
struct Cli {
    /// Output directory for dem.tif and dsm.tif.
    #[arg(long)]
    output: PathBuf,
    /// Seed for reproducible terrain.
    #[arg(long)]
    seed: u64,
    /// Side length of the square DSM in metres.
    #[arg(long)]
    dsm_size: u32,
}

fn main() -> ExitCode {
    let Cli {
        output,
        seed,
        dsm_size,
    } = Cli::parse();
    match map_generator::generate(&output, seed, dsm_size) {
        Ok(()) => {
            println!("Generated DEM and DSM in {}", output.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
