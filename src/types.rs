use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug)]
pub enum Task {
    ScanDir(PathBuf),
    SearchFile(PathBuf),
}

#[derive(Debug)]
pub struct MatchResult {
    pub path: Arc<PathBuf>,
    pub line_number: u64,
    pub column: usize,
    pub match_start: usize,
    pub match_end: usize,
    pub line: Vec<u8>,
}

#[derive(Parser, Debug, Clone)]
#[command(name = "pgrep")]
pub struct Cli {
    #[arg(short = 't', long = "threads", default_value_t = 0)]
    pub threads: usize, // 0 = auto-detect at runtime via available_parallelism()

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
