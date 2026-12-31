//! Writes `.br` and `.gz` siblings for the output of `trunk build`, which `zed_web_server` serves to
//! clients that accept them.

use std::{
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    thread,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use brotli::enc::BrotliEncoderParams;
use flate2::{Compression, write::GzEncoder};

const EXTENSIONS: &[&str] = &["wasm", "js", "html", "css", "webmanifest", "svg"];

fn main() -> Result<()> {
    let directory = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: precompress_web_assets <DIRECTORY>")?,
    );
    let mut paths = Vec::new();
    collect_assets(&directory, &mut paths)?;
    ensure!(
        !paths.is_empty(),
        "there is nothing to compress in {}",
        directory.display()
    );
    paths.sort();

    let results = thread::scope(|scope| {
        let threads = paths
            .iter()
            .map(|path| {
                (
                    scope.spawn(|| compress_with_brotli(path)),
                    scope.spawn(|| compress_with_gzip(path)),
                )
            })
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .map(|(brotli, gzip)| (brotli.join(), gzip.join()))
            .collect::<Vec<_>>()
    });
    for (path, (brotli_size, gzip_size)) in paths.iter().zip(results) {
        let brotli_size = brotli_size.map_err(|_| anyhow!("the brotli thread panicked"))??;
        let gzip_size = gzip_size.map_err(|_| anyhow!("the gzip thread panicked"))??;
        println!(
            "{}: {} bytes, {gzip_size} as gzip, {brotli_size} as brotli",
            path.display(),
            fs::metadata(path)?.len(),
        );
    }
    Ok(())
}

fn collect_assets(directory: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(directory)
        .with_context(|| format!("could not read {}", directory.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_assets(&path, paths)?;
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| EXTENSIONS.contains(&extension))
        {
            paths.push(path);
        }
    }
    Ok(())
}

fn compress_with_brotli(path: &Path) -> Result<usize> {
    let content = fs::read(path)?;
    let parameters = BrotliEncoderParams {
        quality: 11,
        // The largest window that browsers support.
        lgwin: 24,
        size_hint: content.len(),
        ..Default::default()
    };
    let mut compressed = Vec::new();
    brotli::BrotliCompress(&mut content.as_slice(), &mut compressed, &parameters)?;
    write_sibling(path, ".br", &compressed)
}

fn compress_with_gzip(path: &Path) -> Result<usize> {
    let content = fs::read(path)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&content)?;
    write_sibling(path, ".gz", &encoder.finish()?)
}

fn write_sibling(path: &Path, suffix: &str, compressed: &[u8]) -> Result<usize> {
    let mut sibling = OsString::from(path);
    sibling.push(suffix);
    fs::write(&sibling, compressed)
        .with_context(|| format!("could not write {}", sibling.display()))?;
    Ok(compressed.len())
}
