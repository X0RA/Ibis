mod app;
mod cli;
mod devices;
mod fileops;
mod media;
mod paths;
mod runtime;

/// Embedded by Cargo; release CI sets this from the resolved GitHub release.
pub(crate) const RELEASE_VERSION: Option<&str> = option_env!("IBIS_RELEASE_VERSION");
pub(crate) const VERSION: &str = match RELEASE_VERSION {
    Some(version) => version,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

#[cfg(test)]
pub(crate) fn test_image(relative: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test_images")
        .join(relative)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    runtime::initialize()?;
    use clap::Parser;
    let args = cli::Args::parse();
    if args.list {
        let directory = args.path.as_deref().expect("required by clap");
        let exif_decoder = args.exif_decoder.unwrap_or_else(app::default_exif_decoder);
        let scan_filter = args.scan_filter.unwrap_or_else(app::default_scan_filter);
        let report = media::scan_depth_with_progress(
            directory,
            !args.no_recursive,
            exif_decoder,
            scan_filter,
            |_, _| {},
        )?;
        for image in &report.images {
            println!(
                "{}\t{}\t{}",
                image.date_label(),
                image.source,
                image.path.display()
            );
        }
        eprintln!(
            "{} media files; {} warnings",
            report.images.len(),
            report.warnings.len()
        );
        for warning in report.warnings {
            eprintln!("{warning}");
        }
        return Ok(());
    }
    app::run(
        args.path,
        !args.no_recursive,
        args.exif_decoder,
        args.scan_filter,
        usize::try_from(u64::from(args.cache_mib) * 1024 * 1024)?,
    )?;
    Ok(())
}
