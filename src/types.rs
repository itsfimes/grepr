use clap::Parser;
use memmap2::Mmap;
use std::ops::Range;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Task {
    ScanDir(PathBuf),
    SearchFile(PathBuf),
    #[allow(dead_code)]
    ChunkSearch(std::sync::Arc<Mmap>, Range<usize>),
}

#[derive(Debug)]
pub struct MatchResult {
    pub path: PathBuf,
    pub line_number: u64,
    pub column: usize,
    pub match_start: usize,
    pub match_end: usize,
    pub line: Vec<u8>,
}

#[derive(Parser, Debug, Clone)]
#[command(name = "pgrep")]
pub struct Cli {
    #[arg(short = 't', long = "threads", default_value_t = 64)]
    pub threads: usize,

    #[arg(short = 'r', long = "ram-budget", default_value_t = 2)]
    pub ram_budget: usize,

    #[arg(short = 'i', long = "ignore-case")]
    pub ignore_case: bool,

    #[arg(short = 'c', long = "count")]
    pub count: bool,

    #[arg(short = 'n', long = "no-mmap")]
    pub no_mmap: bool,

    #[arg(long = "debug-stats")]
    pub debug_stats: bool,

    #[arg(long = "respect-gitignore")]
    pub respect_gitignore: bool,

    #[arg(long = "skip-binary")]
    pub skip_binary: bool,

    pub pattern: String,

    #[arg(default_value = ".")]
    pub paths: Vec<PathBuf>,
}
