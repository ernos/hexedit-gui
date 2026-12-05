//! Headless microbenchmarks used to de-risk the two hot paths before building GTK.
//!
//! Usage: `cargo run --release -p hexcore --bin bench -- [file-size-MiB]`
//! Default: 256 MiB synthetic file. The file is created in /tmp, mmaped, and
//! removed on exit. Set HEXBENCH_FILE=/path/to/your/file to test a real file instead.

use hexcore::{ByteSource, MmapSource, RowFormatter, SearchEngine};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() -> io::Result<()> {
    let (path, cleanup) = match std::env::var_os("HEXBENCH_FILE") {
        Some(p) => (PathBuf::from(p), false),
        None => {
            let mib = std::env::args()
                .nth(1)
                .and_then(|x| x.parse::<usize>().ok())
                .unwrap_or(256);
            let path =
                std::env::temp_dir().join(format!("hexbench-{}-{}.bin", std::process::id(), mib));
            make_fixture(&path, mib * 1024 * 1024)?;
            (path, true)
        }
    };
    let source = MmapSource::open(&path)?;
    let size = source.len();
    let src = source.slice();
    println!(
        "file: {} ({:.1} MiB)",
        path.display(),
        size as f64 / 1_048_576.0
    );
    println!(
        "cpus: {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    );

    // Page-change cost: access random rows as if the user was paging/goto-jumping.
    let mut formatter = RowFormatter::new(16);
    let n_rows = (size / 16).max(1);
    let jumps = 10_000u64.min(n_rows);
    let mut sink = 0u64;
    let t = Instant::now();
    for i in 0..jumps {
        let row = ((i.wrapping_mul(7919)) % n_rows) * 16;
        let start = row as usize;
        let end = (start + 16).min(src.len());
        let (hex, ascii, _) = formatter.format_into(&src[start..end]);
        sink = sink
            .wrapping_add(hex[0] as u64)
            .wrapping_add(ascii[0] as u64);
    }
    let elapsed = t.elapsed();
    println!(
        "\nrandom row format ({} rows): {:.2} us/row; checksum={sink}",
        jumps,
        elapsed.as_secs_f64() * 1e6 / jumps as f64
    );
    println!("10 random jumps: {:.3} ms", elapsed.as_secs_f64() * 1e3);

    // Search cases: early hit (worst UI keystroke), late hit, absent pattern.
    let engine = SearchEngine::default();
    let cancel = AtomicBool::new(false);
    let early = b"HEXEDITOR-EARLY-MARKER";
    let late = b"HEXEDITOR-LATE-MARKER";
    let absent = b"HEXEDITOR-ABSENT-MARKER";
    let early_pos = 1024usize.min(src.len().saturating_sub(early.len()));
    let late_pos = src
        .len()
        .saturating_sub(1024)
        .min(src.len().saturating_sub(late.len()));
    let mut mutated = src.to_vec();
    mutated[early_pos..early_pos + early.len()].copy_from_slice(early);
    mutated[late_pos..late_pos + late.len()].copy_from_slice(late);

    let cases: [(&str, &[u8]); 3] = [
        ("early hit", early),
        ("late hit", late),
        ("not found", absent),
    ];
    for (name, pattern) in cases {
        let t = Instant::now();
        let found = engine.find_first_slice(&mutated, pattern, 0, &cancel);
        let dt = t.elapsed();
        println!(
            "search {name:>10}: {:>9.3} ms; found={found:?}; throughput={:.2} GiB/s",
            dt.as_secs_f64() * 1000.0,
            size as f64 / dt.as_secs_f64() / 1_073_741_824.0
        );
    }

    // Row formatting entire visible page (60 rows) cost, representative of a redraw.
    let page_iters = 100_000u64;
    let mut sink2 = 0u64;
    let t = Instant::now();
    for _ in 0..page_iters {
        for row in 0..60usize {
            let start = row * 16;
            let (hex, ascii, _) = formatter.format_into(&mutated[start..start + 16]);
            sink2 = sink2
                .wrapping_add(hex[0] as u64)
                .wrapping_add(ascii[0] as u64);
        }
    }
    let dt = t.elapsed();
    println!(
        "\n60-row viewport redraw: {:.2} us/page ({} page draws), checksum={sink2}",
        dt.as_secs_f64() * 1e6 / page_iters as f64,
        page_iters
    );

    if cleanup {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn make_fixture(path: &PathBuf, size: usize) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    let block = vec![0x41u8; 1024 * 1024];
    let mut left = size;
    while left > 0 {
        let n = left.min(block.len());
        f.write_all(&block[..n])?;
        left -= n;
    }
    f.flush()?;
    Ok(())
}

#[allow(dead_code)]
fn _file_is_available(path: &PathBuf) -> bool {
    File::open(path).is_ok()
}
