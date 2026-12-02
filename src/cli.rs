use clap::Parser;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    version = crate::VERSION,
    about = "Discover photos and videos recursively and sort them by capture date"
)]
pub struct Args {
    /// Open a media file with its containing folder, or browse a folder recursively
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Scan only the chosen folder, excluding subfolders
    #[arg(long)]
    pub no_recursive: bool,
    /// Print the sorted media list for a folder PATH without opening a window
    #[arg(long, requires = "path")]
    pub list: bool,
    /// Override metadata reader for scans (defaults to Settings; auto uses Rust with ExifTool fallback; rating writes still use ExifTool)
    #[arg(long, value_enum)]
    pub exif_decoder: Option<crate::media::ExifDecoder>,
    /// Override media file discovery method for scans (defaults to Settings; magic-bytes inspects file headers, extension matches filenames)
    #[arg(long, value_enum)]
    pub scan_filter: Option<crate::media::ScanFilter>,
    /// Decoded photo cache budget in MiB (excludes active decoder working memory)
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u32).range(32..=4096))]
    pub cache_mib: u32,
}
